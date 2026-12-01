//! Unified host filesystem services: dual-track authority (`workspace` confined roots vs
//! `system-dir` desktop roots), persistent per-app `Grant` ledger, XDG Portal dialogs,
//! workspace/system watchers, POSIX operations, and run-wide `FixtureFs` virtual filesystem.
//!
//! All `unsafe` POSIX syscall wrappers are isolated in the private leaf module `sys`;
//! every other submodule under `fs` enforces `#![forbid(unsafe_code)]`.
#![deny(unsafe_code)]

pub mod authority;
pub mod fixture;
pub mod grants;
pub mod portal;
#[allow(unsafe_code)]
mod sys;
pub mod system;
pub mod watch;
pub mod workspace;

pub use authority::{FileMode, GrantKind, HandleKind, PersistableGrant, WorkspaceGrantCeiling};
pub use fixture::{FixtureFs, FixtureFsBuilder, ScriptedDialog, ScriptedDialogKind, valid_preview_path};
pub use grants::{
    GrantRecord, GrantScope, MAX_GRANTS_PER_APP, authorize_system_grant, clear_grants,
    generate_bookmark_token, list_grants, persist_grant, resolve_grant_store_path,
    restore_system_grant, restore_workspace_grant, revoke_grant, revoke_workspace_grant,
};
pub use portal::{PortalDialogKind, decode_file_uri, run_file_chooser};
pub use system::{
    Conflict, ConflictAction, ConflictResolution, DescriptorRole, DirPage, EntryInfo, EntryKind,
    EntryRef, Job, JobResult, OpenedDescriptor, Progress, ReadOptions, RenameItem,
    RenameItemResult, RenameOutcome, RenameReport, Root, Scope, SortBy, SortDirection,
    ThumbnailSize, Trash, TrashEntry, Volume, cache_home, cached_thumbnail, external_url, file_uri,
    launch_external, list_volumes, locate_dropped_entry, mime, open_workspace_regular_input,
    run_job, save_cached_thumbnail, thumbnail_key, thumbnail_mtime,
};
pub use watch::{DirectoryWatcher, SystemDirectoryWatcher, SystemWatchBatch};
pub use workspace::{
    DEFAULT_WATCH_DEBOUNCE_MS, DialogFilter, DialogOptions, DirEntry, FileStat, MAX_DIR_ENTRIES,
    MAX_READ_BYTES, MAX_WATCH_DEBOUNCE_MS, MAX_WRITE_BYTES, MIN_WATCH_DEBOUNCE_MS, WatchEvent,
    WatchEventKind, atomic_write_bytes, mkdir_scoped, parse_relative_segments, read_dir_entries,
    read_file_bytes, read_file_text, remove_scoped, rename_scoped, resolve_documents_dir,
    resolve_scoped_path, stat_path,
};
