use serde::{Deserialize, Serialize};
use std::{
    fmt::Write as _,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    descriptor::reopen_regular_input,
    path::{Access, Scope, fd_path},
    trash::{encode_path, xdg_path},
};
use crate::{ServiceError, files::map_io_error};

const MAX_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const MTIME: &[u8] = b"Thumb::MTime";
const URI: &[u8] = b"Thumb::URI";
// A highly compressed input must not turn validation into unbounded work.
const MAX_INFLATED_BYTES: u64 = 64 * 1024 * 1024;

/// One of the Freedesktop cache size tiers.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThumbnailSize {
    #[default]
    Normal,
    Large,
    XLarge,
    XxLarge,
}
impl ThumbnailSize {
    pub(super) fn folder(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Large => "large",
            Self::XLarge => "x-large",
            Self::XxLarge => "xx-large",
        }
    }
}

/// Standard absolute XDG cache directory or HOME fallback.
pub fn cache_home() -> Option<PathBuf> {
    xdg_path("XDG_CACHE_HOME", ".cache")
}

/// Format an absolute local filename as a percent-encoded URI without UTF-8 loss.
pub fn file_uri(path: &Path) -> Result<String, ServiceError> {
    if !path.is_absolute() {
        return Err(ServiceError::new(
            "InvalidPath",
            "file URI requires an absolute path",
        ));
    }
    Ok(format!("file://{}", encode_path(path)))
}

/// Return the lowercase RFC 1321 digest of a canonical local file URI.
pub fn thumbnail_key(path: &Path) -> Result<String, ServiceError> {
    Ok(uri_key(&file_uri(path)?))
}

fn uri_key(uri: &str) -> String {
    let mut key = String::with_capacity(32);
    for byte in md5(uri.as_bytes()) {
        write!(key, "{byte:02x}").expect("writing to String cannot fail");
    }
    key
}

/// Read a fresh cached PNG for the granted entry, without decoding pixels.
pub fn cached_thumbnail(
    scope: &Scope,
    relative: &str,
    size: ThumbnailSize,
    cache: &Path,
) -> Result<Option<Vec<u8>>, ServiceError> {
    let (path, source) = scope.follow_with(relative, Access::Read, libc::O_PATH)?;
    let meta = source.metadata().map_err(map_io_error)?;
    if !meta.is_file() {
        return Ok(None);
    }
    reopen_regular_input(&source)?;
    let uri = file_uri(&path)?;
    let path = cache
        .join("thumbnails")
        .join(size.folder())
        .join(format!("{}.png", uri_key(&uri)));
    let load = || -> Option<Vec<u8>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let cached = file.metadata().ok()?;
        if !cached.is_file() || cached.len() > MAX_THUMBNAIL_BYTES as u64 {
            return None;
        }
        let mut png = Vec::with_capacity(cached.len() as usize);
        File::open(fd_path(&file))
            .ok()?
            .take(MAX_THUMBNAIL_BYTES as u64 + 1)
            .read_to_end(&mut png)
            .ok()?;
        if png.len() > MAX_THUMBNAIL_BYTES {
            return None;
        }
        let seconds = source.metadata().ok()?.mtime();
        let (mtime, uri_matches) = thumbnail_fields(Png::parse(&png)?, Some(&uri))?;
        (mtime == Some(seconds) && uri_matches).then_some(png)
    };
    Ok(load())
}

/// Extract `Thumb::MTime` from well-formed PNG text without inflating pixel data.
pub fn thumbnail_mtime(png: &[u8]) -> Option<i64> {
    thumbnail_fields(Png::parse(png)?, None)?.0
}

/// Atomically publish a validated PNG to the host-owned Freedesktop cache.
///
/// The source must be a currently readable regular file. Input and final PNG
/// must fit within 8 MiB; validation also bounds the inflated scanline data.
pub fn save_cached_thumbnail(
    scope: &Scope,
    relative: &str,
    size: ThumbnailSize,
    png_bytes: &[u8],
) -> Result<(), ServiceError> {
    let cache = cache_home().ok_or_else(|| {
        ServiceError::new("NotFound", "no XDG thumbnail cache directory is configured")
    })?;
    save_at(scope, relative, size, png_bytes, &cache)
}

