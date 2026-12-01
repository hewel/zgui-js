#![forbid(unsafe_code)]

use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::FileExt,
};

use super::Scope;
use crate::{ServiceError, fs::workspace::map_io_error};

impl Scope {
    /// Read the entire regular file as UTF-8 on the caller's I/O worker.
    /// Returns `TooLarge` rather than truncating.
    pub fn read_file_text(&self, relative: &str, max_bytes: usize) -> Result<String, ServiceError> {
        let file = File::from(self.open_regular_input(relative)?);
        let mut bytes = Vec::new();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(map_io_error)?;
        if bytes.len() > max_bytes {
            return Err(too_large());
        }
        decode_text(bytes)
    }

    /// Read at most `max_bytes` from a regular file starting at `offset`.
    /// EOF may yield fewer bytes; no file cursor is modified.
    pub fn read_file_bytes(
        &self,
        relative: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ServiceError> {
        check_range(offset, max_bytes)?;
        let file = File::from(self.open_regular_input(relative)?);
        let mut out = Vec::new();
        while out.len() < max_bytes {
            let start = out.len();
            let end = start + (max_bytes - start).min(64 * 1024);
            out.resize(end, 0);
            match file.read_at(&mut out[start..], offset + start as u64) {
                Ok(0) => {
                    out.truncate(start);
                    break;
                }
                Ok(n) => out.truncate(start + n),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => out.truncate(start),
                Err(error) => return Err(map_io_error(error)),
            }
        }
        Ok(out)
    }
}

pub(crate) fn check_range(offset: u64, max_bytes: usize) -> Result<(), ServiceError> {
    if offset.saturating_add(max_bytes.saturating_sub(1) as u64) > i64::MAX as u64 {
        return Err(ServiceError::new(
            "InvalidOffset",
            "file read range exceeds supported offsets",
        ));
    }
    Ok(())
}

pub(crate) fn decode_text(bytes: Vec<u8>) -> Result<String, ServiceError> {
    String::from_utf8(bytes)
        .map_err(|_| ServiceError::new("InvalidUtf8", "file is not valid UTF-8"))
}

pub(crate) fn too_large() -> ServiceError {
    ServiceError::new("TooLarge", "file exceeds the requested byte limit")
}
