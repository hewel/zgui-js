//! Unified in-memory virtual filesystem, persistent grant ledger, scripted dialogs, volumes,
//! Trash, thumbnail cache, and directory watchers shared across a preview `FixtureRuntime`.
//!
//! Zero host filesystem or D-Bus access occurs here.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak, atomic::AtomicBool},
};

use crate::{
    ServiceError,
    fs::{
        authority::{FileMode, PersistableGrant, WorkspaceGrantCeiling},
        grants::{
            GrantRecord, GrantScope, MAX_GRANTS_PER_APP, authorize_system_grant, grant_limit,
            grant_not_found, matching_grant,
        },
        system::{
            Conflict, ConflictAction, ConflictResolution, DescriptorRole, DirPage, EntryInfo,
            EntryKind, EntryRef, Job, JobResult, Progress, ReadOptions, RenameItem, RenameOutcome,
            RenameReport, Root, Scope, SystemDirectoryWatcher, SystemWatchBatch, ThumbnailSize,
            TrashEntry, Volume,
            descriptor::not_regular,
            jobs::{Run, alternate_name, append_name},
            metadata::paginate,
            mime,
            path::{Access, denied, encode_name, entry_only_denied, locate_drop},
            read::{check_range, decode_text, too_large},
            rename::{Plan, Snapshot, basename},
            thumbnail::{file_uri, prepare_thumbnail},
            trash::unavailable,
            watcher::WatchPort,
        },
        workspace::{
            DirEntry, FileStat, MAX_DIR_ENTRIES, MAX_READ_BYTES, MAX_WRITE_BYTES, WatchEvent,
            WatchEventKind, parse_relative_segments,
        },
    },
    locale::LocaleContext,
};

/// Scripted workspace file/directory dialog response queued by a preview fixture.
#[derive(Clone, Debug)]
pub struct ScriptedDialog {
    pub kind: ScriptedDialogKind,
    pub path: Option<String>,
}

/// Workspace file-chooser dialog variant for preview scripting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptedDialogKind {
    OpenFile,
    SaveFile,
    OpenDirectory,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

struct WorkspaceWatcher {
    root: PathBuf,
    recursive: bool,
    pending: VecDeque<Vec<WatchEvent>>,
    wake: Wake,
}

#[derive(Debug)]
struct CachedPng {
    mtime: i64,
    bytes: Arc<[u8]>,
}

#[derive(Debug)]
struct Archived {
    info: TrashEntry,
    original: PathBuf,
    tree: Vec<(PathBuf, Node)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Node {
    body: Body,
    mode: u32,
    mtime: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Body {
    Dir,
    File(Arc<[u8]>),
    GeneratedFile(u64),
    Symlink(PathBuf),
}

impl Body {
    fn kind(&self) -> EntryKind {
        match self {
            Self::Dir => EntryKind::Dir,
            Self::File(_) | Self::GeneratedFile(_) => EntryKind::File,
            Self::Symlink(_) => EntryKind::Symlink,
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::Dir => 0,
            Self::File(bytes) => bytes.len() as u64,
            Self::GeneratedFile(size) => *size,
            Self::Symlink(target) => target.as_os_str().len() as u64,
        }
    }

    fn read(&self, offset: u64, max_bytes: usize) -> Result<Vec<u8>, ServiceError> {
        let count = self.size().saturating_sub(offset).min(max_bytes as u64) as usize;
        match self {
            Self::File(bytes) if count != 0 => Ok(bytes[offset as usize..][..count].to_vec()),
            Self::File(_) => Ok(Vec::new()),
            Self::GeneratedFile(_) => Ok(vec![0; count]),
            _ => Err(not_regular()),
        }
    }

    fn same_seed_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Dir, Self::Dir) => true,
            (Self::File(a), Self::File(b)) => a.as_ref() == b.as_ref(),
            (Self::GeneratedFile(a), Self::GeneratedFile(b)) => a == b,
            (Self::File(bytes), Self::GeneratedFile(0))
            | (Self::GeneratedFile(0), Self::File(bytes)) => bytes.is_empty(),
            (Self::Symlink(a), Self::Symlink(b)) => a == b,
            _ => false,
        }
    }
}

impl Node {
    fn directory() -> Self {
        Self {
            body: Body::Dir,
            mode: 0o755,
            mtime: 0,
        }
    }

    fn require_readable(&self) -> Result<(), ServiceError> {
        if self.mode & 0o444 == 0 {
            return Err(ServiceError::new(
                "PermissionDenied",
                "fixture file is not readable",
            ));
        }
        Ok(())
    }
}

struct VirtualState {
    nodes: BTreeMap<PathBuf, Node>,
    grants: Vec<GrantRecord>,
    next_token: u64,
    workspace_dialogs: VecDeque<ScriptedDialog>,
    system_dialogs: VecDeque<Option<PathBuf>>,
    workspace_watchers: BTreeMap<u64, WorkspaceWatcher>,
    next_workspace_watcher_id: u64,
    system_watches: BTreeMap<PathBuf, Vec<Weak<WatchPort>>>,
    thumbnails: BTreeMap<(PathBuf, &'static str), CachedPng>,
    trash: BTreeMap<String, Archived>,
    next_trash: u64,
}

impl Default for VirtualState {
    fn default() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(PathBuf::from("/"), Node::directory());
        Self {
            nodes,
            grants: Vec::new(),
            next_token: 1,
            workspace_dialogs: VecDeque::new(),
            system_dialogs: VecDeque::new(),
            workspace_watchers: BTreeMap::new(),
            next_workspace_watcher_id: 1,
            system_watches: BTreeMap::new(),
            thumbnails: BTreeMap::new(),
            trash: BTreeMap::new(),
            next_trash: 0,
        }
    }
}

/// Validated builder for `FixtureFs`; merges identical entries across `services.files` and
/// `services.systemFiles`, and rejects conflicting contents, symlink targets, or file-vs-dir kinds.
#[derive(Default)]
pub struct FixtureFsBuilder {
    state: VirtualState,
    volumes: Vec<Volume>,
    trash_unavailable: bool,
    seen_tokens: BTreeSet<String>,
}

impl FixtureFsBuilder {
    fn ensure_ancestors_dir(&mut self, path: &Path) -> Result<(), String> {
        for ancestor in path.ancestors().skip(1) {
            if let Some(existing) = self.state.nodes.get(ancestor) {
                if !matches!(existing.body, Body::Dir) {
                    return Err(format!(
                        "fixture filesystem conflict: ancestor {ancestor:?} of {path:?} is not a directory"
                    ));
                }
            } else {
                self.state
                    .nodes
                    .insert(ancestor.to_owned(), Node::directory());
            }
        }
        Ok(())
    }

    fn seed_node(&mut self, path: &Path, node: Node) -> Result<(), String> {
        let normalized = normalize_abs_path(path);
        self.ensure_ancestors_dir(&normalized)?;
        if let Some(existing) = self.state.nodes.get(&normalized) {
            if existing.body.same_seed_as(&node.body) {
                return Ok(());
            }
            return Err(format!(
                "fixture filesystem conflict at {normalized:?}: incompatible entries seeded across files and systemFiles"
            ));
        }
        self.state.nodes.insert(normalized, node);
        Ok(())
    }

    /// Seed a virtual directory and its missing ancestor directories.
    pub fn seed_dir(&mut self, path: &Path) -> Result<(), String> {
        self.seed_node(path, Node::directory())
    }

    /// Seed a generated zero-filled file without allocating its contents.
    pub fn seed_generated_file(&mut self, path: &Path, size: u64) -> Result<(), String> {
        self.seed_node(
            path,
            Node {
                body: Body::GeneratedFile(size),
                mode: 0o644,
                mtime: 0,
            },
        )
    }