fn save_at(
    scope: &Scope,
    relative: &str,
    size: ThumbnailSize,
    bytes: &[u8],
    cache: &Path,
) -> Result<(), ServiceError> {
    let (path, source) = scope.follow_with(relative, Access::Read, libc::O_PATH)?;
    let source = reopen_regular_input(&source)?;
    let uri = file_uri(&path)?;
    let meta = source.metadata().map_err(map_io_error)?;
    let png = prepare_thumbnail(&uri, meta.mtime(), bytes)?;
    let (current_path, current) = scope.follow_with(relative, Access::Read, libc::O_PATH)?;
    let current = current.metadata().map_err(map_io_error)?;
    if current_path != path
        || current.dev() != meta.dev()
        || current.ino() != meta.ino()
        || current.mtime() != meta.mtime()
        || current.mtime_nsec() != meta.mtime_nsec()
    {
        return Err(ServiceError::new(
            "Io",
            "thumbnail source changed before publication",
        ));
    }
    fs::create_dir_all(cache).map_err(map_io_error)?;
    let thumbnails = private_dir(&cache.join("thumbnails"))?;
    let tier = private_dir(&fd_path(&thumbnails).join(size.folder()))?;
    let tier = fd_path(&tier);
    let (temp, mut file) = reserve_temp(&tier)?;
    let result = (|| {
        file.write_all(&png)?;
        file.sync_all()?;
        fs::rename(&temp, tier.join(format!("{}.png", uri_key(&uri))))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(map_io_error)
}

fn private_dir(path: &Path) -> Result<File, ServiceError> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(map_io_error(err)),
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .map_err(map_io_error)?;
    let meta = dir.metadata().map_err(map_io_error)?;
    // SAFETY: geteuid takes no arguments and does not access Rust memory.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(ServiceError::new(
            "PermissionDenied",
            "thumbnail cache directory is not owned by this user",
        ));
    }
    if meta.mode() & 0o7777 != 0o700 {
        rustix::fs::fchmod(&dir, rustix::fs::Mode::RWXU).map_err(|err| map_io_error(err.into()))?;
    }
    Ok(dir)
}

fn reserve_temp(tier: &Path) -> Result<(PathBuf, File), ServiceError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = tier.join(format!(".zgui-thumbnail-{}-{id}.tmp", std::process::id()));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                // A restrictive umask may drop permission bits even from mode 0600.
                if let Err(err) =
                    rustix::fs::fchmod(&file, rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR)
                {
                    let _ = fs::remove_file(&path);
                    return Err(map_io_error(err.into()));
                }
                return Ok((path, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(map_io_error(err)),
        }
    }
}

pub(super) fn prepare_thumbnail(
    uri: &str,
    mtime: i64,
    bytes: &[u8],
) -> Result<Vec<u8>, ServiceError> {
    let too_large = || ServiceError::new("TooLarge", "thumbnail exceeds the 8 MiB byte limit");
    if bytes.len() > MAX_THUMBNAIL_BYTES {
        return Err(too_large());
    }
    let invalid = || {
        ServiceError::new(
            "InvalidPng",
            "invalid PNG thumbnail or scanline data exceeds the validation limit",
        )
    };
    let png = Png::parse(bytes).ok_or_else(invalid)?;
    png.validate_pixels().ok_or_else(invalid)?;
    let mut output = Vec::with_capacity(bytes.len());
    output.extend_from_slice(PNG_SIGNATURE);
    let mut injected = false;
    for chunk in chunks(png.body) {
        if !injected && chunk.kind == b"IDAT" {
            push_text(&mut output, URI, uri.as_bytes());
            push_text(&mut output, MTIME, mtime.to_string().as_bytes());
            injected = true;
        }
        if !text_field(&chunk).is_some_and(|(name, _)| matches!(name, URI | MTIME)) {
            output.extend_from_slice(chunk.raw);
        }
    }
    if output.len() > MAX_THUMBNAIL_BYTES {
        return Err(too_large());
    }
    Ok(output)
}

fn push_text(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.extend_from_slice(&((name.len() + 1 + value.len()) as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(b"tEXt");
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(value);
    let mut crc = flate2::Crc::new();
    crc.update(&out[start..]);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

struct Chunk<'a> {
    kind: &'a [u8; 4],
    data: &'a [u8],
    raw: &'a [u8],
}

fn chunks(mut body: &[u8]) -> impl Iterator<Item = Chunk<'_>> {
    std::iter::from_fn(move || {
        let len = u32::from_be_bytes(body.get(..4)?.try_into().ok()?) as usize;
        let raw = body.get(..len.checked_add(12)?)?;
        body = &body[raw.len()..];
        Some(Chunk {
            kind: raw[4..8].try_into().ok()?,
            data: &raw[8..8 + len],
            raw,
        })
    })
}

struct Png<'a> {
    body: &'a [u8],
    idat: &'a [u8],
    compressed: u64,
    width: u64,
    height: u64,
    bits_per_pixel: u64,
    interlaced: bool,
}

