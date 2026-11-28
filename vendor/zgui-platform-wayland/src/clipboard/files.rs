//! File-manager selection formats, preserving Unix filename bytes.

use std::{os::unix::ffi::OsStrExt, path::PathBuf};

use zgui_platform::{ClipboardData, ClipboardError, ClipboardFormat};

use super::mime::{GNOME_FILES, KDE_CUT, URI_LIST};

pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATHS: usize = 4096;
const HEX: &[u8; 16] = b"0123456789ABCDEF";

#[derive(Debug)]
pub(super) struct Encoded {
    uris: Vec<u8>,
    gnome: Vec<u8>,
    cut: bool,
}

impl Encoded {
    pub(super) fn new(paths: &[PathBuf], cut: bool) -> Result<Self, ClipboardError> {
        if paths.is_empty() || paths.len() > MAX_PATHS {
            return Err(invalid());
        }
        let mut gnome = if cut {
            b"cut".to_vec()
        } else {
            b"copy".to_vec()
        };
        let mut uris = Vec::new();
        for path in paths {
            let raw = path.as_os_str().as_bytes();
            if !path.is_absolute() || raw.contains(&0) {
                return Err(invalid());
            }
            gnome.push(b'\n');
            let start = gnome.len();
            gnome.extend_from_slice(b"file://");
            for &byte in raw {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                    gnome.push(byte);
                } else {
                    gnome.extend_from_slice(&[
                        b'%',
                        HEX[(byte >> 4) as usize],
                        HEX[(byte & 15) as usize],
                    ]);
                }
                if gnome.len() > MAX_BYTES {
                    return Err(invalid());
                }
            }
            uris.extend_from_slice(&gnome[start..]);
            uris.extend_from_slice(b"\r\n");
            if uris.len() > MAX_BYTES {
                return Err(invalid());
            }
        }
        Ok(Self { uris, gnome, cut })
    }

    pub(super) fn payload(&self, mime: &str) -> Option<Vec<u8>> {
        if mime.eq_ignore_ascii_case(URI_LIST) {
            Some(self.uris.clone())
        } else if mime.eq_ignore_ascii_case(GNOME_FILES) {
            Some(self.gnome.clone())
        } else if mime.eq_ignore_ascii_case(KDE_CUT) {
            Some(vec![if self.cut { b'1' } else { b'0' }])
        } else {
            None
        }
    }
}

pub(super) fn decode(
    bytes: &[u8],
    gnome: bool,
    kde: &[u8],
) -> Result<ClipboardData, ClipboardError> {
    if bytes.len() + kde.len() > MAX_BYTES {
        return Err(invalid());
    }
    let (cut, bytes) = if gnome {
        let index = bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or_else(invalid)?;
        let (header, rest) = (&bytes[..index], &bytes[index + 1..]);
        let cut = match header {
            b"cut" => true,
            b"copy" => false,
            _ => return Err(invalid()),
        };
        (cut, rest)
    } else {
        (kde.trim_ascii() == b"1", bytes)
    };
    let mut count = 0;
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = if gnome {
            line
        } else {
            line.strip_suffix(b"\r").unwrap_or(line)
        };
        if !gnome && (line.is_empty() || line.starts_with(b"#")) {
            continue;
        }
        if count == MAX_PATHS || !valid_uri_syntax(line) {
            return Err(invalid());
        }
        count += 1;
    }
    if count == 0 {
        return Err(ClipboardError::UnavailableFormat(
            ClipboardFormat::FileSelection,
        ));
    }
    // Reuse the drag decoder's exact byte preservation and local host rules,
    // but fail rather than dropping any malformed or non-local record.
    let paths = crate::input::dnd::paths(bytes);
    if paths.len() != count {
        return Err(invalid());
    }
    Ok(ClipboardData::FileSelection { paths, cut })
}

fn valid_uri_syntax(uri: &[u8]) -> bool {
    let Some(uri) = uri.strip_prefix(b"file://") else {
        return false;
    };
    let mut bytes = uri.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            for _ in 0..2 {
                if !bytes.next().is_some_and(|digit| digit.is_ascii_hexdigit()) {
                    return false;
                }
            }
        } else if !byte.is_ascii_alphanumeric() && !b"/-._~!$&'()*+,;=:@".contains(&byte) {
            return false;
        }
    }
    true
}

fn invalid() -> ClipboardError {
    ClipboardError::Backend("invalid or oversized file selection".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    #[test]
    fn native_file_managers_receive_the_same_paths_and_cut_flag() {
        let paths = vec![
            PathBuf::from("/space #\n"),
            OsString::from_vec(b"/bad-\xff".to_vec()).into(),
        ];
        for cut in [true, false] {
            let encoded = Encoded::new(&paths, cut).unwrap();
            let gnome = encoded.payload(GNOME_FILES).unwrap();
            let uris = encoded.payload(URI_LIST).unwrap();
            let kde = encoded.payload(KDE_CUT).unwrap();
            assert_eq!(uris, b"file:///space%20%23%0A\r\nfile:///bad-%FF\r\n");
            assert_eq!(
                &gnome[..],
                if cut {
                    b"cut\nfile:///space%20%23%0A\nfile:///bad-%FF".as_slice()
                } else {
                    b"copy\nfile:///space%20%23%0A\nfile:///bad-%FF"
                }
            );
            assert_eq!(kde, if cut { b"1" } else { b"0" });
            for result in [decode(&gnome, true, &[]), decode(&uris, false, &kde)] {
                assert_eq!(
                    result.unwrap(),
                    ClipboardData::FileSelection {
                        paths: paths.clone(),
                        cut
                    }
                );
            }
        }
    }

    #[test]
    fn malformed_cut_is_not_redeemed_even_when_other_paths_are_valid() {
        for bad in [
            "file://remote/tmp/a",
            "file://relative",
            "file:///bad%",
            "file:///bad%00",
            "file:///bad#fragment",
            "",
        ] {
            assert!(
                decode(format!("cut\nfile:///good\n{bad}").as_bytes(), true, &[]).is_err(),
                "{bad:?}"
            );
        }
        for marker in [b"".as_slice(), b"0", b"1\n0", b"yes"] {
            assert!(matches!(
                decode(b"# comment\r\nfile://localhost/a\r\n", false, marker),
                Ok(ClipboardData::FileSelection { cut: false, .. })
            ));
        }
        assert!(decode(b"file:///a\n".repeat(MAX_PATHS + 1).as_slice(), false, b"1").is_err());
        assert!(decode(&vec![b'a'; MAX_BYTES], false, b"1").is_err());
    }
}