    /// Seed file bytes independently of the host filesystem.
    pub fn seed_file_bytes(&mut self, path: &Path, bytes: Arc<[u8]>) -> Result<(), String> {
        self.seed_node(
            path,
            Node {
                body: Body::File(bytes),
                mode: 0o644,
                mtime: 0,
            },
        )
    }

    /// Seed a symlink without resolving its target.
    pub fn seed_symlink(&mut self, path: &Path, target: PathBuf) -> Result<(), String> {
        self.seed_node(
            path,
            Node {
                body: Body::Symlink(target),
                mode: 0o777,
                mtime: 0,
            },
        )
    }

    /// Seed optional POSIX mode and modification time on an already seeded entry.
    pub fn seed_metadata(
        &mut self,
        path: &Path,
        mode: Option<u32>,
        modified_ms: Option<i64>,
    ) -> Result<(), String> {
        let normalized = normalize_abs_path(path);
        let node = self
            .state
            .nodes
            .get_mut(&normalized)
            .ok_or_else(|| format!("fixture systemFiles metadata {path:?}: entry not found"))?;
        if let Some(mode) = mode {
            node.mode = mode & 0o7777;
        }
        if let Some(mtime) = modified_ms {
            node.mtime = mtime;
        }
        Ok(())
    }

    /// Seed encoded PNG bytes and their virtual `Thumb::MTime`.
    pub fn seed_thumbnail(
        &mut self,
        path: PathBuf,
        size: ThumbnailSize,
        mtime: i64,
        bytes: Vec<u8>,
    ) {
        self.state.thumbnails.insert(
            (normalize_abs_path(&path), size.folder()),
            CachedPng {
                mtime,
                bytes: bytes.into(),
            },
        );
    }

    /// Queue a scripted workspace file/directory dialog response.
    pub fn push_workspace_dialog(&mut self, dialog: ScriptedDialog) {
        self.state.workspace_dialogs.push_back(dialog);
    }

    /// Queue a scripted system directory dialog response.
    pub fn push_system_dialog(&mut self, path: Option<PathBuf>) {
        self.state
            .system_dialogs
            .push_back(path.map(|p| normalize_abs_path(&p)));
    }

    /// Seed a persisted grant record into the unified per-app grant ledger.
    pub fn seed_grant(&mut self, mut record: GrantRecord) -> Result<(), String> {
        if self.state.grants.len() >= MAX_GRANTS_PER_APP {
            return Err("fixture grant count exceeds the per-app limit".into());
        }
        if record.token.is_empty()
            || record.token.len() > 256
            || !self.seen_tokens.insert(record.token.clone())
        {
            return Err("fixture grant has invalid or duplicate token".into());
        }
        if !valid_preview_path(&record.scope.path) {
            return Err(format!(
                "fixture grant path is not canonical absolute: {:?}",
                record.scope.path
            ));
        }
        record.scope.path = normalize_abs_str(&record.scope.path);
        self.state.grants.push(record);
        Ok(())
    }

    pub fn set_volumes(&mut self, volumes: Vec<Volume>) {
        self.volumes = volumes;
    }

    pub fn set_trash_unavailable(&mut self, unavailable: bool) {
        self.trash_unavailable = unavailable;
    }

    pub fn build(self) -> FixtureFs {
        FixtureFs {
            state: Mutex::new(self.state),
            volumes: self.volumes,
            trash_unavailable: self.trash_unavailable,
        }
    }
}

/// Run-wide deterministic in-memory filesystem and grant ledger shared across `Generation` reloads.
#[derive(Default)]
pub struct FixtureFs {
    state: Mutex<VirtualState>,
    pub volumes: Vec<Volume>,
    pub trash_unavailable: bool,
}

impl FixtureFs {
    #[must_use]
    pub fn builder() -> FixtureFsBuilder {
        FixtureFsBuilder::default()
    }

