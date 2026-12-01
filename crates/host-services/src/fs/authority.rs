//! Dual-track filesystem authority types (`workspace` vs `system-dir`), grant ceilings,
//! and compile-time proof of persistable authorization (`PersistableGrant`).
#![forbid(unsafe_code)]

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ServiceError;

/// Access level granted to a file or directory capability handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileMode {
    Read,
    ReadWrite,
}

impl FileMode {
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadWrite => "readwrite",
        }
    }
}

/// Kind of confined workspace filesystem handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandleKind {
    File,
    Dir,
}

/// Persistent filesystem authority kind, distinct from live handle kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantKind {
    WorkspaceFile,
    WorkspaceDir,
    SystemDir,
}

impl From<HandleKind> for GrantKind {
    fn from(kind: HandleKind) -> Self {
        match kind {
            HandleKind::File => Self::WorkspaceFile,
            HandleKind::Dir => Self::WorkspaceDir,
        }
    }
}

impl GrantKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceFile => "workspace-file",
            Self::WorkspaceDir => "workspace-dir",
            Self::SystemDir => "system-dir",
        }
    }

    #[must_use]
    pub const fn workspace_kind(self) -> Option<HandleKind> {
        match self {
            Self::WorkspaceFile => Some(HandleKind::File),
            Self::WorkspaceDir => Some(HandleKind::Dir),
            Self::SystemDir => None,
        }
    }
}

/// The active package's maximum authority for persisted workspace handles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceGrantCeiling {
    Disabled,
    ReadOnly,
    #[default]
    ReadWrite,
}

impl WorkspaceGrantCeiling {
    /// Check authority before materializing a workspace handle or persisting a workspace grant.
    pub fn authorize(self, kind: GrantKind, mode: FileMode) -> Result<HandleKind, ServiceError> {
        match kind.workspace_kind() {
            Some(kind)
                if match self {
                    Self::ReadWrite => true,
                    Self::ReadOnly => !mode.can_write(),
                    Self::Disabled => false,
                } =>
            {
                Ok(kind)
            }
            _ => Err(ServiceError::new(
                "E_CAPABILITY",
                "grant exceeds the package workspace grant capability",
            )),
        }
    }

    /// Mint a compile-time `PersistableGrant` proof for a workspace handle within this ceiling.
    pub fn authorize_persist<'a>(
        self,
        kind: HandleKind,
        path: &'a Path,
        mode: FileMode,
    ) -> Result<PersistableGrant<'a>, ServiceError> {
        let grant_kind = GrantKind::from(kind);
        self.authorize(grant_kind, mode)?;
        Ok(PersistableGrant {
            kind: grant_kind,
            path,
            mode,
        })
    }
}

/// Compile-time proof that a filesystem handle has been checked against its track's persistence
/// rules (`WorkspaceGrantCeiling` for workspace handles, or whole-directory user authorization +
/// write ceiling for `system-dir` roots).
#[derive(Clone, Copy, Debug)]
pub struct PersistableGrant<'a> {
    kind: GrantKind,
    path: &'a Path,
    mode: FileMode,
}

impl<'a> PersistableGrant<'a> {
    pub(crate) const fn new_system(path: &'a Path, mode: FileMode) -> Self {
        Self {
            kind: GrantKind::SystemDir,
            path,
            mode,
        }
    }

    #[must_use]
    pub const fn kind(self) -> GrantKind {
        self.kind
    }

    #[must_use]
    pub const fn path(self) -> &'a Path {
        self.path
    }

    #[must_use]
    pub const fn mode(self) -> FileMode {
        self.mode
    }
}
