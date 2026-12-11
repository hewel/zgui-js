//! Canonical file URI authorization, package image asset confinement, and race-free reads.

use std::{borrow::Cow, collections::BTreeMap, fmt, io, sync::Arc};

/// A set of canonical directory grants. Invalid prefixes confer no authority.
#[derive(Clone, Debug, Default)]
pub struct FilePrefixes(Vec<String>);

impl FilePrefixes {
    /// Retains only canonical absolute path prefixes.
    pub fn new(prefixes: &[String]) -> Self {
        Self(
            prefixes
                .iter()
                .filter(|prefix| canonical_path(prefix))
                .cloned()
                .collect(),
        )
    }

    /// Tests the lexical grant; does not follow symlinks or open the path.
    pub fn permits(&self, uri: &str) -> bool {
        file_path(uri).is_some_and(|path| self.0.iter().any(|prefix| beneath(&path, prefix)))
    }

    /// Reads a regular file confined to its granted directory, up to 64 MiB.
    ///
    /// # Errors
    /// Fails closed on invalid URIs, symlink escapes, and unsupported platforms.
    pub fn read(&self, uri: &str) -> io::Result<Vec<u8>> {
        let path = file_path(uri).ok_or_else(|| denied_file_uri(uri))?;
        let prefix = self
            .0
            .iter()
            .filter(|prefix| beneath(&path, prefix))
            .min_by_key(|prefix| prefix.len())
            .ok_or_else(|| denied_file_uri(uri))?;
        read_beneath(prefix, path[prefix.len()..].trim_start_matches('/'))
    }
}

/// Builds the canonical `PermissionDenied` error for an unauthorized `file://` image URI.
#[must_use]
pub fn denied_file_uri(uri: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("image source is not an authorized file URI: {uri}"),
    )
}

/// Builds the canonical `PermissionDenied` error for an undeclared package image source.
#[must_use]
pub fn undeclared_package_asset(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("image source is not a declared package asset: {name}"),
    )
}

/// Returns whether `name` is a normalized relative package asset path without traversal or scheme.
#[must_use]
pub fn canonical_package_asset(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains([':', '\\', '?', '#'])
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// File-URI access mode for confined live or deterministic fixture sessions.
#[derive(Clone, Debug, Default)]
pub enum FileAccess {
    #[default]
    Denied,
    Live(Arc<FilePrefixes>),
    Fixture(Arc<BTreeMap<String, Arc<[u8]>>>),
}

impl FileAccess {
    /// Permits `openat2`-confined live regular-file reads beneath canonical `prefixes`.
    #[must_use]
    pub fn live(prefixes: &[String]) -> Self {
        Self::Live(Arc::new(FilePrefixes::new(prefixes)))
    }

    /// Permits deterministic in-memory fixture reads for URIs matching canonical `prefixes`.
    #[must_use]
    pub fn fixtures(
        prefixes: &[String],
        files: impl IntoIterator<Item = (String, Arc<[u8]>)>,
    ) -> Self {
        let prefixes = FilePrefixes::new(prefixes);
        Self::Fixture(Arc::new(
            files
                .into_iter()
                .filter(|(uri, _)| prefixes.permits(uri))
                .collect(),
        ))
    }

    /// Returns whether `uri` is permitted by the active live prefixes or fixture map.
    #[must_use]
    pub fn permits(&self, uri: &str) -> bool {
        match self {
            Self::Denied => false,
            Self::Live(prefixes) => prefixes.permits(uri),
            Self::Fixture(files) => files.contains_key(uri),
        }
    }

    /// Looks up owned fixture bytes for `uri` when running in fixture mode.
    #[must_use]
    pub fn fixture(&self, uri: &str) -> Option<Arc<[u8]>> {
        match self {
            Self::Fixture(files) => files.get(uri).cloned(),
            Self::Denied | Self::Live(_) => None,
        }
    }

    /// Re-verifies the lexical grant and reads the confined regular file on a worker thread.
    ///
    /// # Errors
    /// Returns `PermissionDenied` when live file access is not active or `uri` escapes grants.
    pub fn read_live(&self, uri: &str) -> io::Result<Vec<u8>> {
        let Self::Live(prefixes) = self else {
            return Err(denied_file_uri(uri));
        };
        prefixes.read(uri)
    }
}

/// Kind of in-memory encoded image bytes retained by an [`ImageSourceResolver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetainedSourceKind {
    PackageAsset,
    FixtureFile,
}