    fn state(&self) -> MutexGuard<'_, VirtualState> {
        self.state.lock().expect("fixture filesystem lock poisoned")
    }

    // -------------------------------------------------------------------------
    // Shared inspection and scripted dialogs
    // -------------------------------------------------------------------------

    /// Reports whether `path` is a directory without following a final symlink.
    #[must_use]
    pub fn is_dir_no_follow(&self, path: &Path) -> bool {
        let normalized = normalize_abs_path(path);
        normalized == Path::new("/")
            || matches!(
                self.state().nodes.get(&normalized),
                Some(Node {
                    body: Body::Dir,
                    ..
                })
            )
    }

    /// Consumes the next scripted workspace dialog response matching `kind`.
    pub fn take_workspace_dialog(
        &self,
        kind: ScriptedDialogKind,
    ) -> Result<Option<String>, ServiceError> {
        let mut state = self.state();
        let Some(next) = state.workspace_dialogs.pop_front() else {
            return Err(ServiceError::new(
                "E_FIXTURE_CONTRACT",
                "preview fixture has no scripted dialog response queued",
            ));
        };
        if next.kind != kind {
            return Err(ServiceError::new(
                "E_FIXTURE_CONTRACT",
                format!(
                    "scripted dialog mismatch: expected {:?}, got {:?}",
                    kind, next.kind
                ),
            ));
        }
        Ok(next.path.map(|p| normalize_abs_str(&p)))
    }

    /// Consumes the next scripted system directory dialog response.
    pub fn take_system_dialog(&self) -> Result<Option<PathBuf>, ServiceError> {
        self.state().system_dialogs.pop_front().ok_or_else(|| {
            ServiceError::new(
                "E_FIXTURE_MISSING_SERVICE",
                "fixture has no system directory dialog response",
            )
        })
    }

    // -------------------------------------------------------------------------
    // Unified Grant ledger (shared by workspace bookmarks & system-dir grants)
    // -------------------------------------------------------------------------

    /// Persists a pre-authorized grant into the shared run-wide ledger using caller-supplied time.
    pub fn persist_grant(
        &self,
        grant: PersistableGrant<'_>,
        now_ms: u64,
    ) -> Result<String, ServiceError> {
        let mut state = self.state();
        let kind = grant.kind();
        let path_str = grant
            .path()
            .to_str()
            .ok_or_else(|| ServiceError::new("InvalidPath", "fixture grant path must be UTF-8"))?;
        let normalized = normalize_abs_str(path_str);
        if let Some((_, existing)) =
            matching_grant(&mut state.grants, kind, &normalized, grant.mode())
        {
            return Ok(existing.token.clone());
        }
        if state.grants.len() >= MAX_GRANTS_PER_APP {
            return Err(grant_limit());
        }
        let token = loop {
            let id = state.next_token;
            state.next_token += 1;
            let token = format!("preview-bookmark-{id:08x}");
            if state.grants.iter().all(|record| record.token != token) {
                break token;
            }
        };
        let label = normalized
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_owned();
        state.grants.push(GrantRecord {
            token: token.clone(),
            kind,
            scope: GrantScope { path: normalized },
            label,
            mode: grant.mode(),
            created_ms: now_ms,
        });
        Ok(token)
    }

    /// Restores a workspace grant, enforcing `ceiling` AND verifying the target still exists.
    pub fn restore_workspace_grant(
        &self,
        token: &str,
        ceiling: WorkspaceGrantCeiling,
    ) -> Result<GrantRecord, ServiceError> {
        let state = self.state();
        let record = state
            .grants
            .iter()
            .find(|b| b.token == token)
            .ok_or_else(grant_not_found)?;
        let handle_kind = ceiling.authorize(record.kind, record.mode)?;
        let resolved = state.resolve(Path::new(&record.scope.path))?;
        let node = state.node(&resolved)?;
        let expected_match = match handle_kind {
            crate::fs::HandleKind::Dir => matches!(node.body, Body::Dir),
            crate::fs::HandleKind::File => {
                matches!(node.body, Body::File(_) | Body::GeneratedFile(_))
            }
        };
        if !expected_match {
            return Err(ServiceError::new(
                "InvalidPath",
                "restored workspace grant target kind no longer matches",
            ));
        }
        let mut restored = record.clone();
        restored.scope.path = resolved.to_string_lossy().into_owned();
        Ok(restored)
    }

    /// Restores a `system-dir` grant under `allow_write`, reopening the virtual directory root.
    pub fn restore_system_grant(
        &self,
        token: &str,
        allow_write: bool,
    ) -> Result<Root, ServiceError> {
        let state = self.state();
        let record = state
            .grants
            .iter()
            .find(|record| record.token == token)
            .ok_or_else(|| ServiceError::new("NotFound", "system grant is missing or revoked"))?;
        authorize_system_grant(record, allow_write)?;
        let path = Path::new(&record.scope.path);
        let root = state.reopen_system(path, record.mode)?;
        Ok(root.with_user_authorization())
    }

    #[must_use]
    pub fn list_grants(&self) -> Vec<GrantRecord> {
        self.state().grants.clone()
    }

    pub fn clear_grants(&self) -> usize {
        let mut state = self.state();
        let removed = state.grants.len();
        state.grants.clear();
        removed
    }

    pub fn revoke_grant(&self, token: &str) -> bool {
        self.revoke_where(token, |_| true)
    }

    pub fn revoke_workspace_grant(&self, token: &str) -> bool {
        self.revoke_where(token, |record| record.kind.workspace_kind().is_some())
    }

    fn revoke_where(&self, token: &str, includes: impl Fn(&GrantRecord) -> bool) -> bool {
        let mut state = self.state();
        let before = state.grants.len();
        state
            .grants
            .retain(|b| b.token != token || !includes(b));
        state.grants.len() != before
    }

    // -------------------------------------------------------------------------
    // Confined Workspace operations (hidden symlinks, 16 MiB cap, 10k dir cap)
    // -------------------------------------------------------------------------

    /// Strictly resolves `rel_path` beneath `root`, rejecting `..` and symlink escapes.
    pub fn resolve_workspace_scoped(
        &self,
        root: &str,
        rel_path: &str,
        allow_missing_leaf: bool,
    ) -> Result<String, ServiceError> {
        let state = self.state();
        let resolved = state.resolve_workspace_scoped(
            &normalize_abs_path(Path::new(root)),
            rel_path,
            allow_missing_leaf,
        )?;
        Ok(resolved.to_string_lossy().into_owned())
    }

    pub fn read_workspace_bytes(
        &self,
        abs_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ServiceError> {
        let cap = max_bytes.min(MAX_READ_BYTES);
        let path = normalize_abs_path(Path::new(abs_path));
        let state = self.state();
        match state.nodes.get(&path) {
            Some(node) if matches!(node.body, Body::File(_) | Body::GeneratedFile(_)) => {
                if node.body.size() > cap as u64 {
                    return Err(ServiceError::new(
                        "TooLarge",
                        format!("file exceeds read byte limit of {cap} bytes"),
                    ));
                }
                node.body.read(0, cap)
            }
            Some(_) => Err(ServiceError::new(
                "InvalidPath",
                "target is not a regular file",
            )),
            None => Err(ServiceError::new(
                "NotFound",
                format!("file not found: {}", path.display()),
            )),
        }
    }

    pub fn read_workspace_text(
        &self,
        abs_path: &str,
        max_bytes: usize,
    ) -> Result<String, ServiceError> {
        let bytes = self.read_workspace_bytes(abs_path, max_bytes)?;
        String::from_utf8(bytes)
            .map_err(|err| ServiceError::new("InvalidUtf8", err.utf8_error().to_string()))
    }

    pub fn write_workspace_bytes(
        &self,
        abs_path: &str,
        bytes: Vec<u8>,
        now_ms: u64,
    ) -> Result<(), ServiceError> {
        if bytes.len() > MAX_WRITE_BYTES {
            return Err(ServiceError::new(
                "TooLarge",
                format!("write payload exceeds maximum of {MAX_WRITE_BYTES} bytes"),
            ));
        }
        let path = normalize_abs_path(Path::new(abs_path));
        let wakes = {
            let mut state = self.state();
            let parent = path.parent().unwrap_or_else(|| Path::new("/"));
            if !matches!(
                state.nodes.get(parent),
                Some(Node {
                    body: Body::Dir,
                    ..
                })
            ) {
                return Err(ServiceError::new(
                    "NotFound",
                    "parent directory does not exist",
                ));
            }
            let existed = state.nodes.contains_key(&path);
            if matches!(
                state.nodes.get(&path),
                Some(Node {
                    body: Body::Dir,
                    ..
                })
            ) {
                return Err(ServiceError::new(
                    "InvalidPath",
                    "cannot overwrite directory with file",
                ));
            }
            state.nodes.insert(
                path.clone(),
                Node {
                    body: Body::File(Arc::from(bytes)),
                    mode: 0o644,
                    mtime: i64::try_from(now_ms).unwrap_or(i64::MAX),
                },
            );
            state.notify_workspace_watchers(
                &path,
                if existed {
                    WatchEventKind::Modify
                } else {
                    WatchEventKind::Create
                },
            )
        };
        for wake in wakes {
            wake();
        }
        Ok(())
    }

    pub fn stat_workspace(&self, abs_path: &str) -> Result<FileStat, ServiceError> {
        let path = normalize_abs_path(Path::new(abs_path));
        let state = self.state();
        match state.nodes.get(&path) {
            Some(node) if matches!(node.body, Body::File(_) | Body::GeneratedFile(_)) => {
                Ok(FileStat {
                    is_file: true,
                    is_dir: false,
                    size: node.body.size(),
                    modified_ms: Some(u64::try_from(node.mtime).unwrap_or(0)),
                })
            }
            Some(Node {
                body: Body::Dir, ..
            }) => Ok(FileStat {
                is_file: false,
                is_dir: true,
                size: 0,
                modified_ms: None,
            }),
            Some(Node {
                body: Body::Symlink(_),
                ..
            }) => Err(ServiceError::new("E_PATH_ESCAPE", "unresolved symlink")),
            None => Err(ServiceError::new(
                "NotFound",
                format!("path not found: {}", path.display()),
            )),
            Some(_) => unreachable!(),
        }
    }

    pub fn read_workspace_dir(
        &self,
        root: &str,
        dir_path: &str,
    ) -> Result<Vec<DirEntry>, ServiceError> {
        let root = normalize_abs_path(Path::new(root));
        let dir = normalize_abs_path(Path::new(dir_path));
        let state = self.state();
        if !matches!(
            state.nodes.get(&dir),
            Some(Node {
                body: Body::Dir,
                ..
            })
        ) {
            return Err(ServiceError::new(
                "NotFound",
                format!("directory not found: {}", dir.display()),
            ));
        }
        let mut entries = Vec::new();
        for (child, node) in state.subtree(&dir) {
            if child.parent() != Some(dir.as_path()) {
                continue;
            }
            let Some(name) = child.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if entries.len() >= MAX_DIR_ENTRIES {
                return Err(ServiceError::new(
                    "E_LIMIT",
                    format!("directory listing exceeds {MAX_DIR_ENTRIES} entries"),
                ));
            }
            match &node.body {
                Body::File(_) | Body::GeneratedFile(_) => entries.push(DirEntry {
                    name: name.to_owned(),
                    is_file: true,
                    is_dir: false,
                    size: node.body.size(),
                }),
                Body::Dir => entries.push(DirEntry {
                    name: name.to_owned(),
                    is_file: false,
                    is_dir: true,
                    size: 0,
                }),
                Body::Symlink(target) => {
                    let resolved = resolve_link_target(&dir, target);
                    if !is_within_root(&resolved, &root) {
                        continue;
                    }
                    match state.nodes.get(&resolved) {
                        Some(target_node)
                            if matches!(
                                target_node.body,
                                Body::File(_) | Body::GeneratedFile(_)
                            ) =>
                        {
                            entries.push(DirEntry {
                                name: name.to_owned(),
                                is_file: true,
                                is_dir: false,
                                size: target_node.body.size(),
                            });
                        }
                        Some(Node {
                            body: Body::Dir, ..
                        }) => entries.push(DirEntry {
                            name: name.to_owned(),
                            is_file: false,
                            is_dir: true,
                            size: 0,
                        }),
                        _ => {}
                    }
                }
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    pub fn mkdir_workspace(
        &self,
        root: &str,
        rel_path: &str,
        recursive: bool,
    ) -> Result<(), ServiceError> {
        let segments = parse_relative_segments(rel_path)?;
        if segments.is_empty() {
            return Err(ServiceError::new(
                "InvalidPath",
                "mkdir requires a non-empty relative path",
            ));
        }
        let root = normalize_abs_path(Path::new(root));
        let wakes = {
            let mut state = self.state();
            let mut wakes = Vec::new();
            if recursive {
                let mut cur = root;
                for seg in segments {
                    let next = cur.join(seg);
                    match state.nodes.get(&next) {
                        Some(Node {
                            body: Body::Dir, ..
                        }) => cur = next,
                        Some(_) => {
                            return Err(ServiceError::new(
                                "AlreadyExists",
                                "path component exists and is not a directory",
                            ));
                        }
                        None => {
                            state.nodes.insert(next.clone(), Node::directory());
                            wakes.extend(
                                state.notify_workspace_watchers(&next, WatchEventKind::Create),
                            );
                            cur = next;
                        }
                    }
                }
            } else {
                let target = state.resolve_workspace_scoped(&root, rel_path, true)?;
                if state.nodes.contains_key(&target) {
                    return Err(ServiceError::new(
                        "AlreadyExists",
                        "directory already exists",
                    ));
                }
                let parent = target.parent().unwrap_or_else(|| Path::new("/"));
                if !matches!(
                    state.nodes.get(parent),
                    Some(Node {
                        body: Body::Dir,
                        ..
                    })
                ) {
                    return Err(ServiceError::new(
                        "NotFound",
                        "parent directory does not exist",
                    ));
                }
                state.nodes.insert(target.clone(), Node::directory());
                wakes.extend(state.notify_workspace_watchers(&target, WatchEventKind::Create));
            }
            wakes
        };
        for wake in wakes {
            wake();
        }
        Ok(())
    }

    pub fn rename_workspace(
        &self,
        root: &str,
        from_rel: &str,
        to_rel: &str,
    ) -> Result<(), ServiceError> {
        if from_rel.is_empty() || to_rel.is_empty() {
            return Err(ServiceError::new(
                "InvalidPath",
                "rename requires non-empty source and destination paths",
            ));
        }
        let root = normalize_abs_path(Path::new(root));
        let wakes = {
            let mut state = self.state();
            let from = state.resolve_workspace_scoped(&root, from_rel, false)?;
            let to = state.resolve_workspace_scoped(&root, to_rel, true)?;
            if from == root || to == root {
                return Err(ServiceError::new(
                    "InvalidPath",
                    "cannot rename the authorized directory root itself",
                ));
            }
            let parent = to.parent().unwrap_or_else(|| Path::new("/"));
            if !matches!(
                state.nodes.get(parent),
                Some(Node {
                    body: Body::Dir,
                    ..
                })
            ) {
                return Err(ServiceError::new(
                    "NotFound",
                    "destination parent directory does not exist",
                ));
            }
            let tree = state.take_tree(&from);
            state.place_tree(&to, tree);
            state.notify_workspace_watchers(&to, WatchEventKind::Rename)
        };
        for wake in wakes {
            wake();
        }
        Ok(())
    }

    pub fn remove_workspace(
        &self,
        root: &str,
        rel_path: &str,
        recursive: bool,
    ) -> Result<(), ServiceError> {
        if rel_path.is_empty() {
            return Err(ServiceError::new(
                "InvalidPath",
                "cannot remove directory root",
            ));
        }
        let root = normalize_abs_path(Path::new(root));
        let wakes = {
            let mut state = self.state();
            let target = state.resolve_workspace_scoped(&root, rel_path, false)?;
            if target == root {
                return Err(ServiceError::new(
                    "InvalidPath",
                    "cannot remove directory root",
                ));
            }
            let has_children = state.subtree(&target).nth(1).is_some();
            if has_children && !recursive {
                return Err(ServiceError::new("Io", "directory is not empty"));
            }
            state.take_tree(&target);
            state.notify_workspace_watchers(&target, WatchEventKind::Remove)
        };
        for wake in wakes {
            wake();
        }
        Ok(())
    }

    pub fn add_workspace_watcher(&self, root: &str, recursive: bool, wake: Wake) -> u64 {
        let mut state = self.state();
        let id = state.next_workspace_watcher_id;
        state.next_workspace_watcher_id += 1;
        state.workspace_watchers.insert(
            id,
            WorkspaceWatcher {
                root: normalize_abs_path(Path::new(root)),
                recursive,
                pending: VecDeque::new(),
                wake,
            },
        );
        id
    }

    pub fn remove_workspace_watcher(&self, id: u64) {
        self.state().workspace_watchers.remove(&id);
    }

    pub fn take_workspace_watcher_events(&self, id: u64) -> Option<Vec<WatchEvent>> {
        self.state()
            .workspace_watchers
            .get_mut(&id)?
            .pending
            .pop_front()
    }

    // -------------------------------------------------------------------------
    // Desktop System-Files operations (shared underlying tree)
    // -------------------------------------------------------------------------

    /// Obtain a virtual system root, following a symlink only for a new explicit grant.
    pub fn open_system(&self, path: &Path, mode: FileMode) -> Result<Root, ServiceError> {
        self.state().open_system(path, mode)
    }

    /// Restore a virtual system root without widening the persisted path.
    pub fn reopen_system(&self, path: &Path, mode: FileMode) -> Result<Root, ServiceError> {
        self.state().reopen_system(path, mode)
    }

    /// Locate a drop in the fixture without following the final symlink.
    pub fn locate_dropped_entry(&self, path: &Path) -> Result<(PathBuf, EntryKind), ServiceError> {
        let state = self.state();
        locate_drop(
            path,
            |parent| state.resolve(parent),
            |path| Ok(state.node(path)?.body.kind()),
        )
    }

    /// Resolve a granted virtual entry for a drag offer or external open.
    pub fn follow(&self, entry: &EntryRef, mode: FileMode) -> Result<PathBuf, ServiceError> {
        self.state().follow(
            entry,
            if mode.can_write() {
                Access::Write
            } else {
                Access::Read
            },
        )
    }

    /// Validate and identify a descriptor source without opening a real descriptor.
    pub fn descriptor_path(
        &self,
        entry: &EntryRef,
        role: DescriptorRole,
    ) -> Result<PathBuf, ServiceError> {
        let state = self.state();
        match role {
            DescriptorRole::RegularInput => Ok(state.readable_file(entry)?.0),
            DescriptorRole::ArchiveDestinationDir => {
                entry.scope.require_listable()?;
                let path = state.follow(entry, Access::Write)?;
                state.require_dir(&path)?;
                if path != Path::new("/") {
                    let node = state.node(&path)?;
                    node.require_readable()?;
                    if node.mode & 0o222 == 0 || node.mode & 0o111 == 0 {
                        return Err(ServiceError::new(
                            "PermissionDenied",
                            "fixture directory is not writable",
                        ));
                    }
                }
                Ok(path)
            }
        }
    }

    /// Resolve an existing clipboard entry without following its final symlink.
    pub fn selection_path(
        &self,
        entry: &EntryRef,
        mode: FileMode,
    ) -> Result<PathBuf, ServiceError> {
        let access = if mode.can_write() {
            Access::Write
        } else {
            Access::Read
        };
        let state = self.state();
        if entry.relative_path.is_empty() {
            entry.scope.require_listable()?;
            let path = state.follow(entry, access)?;
            state.require_dir(&path)?;
            return Ok(path);
        }
        let path = state.leaf(entry, access)?;
        entry
            .scope
            .check_leaf_kind(state.node(&path)?.body.kind())?;
        Ok(path)
    }

    /// Inspect the final link itself and separately report target status.
    pub fn lstat(&self, entry: &EntryRef) -> Result<EntryInfo, ServiceError> {
        let state = self.state();
        let path = if entry.relative_path.is_empty() {
            state.follow(entry, Access::Read)?
        } else {
            state.leaf(entry, Access::Read)?
        };
        state.info(&path, entry.relative_path.clone())
    }

    /// List and collate a page with the same semantics as the POSIX adapter.
    pub fn read_dir(
        &self,
        entry: &EntryRef,
        options: &ReadOptions,
        locale: &LocaleContext,
    ) -> Result<DirPage, ServiceError> {
        entry.scope.require_listable()?;
        let (path, entries) = {
            let state = self.state();
            let path = state.follow(entry, Access::Read)?;
            state.require_dir(&path)?;
            let entries = state
                .subtree(&path)
                .filter(|(child, _)| child.parent() == Some(&path))
                .filter_map(|(child, _)| {
                    let name = child.file_name()?;
                    if !options.include_hidden && name.as_encoded_bytes().starts_with(b".") {
                        return None;
                    }
                    Some(state.info(child, encode_name(name)))
                })
                .collect::<Result<Vec<_>, _>>()?;
            (path, entries)
        };
        paginate(entries, &path, &entry.relative_path, options, locale)
    }

    /// Read a virtual regular file without silent text truncation.
    pub fn read_file_text(
        &self,
        entry: &EntryRef,
        max_bytes: usize,
    ) -> Result<String, ServiceError> {
        let state = self.state();
        let (_, node) = state.readable_file(entry)?;
        if node.body.size() > max_bytes as u64 {
            return Err(too_large());
        }
        decode_text(node.body.read(0, max_bytes)?)
    }

    /// Read a byte range at a position; EOF may shorten the result.
    pub fn read_file_bytes(
        &self,
        entry: &EntryRef,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ServiceError> {
        check_range(offset, max_bytes)?;
        self.state()
            .readable_file(entry)?
            .1
            .body
            .read(offset, max_bytes)
    }

    /// Publish a thumbnail against the virtual file's metadata, never touching XDG paths.
    pub fn save_cached_thumbnail(
        &self,
        entry: &EntryRef,
        size: ThumbnailSize,
        bytes: &[u8],
    ) -> Result<(), ServiceError> {
        let mut state = self.state();
        let (path, node) = state.readable_file(entry)?;
        let mtime = node.mtime.div_euclid(1000);
        let bytes = prepare_thumbnail(&file_uri(&path)?, mtime, bytes)?;
        state.thumbnails.insert(
            (path, size.folder()),
            CachedPng {
                mtime,
                bytes: bytes.into(),
            },
        );
        Ok(())
    }

    /// Register a virtual system directory subscription; fixture deliveries supply the timing.
    pub fn watch_directory(
        &self,
        entry: &EntryRef,
        _debounce_ms: u64,
        wake: Wake,
    ) -> Result<SystemDirectoryWatcher, ServiceError> {
        entry.scope.require_listable()?;
        let mut state = self.state();
        let path = state.follow(entry, Access::Read)?;
        state.require_dir(&path)?;
        let (watch, feed) = SystemDirectoryWatcher::preview(wake);
        let feeds = state.system_watches.entry(path).or_default();
        feeds.retain(|feed| feed.strong_count() > 0);
        feeds.push(feed);
        Ok(watch)
    }

    /// Deliver a scripted batch to system watchers of exactly this canonical fixture directory.
    pub fn trigger_directory_watch(
        &self,
        directory: &Path,
        batch: SystemWatchBatch,
    ) -> Result<(), ServiceError> {
        for event in &batch.events {
            basename(&event.path)?;
        }
        let feeds = {
            let mut state = self.state();
            let Some(feeds) = state.system_watches.get_mut(directory) else {
                return Ok(());
            };
            let active: Vec<_> = feeds.iter().filter_map(Weak::upgrade).collect();
            if batch.invalidated || active.is_empty() {
                state.system_watches.remove(directory);
            }
            active
        };
        for feed in feeds {
            feed.publish_preview(&batch);
        }
        Ok(())
    }

    /// Return bytes only for the current virtual mtime and requested size.
    pub fn thumbnail(
        &self,
        entry: &EntryRef,
        size: ThumbnailSize,
    ) -> Result<Option<Arc<[u8]>>, ServiceError> {
        let state = self.state();
        let path = state.follow(entry, Access::Read)?;
        let node = state.node(&path)?;
        if node.body.kind() != EntryKind::File {
            return Ok(None);
        }
        node.require_readable()?;
        Ok(state
            .thumbnails
            .get(&(path, size.folder()))
            .and_then(|cached| {
                (cached.mtime == node.mtime.div_euclid(1000)).then(|| cached.bytes.clone())
            }))
    }

    /// Run the desktop file job contract with deterministic in-memory outcomes.
    pub fn run_job(
        &self,
        job: Job,
        cancelled: &AtomicBool,
        mut conflict: impl FnMut(Conflict) -> ConflictResolution,
        mut progress: impl FnMut(&Progress),
    ) -> Result<JobResult, ServiceError> {
        let mut run = Run::new(cancelled, &mut conflict, &mut progress);
        if !matches!(&job, Job::Rename { .. }) {
            run.check()?;
        }
        match job {
            Job::Copy {
                sources,
                destination,
            } => self.transfer(sources, &destination, FileMode::Read, &mut run)?,
            Job::Move {
                sources,
                destination,
            } => self.transfer(sources, &destination, FileMode::ReadWrite, &mut run)?,
            Job::Rename { directory, items } => {
                return self
                    .rename(directory, items, &mut run)
                    .map(JobResult::Rename);
            }
            Job::RemovePermanent { entries, recursive } => {
                run.state.items_total = entries.len();
                for entry in entries {
                    run.check()?;
                    {
                        let mut state = self.state();
                        let path = state.named(&entry)?;
                        state.node(&path)?;
                        if !recursive && state.subtree(&path).nth(1).is_some() {
                            return Err(ServiceError::new("Io", "directory is not empty"));
                        }
                        state.take_tree(&path);
                    }
                    run.item_done(entry.relative_path);
                }
            }
            Job::Mkdir { entry } => self.create(entry, Node::directory(), &mut run)?,
            Job::CreateSymlink { entry, target } => {
                if target.is_empty() || target.contains('\0') {
                    return Err(ServiceError::new("InvalidPath", "invalid symlink target"));
                }
                self.create(
                    entry,
                    Node {
                        body: Body::Symlink(target.into()),
                        mode: 0o777,
                        mtime: 0,
                    },
                    &mut run,
                )?;
            }
            Job::SetPermissions { entry, mode } => {
                {
                    let mut state = self.state();
                    let path = state.follow(&entry, Access::Write)?;
                    state.nodes.get_mut(&path).ok_or_else(not_found)?.mode = mode & 0o7777;
                }
                run.single_done(entry.relative_path);
            }
            Job::Trash { entries } => self.put_trash(entries, &mut run)?,
            Job::ListTrash { roots } => {
                self.require_trash()?;
                return Ok(JobResult::Trash(
                    self.state()
                        .trash
                        .values()
                        .filter(|item| covered(&item.original, &roots))
                        .map(|item| item.info.clone())
                        .collect(),
                ));
            }
            Job::RestoreFromTrash { ids, roots } => self.restore_trash(ids, &roots, &mut run)?,
        }
        Ok(JobResult::Done)
    }

    fn rename(
        &self,
        directory: EntryRef,
        items: Vec<RenameItem>,
        run: &mut Run<'_>,
    ) -> Result<RenameReport, ServiceError> {
        directory.scope.require_listable()?;
        let path = {
            let state = self.state();
            let path = state.follow(&directory, Access::Write)?;
            state.require_dir(&path)?;
            path
        };
        let mut plan = Plan::new(items)?;
        if let Err((i, error)) = plan.prepare(&directory.relative_path, run, |name| {
            Ok(self
                .state()
                .nodes
                .get(&path.join(name))
                .map(|node| Snapshot {
                    actual_name: name.to_owned(),
                    token: node.clone(),
                }))
        }) {
            plan.fail(i, error);
            return Ok(plan.report);
        }
        {
            let mut state = self.state();
            if state.follow(&directory, Access::Write)? != path {
                return Err(invalid());
            }
            state.require_dir(&path)?;
            let sources: BTreeSet<_> = plan
                .entries
                .iter()
                .filter(|e| e.active)
                .map(|e| e.source.as_os_str())
                .collect();
            let validation = plan
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.active)
                .find_map(|(i, entry)| {
                    let error =
                        || ServiceError::new("Io", "fixture rename entry changed before commit");
                    if let Err(error) = run.check() {
                        return Some((i, error));
                    }
                    if state.nodes.get(&path.join(&entry.source))
                        != entry.original.as_ref().map(|old| &old.token)
                    {
                        return Some((i, error()));
                    }
                    if !sources.contains(entry.destination.as_os_str())
                        && state.nodes.get(&path.join(&entry.destination))
                            != entry.displaced.as_ref().map(|old| &old.token)
                    {
                        return Some((i, error()));
                    }
                    None
                });
            if let Some((i, error)) = validation {
                plan.fail(i, error);
                return Ok(plan.report);
            }
            let mut staged = Vec::with_capacity(sources.len());
            for (i, entry) in plan
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.active)
            {
                staged.push((i, state.take_tree(&path.join(&entry.source))));
            }
            for (i, tree) in staged {
                let entry = &plan.entries[i];
                let destination = path.join(&entry.destination);
                if entry.displaced.is_some() {
                    state.take_tree(&destination);
                }
                state.place_tree(&destination, tree);
                plan.report.items[i].outcome = RenameOutcome::Completed;
            }
        }
        run.state.items_total = plan.entries.len();
        for entry in plan.entries {
            run.item_done(append_name(&directory.relative_path, &entry.destination));
        }
        Ok(plan.report)
    }

    fn target(
        &self,
        source: &str,
        target: &Path,
        dest: &str,
        run: &mut Run<'_>,
    ) -> Result<Option<(PathBuf, bool)>, ServiceError> {
        if !self.state().nodes.contains_key(target) {
            return Ok(Some((target.to_owned(), false)));
        }
        match run.decide(source, dest)? {
            ConflictAction::Skip => Ok(None),
            ConflictAction::Overwrite => Ok(Some((target.to_owned(), true))),
            ConflictAction::AutoRename => {
                let state = self.state();
                for index in 1.. {
                    run.check()?;
                    let name =
                        alternate_name(target.file_name().expect("target has a name"), index);
                    let path = target.with_file_name(name);
                    if !state.nodes.contains_key(&path) {
                        return Ok(Some((path, false)));
                    }
                }
                unreachable!()
            }
            ConflictAction::Cancel => unreachable!("cancel is an error"),
        }
    }

    fn transfer(
        &self,
        sources: Vec<EntryRef>,
        dest: &EntryRef,
        mode: FileMode,
        run: &mut Run<'_>,
    ) -> Result<(), ServiceError> {
        let mut entries = Vec::with_capacity(sources.len());
        run.state.items_total = sources.len();
        let dest_dir = {
            let state = self.state();
            let dest = state.follow(dest, Access::Write)?;
            state.require_dir(&dest)?;
            for entry in sources {
                run.check()?;
                let from = if mode.can_write() {
                    state.named(&entry)?
                } else {
                    state.leaf(&entry, Access::Read)?
                };
                entry
                    .scope
                    .check_leaf_kind(state.node(&from)?.body.kind())?;
                if dest.starts_with(&from) {
                    return Err(ServiceError::new(
                        "InvalidPath",
                        "cannot transfer a directory inside itself",
                    ));
                }
                let size = state
                    .subtree(&from)
                    .filter(|(_, node)| node.body.kind() == EntryKind::File)
                    .map(|(_, node)| node.body.size())
                    .fold(0, u64::saturating_add);
                run.state.bytes_total = run.state.bytes_total.saturating_add(size);
                entries.push((from, entry, size));
            }
            dest
        };
        for (from, entry, size) in entries {
            let relative = entry.relative_path;
            run.check()?;
            let name = from.file_name().ok_or_else(invalid)?;
            let new = dest_dir.join(name);
            let dest_rel = append_name(&dest.relative_path, name);
            if let Some((target, overwrite)) = self.target(&relative, &new, &dest_rel, run)?
                && target != from
            {
                if from.starts_with(&target) {
                    return Err(ServiceError::new(
                        "InvalidPath",
                        "cannot replace a source ancestor",
                    ));
                }
                run.check()?;
                let mut state = self.state();
                entry
                    .scope
                    .check_leaf_kind(state.node(&from)?.body.kind())?;
                state.require_dir(&dest_dir)?;
                state.prepare_destination(&target, overwrite)?;
                let tree = if mode.can_write() {
                    state.take_tree(&from)
                } else {
                    state.clone_tree(&from)
                };
                state.place_tree(&target, tree);
            }
            run.state.bytes_completed = run.state.bytes_completed.saturating_add(size);
            run.item_done(relative);
        }
        Ok(())
    }

    fn create(&self, entry: EntryRef, node: Node, run: &mut Run<'_>) -> Result<(), ServiceError> {
        {
            let mut state = self.state();
            let path = state.named(&entry)?;
            state.prepare_destination(&path, false)?;
            state.nodes.insert(path, node);
        }
        run.single_done(entry.relative_path);
        Ok(())
    }

    fn require_trash(&self) -> Result<(), ServiceError> {
        if self.trash_unavailable {
            Err(unavailable("fixture Trash is unavailable"))
        } else {
            Ok(())
        }
    }

    fn put_trash(&self, entries: Vec<EntryRef>, run: &mut Run<'_>) -> Result<(), ServiceError> {
        self.require_trash()?;
        run.state.items_total = entries.len();
        for entry in entries {
            run.check()?;
            {
                let mut state = self.state();
                let original = state.named(&entry)?;
                state.node(&original)?;
                let tree = state.take_tree(&original);
                state.next_trash += 1;
                let id = format!("fixture-trash-{:016x}", state.next_trash);
                let name = original
                    .file_name()
                    .expect("named entry")
                    .to_string_lossy()
                    .into_owned();
                let info = TrashEntry {
                    id: id.clone(),
                    name,
                    original_path: original.to_string_lossy().into_owned(),
                    deletion_date: "1970-01-01T00:00:00".into(),
                };
                state.trash.insert(
                    id,
                    Archived {
                        info,
                        original,
                        tree,
                    },
                );
            }
            run.item_done(entry.relative_path);
        }
        Ok(())
    }

    fn restore_trash(
        &self,
        ids: Vec<String>,
        roots: &[Root],
        run: &mut Run<'_>,
    ) -> Result<(), ServiceError> {
        self.require_trash()?;
        let active = Arc::new(roots.to_vec());
        run.state.items_total = ids.len();
        for id in ids {
            run.check()?;
            let (target, info) = {
                let state = self.state();
                let archive = state
                    .trash
                    .get(&id)
                    .filter(|item| covered(&item.original, roots))
                    .ok_or_else(not_found)?;
                let root = roots
                    .iter()
                    .find(|root| {
                        root.mode().can_write() && archive.original.starts_with(root.path())
                    })
                    .ok_or_else(denied)?;
                let scope = Scope::with_roots(root.clone(), active.clone());
                let parent = scope.resolve_with(
                    archive.original.parent().expect("named entry"),
                    Access::Write,
                    |path| state.resolve(path),
                )?;
                (
                    parent.join(archive.original.file_name().expect("named entry")),
                    archive.info.clone(),
                )
            };
            if let Some((target, overwrite)) =
                self.target(&info.name, &target, &info.original_path, run)?
            {
                run.check()?;
                let mut state = self.state();
                if !state.trash.contains_key(&id) {
                    return Err(not_found());
                }
                state.require_dir(target.parent().expect("named target"))?;
                state.prepare_destination(&target, overwrite)?;
                let item = state
                    .trash
                    .remove(&id)
                    .expect("checked record under the same lock");
                state.place_tree(&target, item.tree);
            }
            run.item_done(info.original_path);
        }
        Ok(())
    }
}

impl VirtualState {
    fn open_system(&self, path: &Path, mode: FileMode) -> Result<Root, ServiceError> {
        let path = if path == Path::new("/") {
            path.to_owned()
        } else {
            self.resolve(path)?
        };
        self.require_dir(&path)?;
        Ok(Root::virtual_root(path, mode))
    }

    fn reopen_system(&self, path: &Path, mode: FileMode) -> Result<Root, ServiceError> {
        let root = self.open_system(path, mode)?;
        if root.path() != path {
            return Err(ServiceError::new(
                "E_PATH_ESCAPE",
                "fixture system grant root changed",
            ));
        }
        Ok(root)
    }

    fn resolve_workspace_scoped(
        &self,
        root: &Path,
        rel_path: &str,
        allow_missing_leaf: bool,
    ) -> Result<PathBuf, ServiceError> {
        let segments = parse_relative_segments(rel_path)?;
        if segments.is_empty() {
            return Ok(root.to_path_buf());
        }
        let mut current = root.to_path_buf();
        for (idx, seg) in segments.iter().enumerate() {
            let is_last = idx + 1 == segments.len();
            let candidate = current.join(seg);
            match self.nodes.get(&candidate) {
                Some(Node {
                    body: Body::Symlink(target),
                    ..
                }) => {
                    let resolved = resolve_link_target(&current, target);
                    if !is_within_root(&resolved, root) || !self.nodes.contains_key(&resolved) {
                        return Err(ServiceError::new(
                            "E_PATH_ESCAPE",
                            format!("symlink escapes authorized directory root: {rel_path:?}"),
                        ));
                    }
                    current = resolved;
                }
                Some(_) => {
                    current = candidate;
                }
                None if is_last && allow_missing_leaf => {
                    if !is_within_root(&current, root) {
                        return Err(ServiceError::new(
                            "E_PATH_ESCAPE",
                            format!("parent escapes root: {rel_path:?}"),
                        ));
                    }
                    return Ok(candidate);
                }
                None => {
                    return Err(ServiceError::new(
                        "NotFound",
                        format!("virtual path not found: {rel_path:?}"),
                    ));
                }
            }
        }
        if !is_within_root(&current, root) {
            return Err(ServiceError::new(
                "E_PATH_ESCAPE",
                format!("resolved path escapes root: {rel_path:?}"),
            ));
        }
        Ok(current)
    }

    fn notify_workspace_watchers(&mut self, abs_path: &Path, kind: WatchEventKind) -> Vec<Wake> {
        let mut wakes = Vec::new();
        for watcher in self.workspace_watchers.values_mut() {
            let Ok(rel) = abs_path.strip_prefix(&watcher.root) else {
                continue;
            };
            let Some(rel_str) = rel.to_str() else {
                continue;
            };
            if rel_str.is_empty() || (!watcher.recursive && rel_str.contains('/')) {
                continue;
            }
            let event = WatchEvent {
                path: rel_str.to_owned(),
                kind,
            };
            if let Some(last_batch) = watcher.pending.back_mut() {
                let mut set: BTreeSet<WatchEvent> = last_batch.drain(..).collect();
                set.insert(event);
                *last_batch = set.into_iter().collect();
            } else {
                watcher.pending.push_back(vec![event]);
            }
            wakes.push(Arc::clone(&watcher.wake));
        }
        wakes
    }

    fn node(&self, path: &Path) -> Result<&Node, ServiceError> {
        self.nodes.get(path).ok_or_else(not_found)
    }

    fn require_dir(&self, path: &Path) -> Result<(), ServiceError> {
        if path == Path::new("/") || matches!(self.node(path)?.body, Body::Dir) {
            Ok(())
        } else {
            Err(ServiceError::new("InvalidPath", "entry is not a directory"))
        }
    }

    fn resolve(&self, path: &Path) -> Result<PathBuf, ServiceError> {
        fn parts(path: &Path) -> impl Iterator<Item = OsString> {
            path.components().map(|part| part.as_os_str().to_owned())
        }
        let mut pending: VecDeque<_> = parts(path).collect();
        let mut resolved = PathBuf::from("/");
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            match part.to_str() {
                Some("/") => resolved = PathBuf::from("/"),
                Some(".") => {}
                Some("..") => {
                    self.require_dir(&resolved)?;
                    resolved.pop();
                }
                _ => {
                    self.require_dir(&resolved)?;
                    resolved.push(part);
                    if let Body::Symlink(target) = &self.node(&resolved)?.body {
                        links += 1;
                        if links > 40 {
                            return Err(ServiceError::new("NotFound", "symlink cycle"));
                        }
                        resolved.pop();
                        for part in parts(target).collect::<Vec<_>>().into_iter().rev() {
                            pending.push_front(part);
                        }
                    }
                }
            }
        }
        Ok(resolved)
    }

    fn follow(&self, entry: &EntryRef, access: Access) -> Result<PathBuf, ServiceError> {
        let path = entry.scope.lexical(&entry.relative_path, access)?;
        if entry.scope.root().is_entry_only() {
            let parent = path.parent().ok_or_else(invalid)?;
            entry
                .scope
                .resolve_with(parent, access, |parent| self.resolve(parent))?;
            if self.node(&path)?.body.kind() != EntryKind::File {
                return Err(entry_only_denied());
            }
            return Ok(path);
        }
        entry
            .scope
            .resolve_with(&path, access, |path| self.resolve(path))
    }

    fn readable_file(&self, entry: &EntryRef) -> Result<(PathBuf, &Node), ServiceError> {
        let path = self.follow(entry, Access::Read)?;
        let node = self.node(&path)?;
        if node.body.kind() != EntryKind::File {
            return Err(not_regular());
        }
        node.require_readable()?;
        Ok((path, node))
    }

    fn leaf(&self, entry: &EntryRef, access: Access) -> Result<PathBuf, ServiceError> {
        let path = entry.scope.lexical(&entry.relative_path, access)?;
        if entry.relative_path.is_empty() {
            return Ok(path);
        }
        let parent =
            entry
                .scope
                .resolve_with(path.parent().ok_or_else(invalid)?, access, |path| {
                    self.resolve(path)
                })?;
        self.require_dir(&parent)?;
        let path = parent.join(path.file_name().ok_or_else(invalid)?);
        if entry.scope.root().is_entry_only() {
            entry.scope.check_leaf_kind(self.node(&path)?.body.kind())?;
        }
        Ok(path)
    }

    fn named(&self, entry: &EntryRef) -> Result<PathBuf, ServiceError> {
        if entry.relative_path.is_empty() {
            return Err(invalid());
        }
        self.leaf(entry, Access::Write)
    }

    fn info(&self, path: &Path, relative_path: String) -> Result<EntryInfo, ServiceError> {
        let fallback;
        let node = if path == Path::new("/") && !self.nodes.contains_key(path) {
            fallback = Node::directory();
            &fallback
        } else {
            self.node(path)?
        };
        let name = path
            .file_name()
            .unwrap_or(OsStr::new("/"))
            .to_string_lossy()
            .into_owned();
        let kind = node.body.kind();
        let (symlink_target, symlink_broken, symlink_target_kind) =
            if let Body::Symlink(target) = &node.body {
                let status = self.resolve(path).ok().and_then(|path| {
                    if path == Path::new("/") {
                        Some(EntryKind::Dir)
                    } else {
                        self.nodes.get(&path).map(|node| node.body.kind())
                    }
                });
                (
                    Some(target.to_string_lossy().into_owned()),
                    status.is_none(),
                    status,
                )
            } else {
                (None, false, None)
            };
        Ok(EntryInfo {
            is_hidden: name.starts_with('.'),
            mime_type: mime(&name, kind),
            name,
            relative_path,
            kind,
            size: node.body.size(),
            modified_ms: Some(node.mtime),
            mode: node.mode,
            symlink_target,
            symlink_broken,
            symlink_target_kind,
        })
    }

    fn subtree<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Node)> {
        self.nodes
            .range(path.to_owned()..)
            .take_while(move |(candidate, _)| candidate.starts_with(path))
    }

    fn clone_tree(&self, path: &Path) -> Vec<(PathBuf, Node)> {
        self.subtree(path)
            .map(|(key, node)| (suffix(key, path), node.clone()))
            .collect()
    }

    fn take_tree(&mut self, path: &Path) -> Vec<(PathBuf, Node)> {
        let keys: Vec<_> = self.subtree(path).map(|(key, _)| key.clone()).collect();
        keys.into_iter()
            .filter_map(|key| {
                self.nodes
                    .remove(&key)
                    .map(|node| (suffix(&key, path), node))
            })
            .collect()
    }

    fn place_tree(&mut self, root: &Path, tree: Vec<(PathBuf, Node)>) {
        self.nodes
            .extend(tree.into_iter().map(|(path, node)| (root.join(path), node)));
    }

    fn prepare_destination(&mut self, path: &Path, overwrite: bool) -> Result<(), ServiceError> {
        if self.nodes.contains_key(path) {
            if !overwrite {
                return Err(ServiceError::new(
                    "AlreadyExists",
                    "destination already exists",
                ));
            }
            self.take_tree(path);
        }
        Ok(())
    }
}

