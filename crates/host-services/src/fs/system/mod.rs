//! POSIX desktop filesystem (`openat2` pinning, cross-root `Scope`, jobs, Trash, thumbnails,
//! volumes, desktop launcher, and non-recursive inode-pinned watching).
//!
//! Every submodule under `system` carries `#![forbid(unsafe_code)]`; all raw syscalls live in
//! `crate::fs::sys`.
#![forbid(unsafe_code)]

pub(crate) mod descriptor;
pub(crate) mod external;
pub(crate) mod jobs;
pub(crate) mod metadata;
pub(crate) mod path;
pub(crate) mod read;
pub(crate) mod rename;
pub(crate) mod thumbnail;
pub(crate) mod trash;
pub(crate) mod volumes;
pub(crate) mod watcher;

pub use descriptor::{DescriptorRole, OpenedDescriptor, open_workspace_regular_input};
pub use external::{external_url, launch_external};
pub use jobs::{
    Conflict, ConflictAction, ConflictResolution, EntryRef, Job, JobResult, Progress, run_job,
};
pub use metadata::{DirPage, EntryInfo, EntryKind, ReadOptions, SortBy, SortDirection, mime};
pub use path::{Root, Scope, locate_dropped_entry};
pub use rename::{RenameItem, RenameItemResult, RenameOutcome, RenameReport};
pub use thumbnail::{
    ThumbnailSize, cache_home, cached_thumbnail, file_uri, save_cached_thumbnail, thumbnail_key,
    thumbnail_mtime,
};
pub use trash::{Trash, TrashEntry};
pub use volumes::{Volume, list_volumes};
pub use watcher::{SystemDirectoryWatcher, SystemWatchBatch};