/// Resolution outcome for a `file://` URI request.
#[derive(Clone, Debug)]
pub enum ResolvedFileSource {
    /// Defer confined filesystem open to the background decode worker.
    Live,
    /// Immediate in-memory fixture bytes.
    Fixture(Arc<[u8]>),
    /// Unauthorized URI.
    Denied,
}

/// Resolution outcome for a relative package asset path.
#[derive(Clone, Debug)]
pub enum ResolvedPackageSource {
    /// Unrestricted host mode: allow direct filesystem path probing/decoding.
    Unrestricted,
    /// Verified in-memory package bytes.
    Package(Arc<[u8]>),
    /// Undeclared or non-canonical package path.
    Denied,
}

/// Host-owned authority governing package assets, `file://` prefixes, and fixture image sources.
pub trait ImageSourceResolver: Send + Sync + fmt::Debug {
    /// Whether relative paths, legacy byte URLs, and CSS resource URLs are restricted to declared assets.
    fn is_restricted(&self) -> bool;

    /// Returns up to `limit` declared asset names in deterministic order plus the omitted count.
    fn declarations(&self, limit: usize) -> (Vec<String>, u64);

    /// Checks whether a `file://` URI is lexically permitted.
    fn permits_file(&self, uri: &str) -> bool;

    /// Resolves a `file://` URI for worker execution without touching the filesystem on the owner thread.
    fn resolve_file(&self, uri: &str) -> ResolvedFileSource;

    /// Reads a live `file://` URI on a worker thread under `openat2` confinement.
    ///
    /// # Errors
    /// Fails closed if `uri` is unauthorized, non-regular, a symlink escape, or exceeds 64 MiB.
    fn read_live_file(&self, uri: &str) -> io::Result<Vec<u8>>;

    /// Checks whether a relative package path is permitted when restricted.
    fn permits_package_asset(&self, name: &str) -> bool;

    /// Resolves a relative package asset path without touching the filesystem.
    fn resolve_package_asset(&self, name: &str) -> ResolvedPackageSource;

    /// Visits in-memory retained encoded buffers for session memory-ledger accounting.
    fn visit_retained_sources(&self, visitor: &mut dyn FnMut(RetainedSourceKind, &str, &[u8]));
}

/// Standard confined resolver combining optional declared package assets with [`FileAccess`].
#[derive(Clone, Debug, Default)]
pub struct ConfinedImageSources {
    assets: Option<Arc<BTreeMap<String, Arc<[u8]>>>>,
    files: FileAccess,
}

impl ConfinedImageSources {
    /// Unrestricted resolver (no package asset allowlist and no `file://` grants).
    #[must_use]
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// Restricts relative image paths to exact declared canonical package asset names.
    #[must_use]
    pub fn package_assets(assets: impl IntoIterator<Item = (String, Arc<[u8]>)>) -> Self {
        Self {
            assets: Some(Arc::new(assets.into_iter().collect())),
            files: FileAccess::Denied,
        }
    }

    /// Replaces the `file://` authority with confined live directory prefixes.
    #[must_use]
    pub fn with_file_prefixes(mut self, prefixes: &[String]) -> Self {
        self.files = FileAccess::live(prefixes);
        self
    }

    /// Replaces the `file://` authority with deterministic in-memory fixture files.
    #[must_use]
    pub fn with_fixture_files(
        mut self,
        prefixes: &[String],
        files: impl IntoIterator<Item = (String, Arc<[u8]>)>,
    ) -> Self {
        self.files = FileAccess::fixtures(prefixes, files);
        self
    }
}

impl ImageSourceResolver for ConfinedImageSources {
    fn is_restricted(&self) -> bool {
        self.assets.is_some()
    }

    fn declarations(&self, limit: usize) -> (Vec<String>, u64) {
        let Some(assets) = &self.assets else {
            return (Vec::new(), 0);
        };
        (
            assets.keys().take(limit).cloned().collect(),
            assets.len().saturating_sub(limit) as u64,
        )
    }

    fn permits_file(&self, uri: &str) -> bool {
        self.files.permits(uri)
    }

