use std::{
    fs::File,
    os::fd::{AsRawFd, OwnedFd},
};

use super::path::{Access, Scope, fd_path};
use crate::{ServiceError, files::map_io_error};

/// Host-authored reason a scoped descriptor was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DescriptorRole {
    RegularInput,
    #[serde(rename = "archive-destination")]
    ArchiveDestinationDir,
}

/// One owned, close-on-exec descriptor and its authorized role.
#[derive(Debug)]
pub struct OpenedDescriptor {
    pub fd: OwnedFd,
    pub role: DescriptorRole,
}

impl Scope {
    /// Open a readable regular file with an independent file offset.
    ///
    /// Follows links only according to the scope's active root rules. Non-regular
    /// inodes are rejected before opening for I/O, so FIFOs cannot block the caller.
    pub fn open_regular_input(&self, relative: &str) -> Result<OwnedFd, ServiceError> {
        let (_, pinned) = self.follow_with(relative, Access::Read, libc::O_PATH)?;
        Ok(reopen_regular_input(&pinned)?.into())
    }

    /// Open a writable-authority directory for a trusted archive extractor.
    ///
    /// The returned directory descriptor has `O_RDONLY`; this is not a kernel jail.
    pub fn open_archive_destination_dir(&self, relative: &str) -> Result<OwnedFd, ServiceError> {
        self.require_listable()?;
        let (_, dir) =
            self.follow_with(relative, Access::Write, libc::O_RDONLY | libc::O_DIRECTORY)?;
        if !dir.metadata().map_err(map_io_error)?.is_dir() {
            return Err(ServiceError::new(
                "InvalidPath",
                "expected an archive destination directory",
            ));
        }
        // SAFETY: the directory descriptor and constant C string are live for the call.
        if unsafe {
            libc::faccessat(
                dir.as_raw_fd(),
                c".".as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        } != 0
        {
            return Err(map_io_error(std::io::Error::last_os_error()));
        }
        Ok(dir.into())
    }
}

/// Reopen an exact canonical workspace file without following replacement links.
pub fn open_workspace_regular_input(path: &std::path::Path) -> Result<OwnedFd, ServiceError> {
    let pinned = super::path::pin(path, libc::O_PATH).map_err(super::path::path_error)?;
    Ok(reopen_regular_input(&pinned)?.into())
}

pub(super) fn reopen_regular_input(pinned: &File) -> Result<File, ServiceError> {
    if !pinned.metadata().map_err(map_io_error)?.is_file() {
        return Err(not_regular());
    }
    // Reopen the pinned inode, not its original pathname. File::open installs CLOEXEC.
    File::open(fd_path(pinned)).map_err(map_io_error)
}

pub(super) fn not_regular() -> ServiceError {
    ServiceError::new("InvalidPath", "expected a regular file")
}
