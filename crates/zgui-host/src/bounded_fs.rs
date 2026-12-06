//! Bounded regular-file reading for contained artifact trees and CLI inputs.

use std::{
    error::Error,
    fmt,
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Component, Path},
};

#[derive(Debug)]
pub(crate) enum BoundedReadError {
    InvalidPath,
    Symlink,
    NotRegularFile,
    TooLarge { limit: u64 },
    Io(io::Error),
}

impl fmt::Display for BoundedReadError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => out.write_str("path must be canonical and relative"),
            Self::Symlink => out.write_str("symbolic links are rejected"),
            Self::NotRegularFile => out.write_str("path must refer to a regular file"),
            Self::TooLarge { limit } => write!(out, "file exceeds {limit} byte limit"),
            Self::Io(error) => error.fmt(out),
        }
    }
}

impl Error for BoundedReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for BoundedReadError {
    fn from(error: io::Error) -> Self {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Self::Symlink;
        }
        Self::Io(error)
    }
}

/// Validates that `name` is a canonical, non-empty relative path without escapes.
pub(crate) fn relative_path(name: &str) -> Result<&Path, BoundedReadError> {
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('\\')
        || name.contains('\0')
        || name.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        || path.components().any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(BoundedReadError::InvalidPath);
    }
    Ok(path)
}

/// Opens a regular file inside `root`, rejecting symlinks along every relative component.
pub(crate) fn open_contained(root: &Path, relative: &str, limit: u64) -> Result<(File, u64), BoundedReadError> {
    let relative = relative_path(relative)?;
    #[cfg(unix)]
    {
        open_contained_unix(root, relative, limit)
    }
    #[cfg(not(unix))]
    {
        open_contained_fallback(root, relative, limit)
    }
}

#[cfg(unix)]
fn open_contained_unix(root: &Path, relative: &Path, limit: u64) -> Result<(File, u64), BoundedReadError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn to_cstring(bytes: &[u8]) -> Result<CString, BoundedReadError> {
        CString::new(bytes).map_err(|_| BoundedReadError::InvalidPath)
    }

    fn retry_open(mut op: impl FnMut() -> libc::c_int) -> Result<OwnedFd, BoundedReadError> {
        loop {
            let fd = op();
            if fd >= 0 {
                // SAFETY: `fd >= 0` is a freshly opened descriptor owned exclusively here.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }

    let root_c = to_cstring(root.as_os_str().as_bytes())?;
    // Anchor traversal on an open directory descriptor for `root` so concurrent ancestor renames
    // or symlink swaps cannot redirect subsequent relative component opens outside `root`.
    let mut dir_fd = retry_open(|| {
        // SAFETY: `root_c` is a valid NUL-terminated path.
        unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) }
    })?;

    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(BoundedReadError::InvalidPath);
        };
        let name_c = to_cstring(name.as_bytes())?;
        if components.peek().is_some() {
            // Omit `O_DIRECTORY` here: on Linux `O_DIRECTORY | O_NOFOLLOW` fails with `ENOTDIR`
            // instead of `ELOOP` on a symlink. Open with `O_NOFOLLOW | O_NONBLOCK` so any symlink
            // atomically reports `ELOOP`, then verify the opened fd is a directory via `fstat`.
            let next_fd = retry_open(|| {
                // SAFETY: `dir_fd` is a live directory fd and `name_c` is NUL-terminated.
                unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        name_c.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                }
            })?;
            let next_file = File::from(next_fd);
            if !next_file.metadata()?.is_dir() {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR).into());
            }
            dir_fd = next_file.into();
        } else {
            let leaf_fd = retry_open(|| {
                // SAFETY: `dir_fd` is a live directory fd and `name_c` is NUL-terminated.
                unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        name_c.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                }
            })?;
            return validate_open_file(File::from(leaf_fd), limit);
        }
    }
    Err(BoundedReadError::InvalidPath)
}

#[cfg(not(unix))]
fn open_contained_fallback(root: &Path, relative: &Path, limit: u64) -> Result<(File, u64), BoundedReadError> {
    let mut resolved = std::path::PathBuf::from(root);
    let mut leaf = None;
    for component in relative.components() {
        resolved.push(component);
        let metadata = std::fs::symlink_metadata(&resolved)?;
        if metadata.file_type().is_symlink() {
            return Err(BoundedReadError::Symlink);
        }
        leaf = Some(metadata);
    }
    let metadata = leaf.ok_or(BoundedReadError::InvalidPath)?;
    if !metadata.is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    if metadata.len() > limit {
        return Err(BoundedReadError::TooLarge { limit });
    }
    let mut options = OpenOptions::new();
    options.read(true);
    validate_open_file(options.open(&resolved)?, limit)
}

