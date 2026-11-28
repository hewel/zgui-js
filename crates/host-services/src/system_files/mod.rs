//! POSIX system files. Workspace handles do not use this authority or resolver.

mod descriptor;
mod external;
mod jobs;
mod metadata;
mod path;
mod preview;
mod read;
mod rename;
mod thumbnail;
mod trash;
mod volumes;
mod watcher;

pub use descriptor::{DescriptorRole, OpenedDescriptor, open_workspace_regular_input};
pub use external::{external_url, launch_external};

pub use jobs::{
    Conflict, ConflictAction, ConflictResolution, EntryRef, Job, JobResult, Progress, run_job,
};
use metadata::paginate;
pub use metadata::{DirPage, EntryInfo, EntryKind, ReadOptions, SortBy, SortDirection, mime};
pub use path::{Root, Scope, locate_dropped_entry};
pub use preview::{PreviewSystemFiles, valid_preview_path};
pub use rename::{RenameItem, RenameItemResult, RenameOutcome, RenameReport};
pub use thumbnail::{
    ThumbnailSize, cache_home, cached_thumbnail, file_uri, save_cached_thumbnail, thumbnail_key,
    thumbnail_mtime,
};
pub use trash::{Trash, TrashEntry};
pub use volumes::{Volume, list_volumes};
pub use watcher::{SystemDirectoryWatcher, SystemWatchBatch};
