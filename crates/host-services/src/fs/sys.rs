//! Isolated Linux POSIX syscall wrappers for `host_services::fs`.
//!
//! Every other submodule under `host_services::fs` carries `#![forbid(unsafe_code)]`.

use std::{
    ffi::{CString, OsStr},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::Path,
    process::{Child, Command},
};

/// Returns the effective user ID of the current process.
pub(super) fn geteuid() -> u32 {
    // SAFETY: `geteuid` takes no arguments and has no memory preconditions.
    unsafe { libc::geteuid() }
}

/// Checks effective write+execute permission (`W_OK | X_OK`) on an already-opened directory fd.
pub(super) fn check_dir_writable_exec(dir: &File) -> io::Result<()> {
    // SAFETY: `dir` and the static C string `c"."` remain live for the duration of `faccessat`.
    let rc = unsafe {
        libc::faccessat(
            dir.as_raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Atomically renames `from` to `to` with Linux `renameat2` flags (e.g. `RENAME_NOREPLACE`, `RENAME_EXCHANGE`).
pub(super) fn rename_flags(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated C strings remain live for the duration of `renameat2`.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Opens `path` relative to `dir` (or `AT_FDCWD` when `None`) via `openat2` with `O_CLOEXEC`.
pub(super) fn open_resolved(
    dir: Option<BorrowedFd<'_>>,
    path: &OsStr,
    flags: i32,
    resolve: u64,
) -> io::Result<File> {
    let name = CString::new(path.as_bytes())?;
    let dir_fd = dir.map_or(libc::AT_FDCWD, |fd| fd.as_raw_fd());
    // SAFETY: `libc::open_how` contains only integer request fields; zero-initialization is valid.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = resolve;
    // SAFETY: `name` is NUL-terminated and `how` is initialized for the duration of `openat2`.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir_fd,
            name.as_ptr(),
            &how,
            size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `openat2` call transfers unique ownership of the new fd.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

/// Spawns `command` in a new session (`setsid`) so desktop handlers detach from the host process group.
pub(super) fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    // SAFETY: the pre-exec hook calls only the async-signal-safe `setsid` syscall.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command.spawn()
}