/// Reads a contained regular file whose length never exceeds `limit` bytes.
pub(crate) fn read_contained(root: &Path, relative: &str, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let (file, declared_len) = open_contained(root, relative, limit)?;
    read_bounded_reader(file, (declared_len.min(limit)) as usize, limit)
}

/// Reads an explicit host/CLI input file, permitting symlinks while rejecting special or oversized targets.
pub(crate) fn read_input(path: &Path, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let (file, declared_len) = validate_open_file(options.open(path)?, limit)?;
    read_bounded_reader(file, (declared_len.min(limit)) as usize, limit)
}

fn validate_open_file(file: File, limit: u64) -> Result<(File, u64), BoundedReadError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    let len = metadata.len();
    if len > limit {
        return Err(BoundedReadError::TooLarge { limit });
    }
    Ok((file, len))
}

fn read_bounded_reader(mut reader: impl Read, capacity: usize, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::with_capacity(capacity);
    reader.by_ref().take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(BoundedReadError::TooLarge { limit });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "zgui-bounded-fs-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn contained_reads_reject_traversal_symlinks_non_regular_files_and_oversized_payloads() {
        let dir = TempDir::new();
        let nested = dir.0.join("sub");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("ok.txt"), b"hello").unwrap();
        fs::write(dir.0.join("big.txt"), b"0123456789").unwrap();

        assert_eq!(read_contained(&dir.0, "sub/ok.txt", 16).unwrap(), b"hello");

        for bad in ["", "../escape", "/abs", "./rel", "sub//ok.txt", "sub\\ok.txt", "a\0b"] {
            assert!(matches!(read_contained(&dir.0, bad, 16), Err(BoundedReadError::InvalidPath)), "{bad:?}");
        }

        assert!(matches!(read_contained(&dir.0, "sub", 16), Err(BoundedReadError::NotRegularFile)));
        assert!(matches!(read_contained(&dir.0, "big.txt", 5), Err(BoundedReadError::TooLarge { limit: 5 })));

        #[cfg(unix)]
        {
            let deep = nested.join("inner");
            fs::create_dir(&deep).unwrap();
            fs::write(deep.join("leaf.txt"), b"nested").unwrap();
            assert_eq!(read_contained(&dir.0, "sub/inner/leaf.txt", 16).unwrap(), b"nested");

            std::os::unix::fs::symlink(nested.join("ok.txt"), dir.0.join("leaf-link.txt")).unwrap();
            assert!(matches!(read_contained(&dir.0, "leaf-link.txt", 16), Err(BoundedReadError::Symlink)));

            std::os::unix::fs::symlink(&nested, dir.0.join("dir-link")).unwrap();
            assert!(matches!(read_contained(&dir.0, "dir-link/ok.txt", 16), Err(BoundedReadError::Symlink)));
            assert!(matches!(read_contained(&dir.0, "dir-link", 16), Err(BoundedReadError::Symlink)));

            std::os::unix::fs::symlink(nested.join("ok.txt"), dir.0.join("file-link")).unwrap();
            assert!(matches!(read_contained(&dir.0, "file-link/child.txt", 16), Err(BoundedReadError::Symlink)));

            std::os::unix::fs::symlink(dir.0.join("missing"), dir.0.join("dangling")).unwrap();
            assert!(matches!(read_contained(&dir.0, "dangling", 16), Err(BoundedReadError::Symlink)));
            assert!(matches!(read_contained(&dir.0, "dangling/child.txt", 16), Err(BoundedReadError::Symlink)));

            assert!(matches!(read_contained(&dir.0, "big.txt/child.txt", 16), Err(BoundedReadError::Io(_))));
        }
    }

    #[test]
    fn input_reads_allow_symlinks_while_rejecting_directories_fifos_and_growth() {
        let dir = TempDir::new();
        let target = dir.0.join("real.json");
        fs::write(&target, b"{}").unwrap();
        assert!(matches!(read_input(&dir.0, 64), Err(BoundedReadError::NotRegularFile)));

        #[cfg(unix)]
        {
            let symlink = dir.0.join("alias.json");
            std::os::unix::fs::symlink(&target, &symlink).unwrap();
            assert_eq!(read_input(&symlink, 64).unwrap(), b"{}");

            let fifo = dir.0.join("pipe");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: `c_fifo` is a valid NUL-terminated path inside an exclusively owned temporary directory.
            let status = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
            assert_eq!(status, 0);
            assert!(matches!(read_input(&fifo, 64), Err(BoundedReadError::NotRegularFile)));
            assert!(matches!(read_contained(&dir.0, "pipe", 64), Err(BoundedReadError::NotRegularFile)));
        }

        assert!(matches!(read_input(&target, 1), Err(BoundedReadError::TooLarge { limit: 1 })));
        let grew = read_bounded_reader(io::Cursor::new(b"123456"), 4, 4);
        assert!(matches!(grew, Err(BoundedReadError::TooLarge { limit: 4 })));
    }
}