fn normalize_abs_str(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        format!("/{trimmed}")
    }
}

fn normalize_abs_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => {}
        }
    }
    out
}

fn resolve_link_target(base_dir: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        normalize_abs_path(target)
    } else {
        normalize_abs_path(&base_dir.join(target))
    }
}

fn is_within_root(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn suffix(path: &Path, root: &Path) -> PathBuf {
    path.strip_prefix(root)
        .expect("subtree path lies beneath root")
        .to_owned()
}

fn covered(path: &Path, roots: &[Root]) -> bool {
    roots
        .iter()
        .any(|root| path.starts_with(root.path()) && path != root.path())
}

fn not_found() -> ServiceError {
    ServiceError::new("NotFound", "fixture system entry not found")
}

fn invalid() -> ServiceError {
    ServiceError::new(
        "InvalidPath",
        "operation requires an entry beneath the granted root",
    )
}

/// Verify that a fixture path can be seeded without changing its stipulated meaning.
pub fn valid_preview_path(path: &str) -> bool {
    path == "/"
        || path.starts_with('/')
            && path[1..]
                .split('/')
                .all(|part| !part.is_empty() && !matches!(part, "." | "..") && !part.contains('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::HandleKind;

    #[test]
    fn builder_merges_identical_seeds_and_rejects_conflicts() {
        let mut ok = FixtureFs::builder();
        ok.seed_dir(Path::new("/work")).unwrap();
        ok.seed_file_bytes(Path::new("/work/note.md"), Arc::from(b"same".as_slice()))
            .unwrap();
        ok.seed_file_bytes(Path::new("/work/note.md"), Arc::from(b"same".as_slice()))
            .unwrap();
        ok.seed_symlink(Path::new("/work/link"), PathBuf::from("/work/note.md"))
            .unwrap();
        ok.seed_symlink(Path::new("/work/link"), PathBuf::from("/work/note.md"))
            .unwrap();
        let fs = ok.build();
        assert!(fs.is_dir_no_follow(Path::new("/work")));
        assert_eq!(
            fs.read_workspace_text("/work/note.md", 1024).unwrap(),
            "same"
        );

        let mut conflict_bytes = FixtureFs::builder();
        conflict_bytes
            .seed_file_bytes(Path::new("/work/note.md"), Arc::from(b"one".as_slice()))
            .unwrap();
        assert!(
            conflict_bytes
                .seed_file_bytes(Path::new("/work/note.md"), Arc::from(b"two".as_slice()))
                .is_err()
        );

        let mut conflict_kind = FixtureFs::builder();
        conflict_kind
            .seed_file_bytes(Path::new("/work"), Arc::from(b"file".as_slice()))
            .unwrap();
        assert!(conflict_kind.seed_dir(Path::new("/work")).is_err());
        assert!(
            conflict_kind
                .seed_file_bytes(Path::new("/work/child"), Arc::from(b"x".as_slice()))
                .is_err()
        );
    }

    #[test]
    fn workspace_grant_restore_verifies_existence_and_shares_ledger_with_system_grants() {
        let mut builder = FixtureFs::builder();
        builder
            .seed_file_bytes(Path::new("/work/doc.md"), Arc::from(b"hello".as_slice()))
            .unwrap();
        let fs = builder.build();

        let ws_grant = WorkspaceGrantCeiling::ReadWrite
            .authorize_persist(HandleKind::File, Path::new("/work/doc.md"), FileMode::ReadWrite)
            .unwrap();
        let ws_token = fs.persist_grant(ws_grant, 1_234).unwrap();

        let root = fs
            .open_system(Path::new("/work"), FileMode::Read)
            .unwrap()
            .with_user_authorization();
        let sys_token = fs
            .persist_grant(root.as_persistable(false).unwrap(), 5_678)
            .unwrap();

        let list = fs.list_grants();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].created_ms, 1_234);
        assert_eq!(list[1].created_ms, 5_678);

        assert!(
            fs.restore_workspace_grant(&ws_token, WorkspaceGrantCeiling::ReadWrite)
                .is_ok()
        );
        assert!(fs.restore_system_grant(&sys_token, false).is_ok());

        // Removing the virtual file causes restore_workspace_grant to fail NotFound.
        fs.remove_workspace("/work", "doc.md", false).unwrap();
        assert_eq!(
            fs.restore_workspace_grant(&ws_token, WorkspaceGrantCeiling::ReadWrite)
                .unwrap_err()
                .code,
            "NotFound"
        );
    }
}