    fn resolve_file(&self, uri: &str) -> ResolvedFileSource {
        match &self.files {
            FileAccess::Live(_) if self.files.permits(uri) => ResolvedFileSource::Live,
            FileAccess::Live(_) | FileAccess::Denied => ResolvedFileSource::Denied,
            FileAccess::Fixture(files) => files
                .get(uri)
                .cloned()
                .map_or(ResolvedFileSource::Denied, ResolvedFileSource::Fixture),
        }
    }

    fn read_live_file(&self, uri: &str) -> io::Result<Vec<u8>> {
        self.files.read_live(uri)
    }

    fn permits_package_asset(&self, name: &str) -> bool {
        match &self.assets {
            None => true,
            Some(assets) => canonical_package_asset(name) && assets.contains_key(name),
        }
    }

    fn resolve_package_asset(&self, name: &str) -> ResolvedPackageSource {
        match &self.assets {
            None => ResolvedPackageSource::Unrestricted,
            Some(assets) => assets
                .get(name)
                .filter(|_| canonical_package_asset(name))
                .cloned()
                .map_or(
                    ResolvedPackageSource::Denied,
                    ResolvedPackageSource::Package,
                ),
        }
    }

    fn visit_retained_sources(&self, visitor: &mut dyn FnMut(RetainedSourceKind, &str, &[u8])) {
        if let Some(assets) = &self.assets {
            for (name, bytes) in assets.iter() {
                visitor(RetainedSourceKind::PackageAsset, name, bytes);
            }
        }
        if let FileAccess::Fixture(files) = &self.files {
            for (uri, bytes) in files.iter() {
                visitor(RetainedSourceKind::FixtureFile, uri, bytes);
            }
        }
    }
}

fn canonical_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|relative| {
        relative.is_empty()
            || (!relative.contains('\\')
                && !relative.chars().any(char::is_control)
                && relative
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."))
    })
}

fn beneath(path: &str, prefix: &str) -> bool {
    if prefix == "/" {
        return path != "/";
    }
    path.strip_prefix(prefix)
        .is_some_and(|tail| tail.starts_with('/'))
}

fn file_path(uri: &str) -> Option<Cow<'_, str>> {
    let path = uri.strip_prefix("file://")?;
    if !path.starts_with('/')
        || !path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@%".contains(&byte))
    {
        return None;
    }
    let path = if path.contains('%') {
        let mut decoded = Vec::with_capacity(path.len());
        let mut bytes = path.bytes();
        while let Some(byte) = bytes.next() {
            if byte != b'%' {
                decoded.push(byte);
                continue;
            }
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            let byte = (hi * 16 + lo) as u8;
            if byte == b'/' {
                return None;
            }
            decoded.push(byte);
        }
        Cow::Owned(String::from_utf8(decoded).ok()?)
    } else {
        Cow::Borrowed(path)
    };
    canonical_path(&path).then_some(path)
}

#[cfg(target_os = "linux")]
fn read_beneath(prefix: &str, relative: &str) -> io::Result<Vec<u8>> {
    use std::{fs::File, io::Read, os::fd::AsRawFd};

    use rustix::fs::{self, FileType, Mode, OFlags, ResolveFlags};

    const MAX_ENCODED_BYTES: u64 = 64 * 1024 * 1024;
    let dir_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let root = fs::open("/", dir_flags, Mode::empty())?;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS;
    let dir = if prefix == "/" {
        root
    } else {
        fs::openat2(
            root,
            &prefix[1..],
            dir_flags,
            Mode::empty(),
            resolve | ResolveFlags::NO_SYMLINKS,
        )?
    };
    let fd = fs::openat2(
        dir,
        relative,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        resolve,
    )?;
    let stat = fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image source is not a regular file",
        ));
    }
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "image file exceeds the 64 MiB encoded size limit",
        )
    };
    let size = u64::try_from(stat.st_size).map_err(|_| too_large())?;
    if size > MAX_ENCODED_BYTES {
        return Err(too_large());
    }

    // Use the already-confined inode. Reopening its original spelling would race path replacement;
    // opening for reading before fstat could block on a FIFO or trigger device side effects.
    let file = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    let mut bytes = Vec::with_capacity(size as usize + 1);
    file.take(MAX_ENCODED_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ENCODED_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(not(target_os = "linux"))]
fn read_beneath(_prefix: &str, _relative: &str) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "live file image authority requires Linux",
    ))
}