impl<'a> Png<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() > MAX_THUMBNAIL_BYTES {
            return None;
        }
        let body = bytes.strip_prefix(PNG_SIGNATURE)?;
        let mut records = chunks(body);
        let ihdr = records.next()?;
        let [
            w0,
            w1,
            w2,
            w3,
            h0,
            h1,
            h2,
            h3,
            depth,
            color,
            0,
            0,
            interlace,
        ] = *ihdr.data
        else {
            return None;
        };
        let width = u64::from(u32::from_be_bytes([w0, w1, w2, w3]));
        let height = u64::from(u32::from_be_bytes([h0, h1, h2, h3]));
        let channels = match (color, depth) {
            (0, 1 | 2 | 4 | 8 | 16) | (3, 1 | 2 | 4 | 8) => 1,
            (2, 8 | 16) => 3,
            (4, 8 | 16) => 2,
            (6, 8 | 16) => 4,
            _ => return None,
        };
        if ihdr.kind != b"IHDR"
            || !valid_crc(&ihdr)
            || width == 0
            || height == 0
            || width > i32::MAX as u64
            || height > i32::MAX as u64
            || interlace > 1
        {
            return None;
        }
        let mut offset = ihdr.raw.len();
        let mut idat = None;
        let mut compressed = 0;
        let mut palette = false;
        for chunk in records {
            let end = offset + chunk.raw.len();
            if !valid_crc(&chunk)
                || !chunk.kind.iter().all(u8::is_ascii_alphabetic)
                || !chunk.kind[2].is_ascii_uppercase()
            {
                return None;
            }
            match chunk.kind {
                b"IDAT" => {
                    let (start, last_end) = idat.unwrap_or((offset, offset));
                    if last_end != offset || (color == 3 && !palette) {
                        return None;
                    }
                    idat = Some((start, end));
                    compressed += chunk.data.len() as u64;
                }
                b"PLTE" => {
                    let entries = chunk.data.len() / 3;
                    if idat.is_some()
                        || palette
                        || matches!(color, 0 | 4)
                        || !(1..=256).contains(&entries)
                        || chunk.data.len() % 3 != 0
                        || (color == 3 && entries > 1 << depth)
                    {
                        return None;
                    }
                    palette = true;
                }
                b"IEND" => {
                    let (first, last) = idat?;
                    return (chunk.data.is_empty() && end == body.len()).then_some(Self {
                        body,
                        idat: &body[first..last],
                        compressed,
                        width,
                        height,
                        bits_per_pixel: channels * u64::from(depth),
                        interlaced: interlace == 1,
                    });
                }
                kind if kind[0].is_ascii_uppercase() => return None,
                _ => {}
            }
            offset = end;
        }
        None
    }

    fn validate_pixels(&self) -> Option<()> {
        const ADAM7: [(u64, u64, u64, u64); 7] = [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ];
        let passes = if self.interlaced {
            &ADAM7[..]
        } else {
            &[(0, 0, 1, 1)]
        };
        let mut reader = Inflate {
            chunks: chunks(self.idat),
            input: &[],
            decoder: flate2::Decompress::new(true),
            compressed: self.compressed,
            finished: false,
        };
        let mut buffer = [0; 8192];
        let mut total = 0_u64;
        for &(x, y, dx, dy) in passes {
            let width = self.width.saturating_sub(x).div_ceil(dx);
            let height = self.height.saturating_sub(y).div_ceil(dy);
            if width == 0 || height == 0 {
                continue;
            }
            let row = (width * self.bits_per_pixel).div_ceil(8);
            total = total.checked_add((row + 1).checked_mul(height)?)?;
            if total > MAX_INFLATED_BYTES {
                return None;
            }
            for _ in 0..height {
                reader.read_exact(&mut buffer[..1]).ok()?;
                if buffer[0] > 4 {
                    return None;
                }
                let mut left = row as usize;
                while left != 0 {
                    let count = left.min(buffer.len());
                    reader.read_exact(&mut buffer[..count]).ok()?;
                    left -= count;
                }
            }
        }
        (reader.read(&mut buffer[..1]).ok()? == 0).then_some(())
    }
}

// Read the concatenated IDAT stream without copying it or accepting a
// truncated zlib checksum as EOF.
struct Inflate<'a, I> {
    chunks: I,
    input: &'a [u8],
    decoder: flate2::Decompress,
    compressed: u64,
    finished: bool,
}

