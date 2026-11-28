//! Application-visible launch context, independent of the window system.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(crate) const MAX_ARGS: usize = 64;
pub(crate) const MAX_ARG_BYTES: usize = 64 * 1024;
pub(crate) const MAX_PATH_BYTES: usize = 4096;

crate::schema::object_struct! {
    #[serde(deny_unknown_fields)]
    pub(crate) struct ActivationInfo {
        pub args: Vec<String>,
        pub cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub paths: Vec<PathBuf>,
    }
}

impl ActivationInfo {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.args.len() > MAX_ARGS {
            return Err("activation accepts at most 64 application arguments");
        }
        if self.args.iter().map(String::len).sum::<usize>() > MAX_ARG_BYTES {
            return Err("activation accepts at most 64 KiB of application arguments (UTF-8)");
        }
        if self
            .cwd
            .as_ref()
            .is_some_and(|cwd| !Path::new(cwd).is_absolute() || cwd.contains('\0'))
        {
            return Err("activation cwd must be an absolute path or null");
        }
        if self.paths.len() > MAX_ARGS
            || self.paths.iter().any(|path| {
                let bytes = path.as_os_str().as_encoded_bytes();
                bytes.len() >= MAX_PATH_BYTES || bytes.contains(&0) || !path.is_absolute()
            })
        {
            return Err("activation paths must contain at most 64 absolute Linux paths");
        }
        Ok(())
    }
}

pub(crate) struct Activation {
    pub info: ActivationInfo,
    pub token: Option<String>,
}

impl ActivationInfo {
    pub(crate) fn launch(args: impl Iterator<Item = OsString>) -> Result<Self, &'static str> {
        let mut values = Vec::new();
        let mut bytes = 0;
        for arg in args {
            if values.len() == MAX_ARGS {
                return Err("activation accepts at most 64 application arguments");
            }
            let arg = arg
                .into_string()
                .map_err(|_| "application arguments must be valid UTF-8")?;
            bytes += arg.len();
            if bytes > MAX_ARG_BYTES {
                return Err("activation accepts at most 64 KiB of application arguments (UTF-8)");
            }
            values.push(arg);
        }
        let cwd = std::env::current_dir()
            .and_then(|path| path.canonicalize())
            .ok()
            .filter(|path| path.is_absolute())
            .and_then(|path| path.into_os_string().into_string().ok());
        Ok(Self {
            args: values,
            cwd,
            paths: Vec::new(),
        })
    }

    pub(crate) fn resolve_operands(&mut self) {
        // An invoking cwd can be valid POSIX text without being representable in JS.
        let raw_cwd = self
            .cwd
            .is_none()
            .then(|| std::env::current_dir().ok())
            .flatten();
        let cwd = self.cwd.as_deref().map(Path::new).or(raw_cwd.as_deref());
        let mut positional = false;
        self.paths = self
            .args
            .iter()
            .filter_map(|arg| {
                if !positional && arg.starts_with('-') {
                    positional = arg == "--";
                    return None;
                }
                if arg.is_empty() || arg.contains('\0') {
                    return None;
                }
                let path = Path::new(arg);
                let absolute;
                let path = if path.is_absolute() {
                    path
                } else {
                    absolute = cwd?.join(path);
                    &absolute
                };
                let (path, kind) = host_services::system_files::locate_dropped_entry(path).ok()?;
                (kind != host_services::system_files::EntryKind::Other
                    && path.as_os_str().len() < MAX_PATH_BYTES)
                    .then_some(path)
            })
            .collect();
    }
}

pub(crate) fn valid_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|byte| byte.is_ascii_control())
}