impl<'a, I: Iterator<Item = Chunk<'a>>> Read for Inflate<'a, I> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished || buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.input.is_empty() {
                self.input = self
                    .chunks
                    .find(|chunk| !chunk.data.is_empty())
                    .map_or(&[], |chunk| chunk.data);
            }
            let before_in = self.decoder.total_in();
            let before_out = self.decoder.total_out();
            let status = self
                .decoder
                .decompress(self.input, buf, flate2::FlushDecompress::None)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let read = (self.decoder.total_in() - before_in) as usize;
            let written = (self.decoder.total_out() - before_out) as usize;
            self.input = &self.input[read..];
            if status == flate2::Status::StreamEnd {
                if self.decoder.total_in() != self.compressed {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.finished = true;
                return Ok(written);
            }
            if written != 0 {
                return Ok(written);
            }
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }
}

fn valid_crc(chunk: &Chunk<'_>) -> bool {
    let mut crc = flate2::Crc::new();
    crc.update(&chunk.raw[4..chunk.raw.len() - 4]);
    crc.sum().to_be_bytes() == chunk.raw[chunk.raw.len() - 4..]
}

fn text_field<'a>(chunk: &Chunk<'a>) -> Option<(&'a [u8], &'a [u8])> {
    if !matches!(chunk.kind, b"tEXt" | b"zTXt" | b"iTXt") {
        return None;
    }
    let split = chunk.data.iter().position(|&byte| byte == 0)?;
    Some((&chunk.data[..split], &chunk.data[split + 1..]))
}

fn thumbnail_fields(png: Png<'_>, uri: Option<&str>) -> Option<(Option<i64>, bool)> {
    let mut mtime = None;
    let mut saw_uri = false;
    let mut uri_matches = true;
    for chunk in chunks(png.body) {
        let Some((name, value)) = text_field(&chunk) else {
            continue;
        };
        if name == MTIME {
            if mtime.is_some() {
                return None;
            }
            let value = text_value(chunk.kind, value, 20)?;
            mtime = Some(std::str::from_utf8(&value).ok()?.parse().ok()?);
        } else if name == URI
            && let Some(uri) = uri
        {
            if saw_uri {
                return None;
            }
            saw_uri = true;
            uri_matches = text_value(chunk.kind, value, uri.len())?.as_ref() == uri.as_bytes();
        }
    }
    Some((mtime, uri_matches))
}

fn text_value<'a>(
    kind: &[u8; 4],
    value: &'a [u8],
    limit: usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    let (compressed, value) = match kind {
        b"zTXt" => (true, value.strip_prefix(&[0])?),
        b"iTXt" => {
            let (&flag, value) = value.split_first()?;
            let value = value.strip_prefix(&[0])?;
            let mut fields = value.splitn(3, |&byte| byte == 0);
            fields.next()?;
            fields.next()?;
            if flag > 1 {
                return None;
            }
            (flag == 1, fields.next()?)
        }
        _ => (false, value),
    };
    if compressed {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(value)
            .take(limit as u64 + 1)
            .read_to_end(&mut out)
            .ok()?;
        (out.len() <= limit).then_some(std::borrow::Cow::Owned(out))
    } else {
        (value.len() <= limit).then_some(std::borrow::Cow::Borrowed(value))
    }
}

// RFC 1321 §3.4: shifts and the integer floor of 2^32 × abs(sin(i + 1)).
fn md5(bytes: &[u8]) -> [u8; 16] {
    const S: [[u32; 4]; 4] = [
        [7, 12, 17, 22],
        [5, 9, 14, 20],
        [4, 11, 16, 23],
        [6, 10, 15, 21],
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut state = [0x67452301_u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut compress = |block: &[u8]| {
        let words: [u32; 16] = std::array::from_fn(|i| {
            u32::from_le_bytes(block[i * 4..][..4].try_into().expect("fixed block"))
        });
        let [mut a, mut b, mut c, mut d] = state;
        for (i, k) in K.into_iter().enumerate() {
            let (f, w) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let next = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(k)
                    .wrapping_add(words[w])
                    .rotate_left(S[i / 16][i % 4]),
            );
            (a, b, c, d) = (d, next, b, c);
        }
        for (word, round) in state.iter_mut().zip([a, b, c, d]) {
            *word = word.wrapping_add(round);
        }
    };
    let (chunks, tail) = bytes.as_chunks::<64>();
    for block in chunks {
        compress(block);
    }
    let mut padding = [0; 128];
    padding[..tail.len()].copy_from_slice(tail);
    padding[tail.len()] = 0x80;
    let end = if tail.len() < 56 { 64 } else { 128 };
    padding[end - 8..end].copy_from_slice(&(bytes.len() as u64 * 8).to_le_bytes());
    for block in padding[..end].as_chunks::<64>().0 {
        compress(block);
    }
    let mut result = [0; 16];
    for (bytes, word) in result.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = word.to_le_bytes();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files::FileMode,
        system_files::{EntryRef, PreviewSystemFiles, Root},
        worker::tests::TempDir,
    };
    use std::sync::Arc;

    fn thumbnail(mtime: i64, idat: &[u8]) -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        let mut record = |kind: &[u8; 4], data: &[u8]| {
            bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(data);
            let mut crc = flate2::Crc::new();
            crc.update(kind);
            crc.update(data);
            bytes.extend_from_slice(&crc.sum().to_be_bytes());
        };
        record(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]);
        record(b"tEXt", b"Thumb::URI\0file:///wrong");
        record(b"tEXt", format!("Thumb::MTime\0{mtime}").as_bytes());
        // Split the zlib stream across two chunks.
        let (first, second) = idat.split_at(idat.len() / 2);
        record(b"IDAT", first);
        record(b"IDAT", second);
        record(b"tEXt", b"Thumb::URI\0file:///duplicate");
        record(b"IEND", &[]);
        bytes
    }

    #[test]
    fn publishing_rewrites_metadata_and_invalid_input_cannot_replace_existing_thumbnail() {
        let dir = TempDir::new();
        let path = dir.join("source #1.png");
        fs::write(&path, b"source").unwrap();
        let scope = Scope::new(Root::open(path.parent().unwrap(), FileMode::Read).unwrap());
        let cache = dir.join("cache");
        let tier = cache.join("thumbnails/normal");
        let cached = tier.join(format!("{}.png", thumbnail_key(&path).unwrap()));
        let mtime = fs::metadata(&path).unwrap().mtime();
        let idat = [0x78, 0x9c, 0x63, 0x60, 0, 0, 0, 2, 0, 1];
        let input = thumbnail(mtime, &idat);
        fs::create_dir_all(&tier).unwrap();
        fs::write(&cached, &input).unwrap();
        assert!(
            cached_thumbnail(&scope, "source #1.png", ThumbnailSize::Normal, &cache)
                .unwrap()
                .is_none()
        );
        save_at(
            &scope,
            "source #1.png",
            ThumbnailSize::Normal,
            &input,
            &cache,
        )
        .unwrap();
        let published = cached_thumbnail(&scope, "source #1.png", ThumbnailSize::Normal, &cache)
            .unwrap()
            .unwrap();
        assert_eq!(thumbnail_mtime(&published), Some(mtime));
        let uri = file_uri(&path).unwrap();
        let (_, matches_uri) =
            thumbnail_fields(Png::parse(&published).unwrap(), Some(&uri)).unwrap();
        assert!(matches_uri);
        assert_eq!(fs::metadata(&cached).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&tier).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            save_at(
                &scope,
                "source #1.png",
                ThumbnailSize::Normal,
                &thumbnail(mtime, &idat[..9]),
                &cache
            )
            .unwrap_err()
            .code,
            "InvalidPng"
        );
        assert_eq!(fs::read(&cached).unwrap(), published);
        assert_eq!(fs::read_dir(&tier).unwrap().count(), 1);

        let mut preview = PreviewSystemFiles::default();
        let virtual_file = Path::new("/fixture/image.png");
        preview.seed_file_bytes(virtual_file, Arc::from(b"image".as_slice()));
        preview
            .seed_metadata(virtual_file, None, Some(42_001))
            .unwrap();
        let root = preview
            .open(virtual_file.parent().unwrap(), FileMode::Read)
            .unwrap();
        let entry = EntryRef::new(Scope::new(root), "image.png".into());
        preview
            .save_cached_thumbnail(&entry, ThumbnailSize::Normal, &input)
            .unwrap();
        let published = preview
            .thumbnail(&entry, ThumbnailSize::Normal)
            .unwrap()
            .unwrap();
        assert_eq!(thumbnail_mtime(&published), Some(42));
        assert!(
            published
                .windows(b"file:///fixture/image.png".len())
                .any(|bytes| bytes == b"file:///fixture/image.png")
        );
    }
}
