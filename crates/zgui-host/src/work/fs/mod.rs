//! Unified session-owned filesystem coordinator (`FsCoordinator`) bridging both confined
//! workspace handles and desktop `systemFiles` roots across a closed `Live` / `Fixture` seam.

mod system;
mod worker;
mod workspace;

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Bound::{Excluded, Included, Unbounded},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use host_services::{
    ServiceError,
    fs::{
        DirEntry, DirectoryWatcher, EntryKind, FileMode, FileStat, FixtureFs, HandleKind, Root,
        Scope, SystemDirectoryWatcher, WorkspaceGrantCeiling,
    },
    unix_socket::HandoffDescriptorRole,
};
use js_runtime::{JsResult, v8, v8_helpers::throw_range_error};

use super::{
    Mode, Work,
    coordinator::{PromiseSlot, PromiseSlots},
};
use crate::{
    assets::{
        AssetSource,
        fixture::{FixtureRuntime, LogicalDescriptor},
    },
    package::{Package, SystemFilesCapabilities},
};

pub(super) use worker::FsEvent;
use worker::{Control, FsIoPool, PreviewWorker};
pub(super) use workspace::{parse_array, throw_file_error};

const MAX_WORKSPACE_HANDLES: usize = 256;
const MAX_WORKSPACE_WATCHERS: usize = 32;
const MAX_PENDING_WORKSPACE_OPS: usize = 256;

const MAX_SYSTEM_OPERATIONS: usize = 128;
const MAX_SYSTEM_HANDLES: usize = 256;
const MAX_SYSTEM_JOBS: usize = 8;
const MAX_SYSTEM_WATCHERS: usize = 16;

/// Branded session-local workspace handle identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct WorkspaceHandleId(u64);

/// Branded session-local system directory handle identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct SystemDirId(u64);

/// Typed descriptor handoff batch for Unix sockets, eliminating live/fixture `unreachable!` matches.
pub(super) enum HandoffBatch {
    Live(Vec<(OwnedFd, HandoffDescriptorRole)>),
    Fixture(Vec<LogicalDescriptor>),
}

/// Typed input-descriptor batch for allowlisted commands, eliminating live/fixture `unreachable!` matches.
pub(super) enum CommandFdBatch {
    Live(Vec<OwnedFd>),
    Fixture(Vec<PathBuf>),
}

/// Validated descriptor source parsed from JS before opening fds or fixture paths.
pub(super) enum DescriptorSource {
    Workspace(WorkspaceHandleId),
    System { dir: SystemDirId, path: String },
}

/// Minted handles and system entries returned for an accepted external drag-and-drop.
pub(crate) struct DroppedEntries<'s> {
    pub(crate) files: v8::Local<'s, v8::Array>,
    pub(crate) directories: v8::Local<'s, v8::Array>,
    pub(crate) system_entries: v8::Local<'s, v8::Array>,
}

#[derive(Clone, Debug)]
pub(super) struct OpenHandle {
    kind: HandleKind,
    path: String,
    mode: FileMode,
    dropped: bool,
}

enum WorkspaceWatcher {
    Live(DirectoryWatcher),
    Fixture(u64),
}

struct WorkspaceWatcherEntry {
    watcher: WorkspaceWatcher,
    callback: Option<v8::Global<v8::Function>>,
}

pub(super) struct GrantInfo {
    token: String,
    kind: &'static str,
    label: String,
    mode: FileMode,
    created_ms: u64,
}

pub(super) enum WorkspaceValue {
    Void,
    Bool(bool),
    Text(String),
    Count(usize),
    Bytes(Vec<u8>),
    Stat(FileStat),
    DirEntries(Vec<DirEntry>),
    Handle(Option<OpenHandle>),
    BookmarkToken(String),
    Grants(Vec<GrantInfo>),
}

pub(super) enum SystemCompleted {
    Void,
    Json(Vec<u8>),
    Text(String),
    Bytes(Vec<u8>),
    Directory(Option<Root>),
    Image(Option<Arc<[u8]>>),
    External {
        uri: Result<String, ServiceError>,
        token_present: bool,
    },
    SystemGrantPersist(Result<String, ServiceError>),
    SystemGrantRestore(Result<Root, ServiceError>),
}

pub(super) type SystemOutcome = Result<SystemCompleted, ServiceError>;

struct PendingSystem {
    slot: PromiseSlot,
    on_progress: Option<v8::Global<v8::Function>>,
    on_conflict: Option<v8::Global<v8::Function>>,
    control: Arc<Control>,
    job: bool,
}

struct SystemDirectoryWatch {
    directory: SystemDirId,
    callback: Option<v8::Global<v8::Function>>,
    watcher: SystemDirectoryWatcher,
}

struct VolumeWatch {
    callback: Option<v8::Global<v8::Function>>,
    control: Arc<Control>,
}

struct BackgroundWorker {
    worker: JoinHandle<()>,
    job: bool,
}

/// Closed two-adapter backend seam: live OS/portal vs run-wide `FixtureFs`.
enum FsBackend {
    Live {
        app_id: String,
        pool: OnceCell<FsIoPool>,
    },
    Fixture {
        fixture: Rc<FixtureRuntime>,
        fs: Arc<FixtureFs>,
        preview_worker: OnceCell<PreviewWorker>,
    },
}

/// Resource counts reported to `Session` teardown diagnostics.
#[derive(Clone, Copy, Default)]
pub(super) struct FsCounts {
    pub workspace_handles: usize,
    pub workspace_watchers: usize,
    pub system_handles: usize,
    pub file_jobs: usize,
    pub file_conflicts: usize,
    pub volume_watchers: usize,
}

/// Unified session coordinator owning both confined workspace handles and desktop `systemFiles` roots.
pub(super) struct FsCoordinator {
    backend: FsBackend,
    grant_ceiling: WorkspaceGrantCeiling,
    system_caps: SystemFilesCapabilities,

    // Workspace track
    workspace_handles: RefCell<BTreeMap<WorkspaceHandleId, OpenHandle>>,
    workspace_watchers: RefCell<BTreeMap<u64, WorkspaceWatcherEntry>>,
    workspace_pending: RefCell<HashMap<u64, PromiseSlot>>,
    workspace_watch_cursor: Cell<u64>,

    // System-files track
    system_roots: RefCell<BTreeMap<SystemDirId, Root>>,
    system_pending: RefCell<BTreeMap<u64, PendingSystem>>,
    external_tokens: RefCell<VecDeque<String>>,
    volume_watches: RefCell<BTreeMap<u64, VolumeWatch>>,
    system_dir_watches: RefCell<BTreeMap<u64, SystemDirectoryWatch>>,
    background_workers: RefCell<Vec<BackgroundWorker>>,
    system_watch_cursor: Cell<u64>,

    // Shared mailbox and fair event polling
    tx: SyncSender<FsEvent>,
    rx: Receiver<FsEvent>,
    ready: RefCell<VecDeque<FsEvent>>,
    poll_turn: Cell<bool>,
    next_id: Cell<u64>,
}

impl FsCoordinator {
    pub(super) fn new(
        package: Option<&Package>,
        grant_ceiling: WorkspaceGrantCeiling,
        system_caps: SystemFilesCapabilities,
        source: &AssetSource,
    ) -> Self {
        let (tx, rx) = worker::mailbox();
        let backend = match source {
            AssetSource::Fixture(fixture) => FsBackend::Fixture {
                fixture: Rc::clone(fixture),
                fs: Arc::clone(fixture.fs()),
                preview_worker: OnceCell::new(),
            },
            AssetSource::Live(_) => FsBackend::Live {
                app_id: package.map_or_else(|| "zgui-app".to_owned(), |p| p.manifest.id.clone()),
                pool: OnceCell::new(),
            },
        };
        Self {
            backend,
            grant_ceiling,
            system_caps,
            workspace_handles: RefCell::new(BTreeMap::new()),
            workspace_watchers: RefCell::new(BTreeMap::new()),
            workspace_pending: RefCell::new(HashMap::new()),
            workspace_watch_cursor: Cell::new(0),
            system_roots: RefCell::new(BTreeMap::new()),
            system_pending: RefCell::new(BTreeMap::new()),
            external_tokens: RefCell::new(VecDeque::new()),
            volume_watches: RefCell::new(BTreeMap::new()),
            system_dir_watches: RefCell::new(BTreeMap::new()),
            background_workers: RefCell::new(Vec::new()),
            system_watch_cursor: Cell::new(0),
            tx,
            rx,
            ready: RefCell::new(VecDeque::new()),
            poll_turn: Cell::new(false),
            next_id: Cell::new(1),
        }
    }

    fn alloc_id(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<u64> {
        let id = self.next_id.get();
        let next = id
            .checked_add(1)
            .ok_or_else(|| throw_range_error(s, "filesystem service identifiers exhausted"))?;
        self.next_id.set(next);
        Ok(id)
    }

    fn next_internal_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(
            id.checked_add(1)
                .expect("filesystem identifier space exhausted"),
        );
        id
    }

    fn fixture_runtime(&self) -> Option<&Rc<FixtureRuntime>> {
        match &self.backend {
            FsBackend::Fixture { fixture, .. } => Some(fixture),
            FsBackend::Live { .. } => None,
        }
    }

    fn fixture_fs(&self) -> Option<&Arc<FixtureFs>> {
        match &self.backend {
            FsBackend::Fixture { fs, .. } => Some(fs),
            FsBackend::Live { .. } => None,
        }
    }

    fn live_app_id(&self) -> Option<&str> {
        match &self.backend {
            FsBackend::Live { app_id, .. } => Some(app_id),
            FsBackend::Fixture { .. } => None,
        }
    }

    pub(super) fn allows_system_read(&self) -> bool {
        self.system_caps.read
    }

    pub(super) fn has_preview_worker(&self) -> bool {
        matches!(
            &self.backend,
            FsBackend::Fixture { preview_worker, .. } if preview_worker.get().is_some()
        )
    }

    fn preview_worker(&self) -> std::io::Result<&PreviewWorker> {
        let FsBackend::Fixture { preview_worker, .. } = &self.backend else {
            return Err(std::io::Error::other(
                "preview worker unavailable in live mode",
            ));
        };
        if preview_worker.get().is_none() {
            preview_worker
                .set(PreviewWorker::new()?)
                .unwrap_or_else(|_| unreachable!("owner-thread fixture worker admission"));
        }
        Ok(preview_worker.get().expect("fixture worker initialized"))
    }

    /// Submit a non-blocking live I/O task onto the shared bounded `FsIoPool`.
    fn submit_live_io(&self, task: worker::Task) -> std::io::Result<()> {
        let FsBackend::Live { pool, .. } = &self.backend else {
            return Err(std::io::Error::other(
                "live I/O pool unavailable in fixture mode",
            ));
        };
        if pool.get().is_none() {
            pool.set(FsIoPool::new()?)
                .unwrap_or_else(|_| unreachable!("owner-thread I/O pool admission"));
        }
        pool.get().expect("fs I/O pool initialized").submit(task)
    }

    /// Spawn a dedicated off-pool thread for a blocking XDG Portal dialog.
    fn spawn_live_dialog(&self, task: worker::Task) -> std::io::Result<()> {
        worker::spawn_dialog(task)
    }

    /// Spawn a tracked long-running worker (file job or volume watcher) in live mode.
    fn spawn_background(&self, task: worker::Task, job: bool) -> std::io::Result<()> {
        let kind = if job { "job" } else { "volumes" };
        let worker = thread::Builder::new()
            .name(format!("zgui-fs-{kind}"))
            .spawn(task)?;
        self.background_workers
            .borrow_mut()
            .push(BackgroundWorker { worker, job });
        Ok(())
    }

    /// Submit a workspace live I/O task on the shared `FsIoPool` while honoring cancellation.
    fn dispatch_live_workspace_op(
        &self,
        op_id: u64,
        cancelled: Arc<AtomicBool>,
        wake: worker::Wake,
        run: impl FnOnce() -> Result<WorkspaceValue, ServiceError> + Send + 'static,
    ) {
        let tx = self.tx.clone();
        let wake_worker = Arc::clone(&wake);
        let task = Box::new(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = run();
            if !cancelled.load(Ordering::Acquire)
                && tx.send(FsEvent::WorkspaceDone { op_id, result }).is_ok()
            {
                wake_worker();
            }
        });
        if let Err(err) = self.submit_live_io(task) {
            self.push_ready(
                FsEvent::WorkspaceDone {
                    op_id,
                    result: Err(ServiceError {
                        code: "Io",
                        message: err.to_string(),
                    }),
                },
                &wake,
            );
        }
    }

    /// Spawn a live workspace XDG Portal dialog off-pool so modal pickers never starve `FsIoPool`.
    fn dispatch_live_workspace_dialog(
        &self,
        op_id: u64,
        cancelled: Arc<AtomicBool>,
        wake: worker::Wake,
        run: impl FnOnce() -> Result<WorkspaceValue, ServiceError> + Send + 'static,
    ) {
        let tx = self.tx.clone();
        let wake_worker = Arc::clone(&wake);
        let task = Box::new(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = run();
            if !cancelled.load(Ordering::Acquire)
                && tx.send(FsEvent::WorkspaceDone { op_id, result }).is_ok()
            {
                wake_worker();
            }
        });
        if let Err(err) = self.spawn_live_dialog(task) {
            self.push_ready(
                FsEvent::WorkspaceDone {
                    op_id,
                    result: Err(ServiceError {
                        code: "Io",
                        message: err.to_string(),
                    }),
                },
                &wake,
            );
        }
    }

    fn push_ready(&self, event: FsEvent, wake: &worker::Wake) {
        self.ready.borrow_mut().push_back(event);
        wake();
    }

    fn reap(&self) {
        self.background_workers
            .borrow_mut()
            .retain(|worker| !worker.worker.is_finished());
    }

    fn system_watch_count(&self) -> usize {
        self.system_dir_watches.borrow().len()
            + self.volume_watches.borrow().len().max(
                self.background_workers
                    .borrow()
                    .iter()
                    .filter(|worker| !worker.job)
                    .count(),
            )
    }

    fn system_job_count(&self) -> usize {
        let preview_jobs = match &self.backend {
            FsBackend::Fixture { preview_worker, .. } => {
                preview_worker.get().map_or(0, PreviewWorker::jobs)
            }
            FsBackend::Live { .. } => 0,
        };
        self.background_workers
            .borrow()
            .iter()
            .filter(|worker| worker.job)
            .count()
            + preview_jobs
    }

    pub(super) fn counts(&self, slots: &PromiseSlots) -> FsCounts {
        self.reap();
        FsCounts {
            workspace_handles: self.workspace_handles.borrow().len(),
            workspace_watchers: self.workspace_watchers.borrow().len(),
            system_handles: self.system_roots.borrow().len(),
            file_jobs: self.system_job_count(),
            file_conflicts: slots.paused_count(),
            volume_watchers: self.system_watch_count(),
        }
    }

    pub(super) fn has_events(&self) -> bool {
        self.reap();
        if !self.ready.borrow().is_empty() {
            return true;
        }
        if let Some(event) = self.poll_event() {
            self.ready.borrow_mut().push_back(event);
            return true;
        }
        false
    }

    fn next_event(&self) -> Option<FsEvent> {
        self.ready
            .borrow_mut()
            .pop_front()
            .or_else(|| self.poll_event())
    }

    fn poll_event(&self) -> Option<FsEvent> {
        if let Ok(event) = self.rx.try_recv() {
            return Some(event);
        }
        // Alternate fairly between workspace watchers and system directory watchers.
        let workspace_first = self.poll_turn.get();
        self.poll_turn.set(!workspace_first);
        if workspace_first {
            self.poll_workspace_watcher()
                .or_else(|| self.poll_system_watcher())
        } else {
            self.poll_system_watcher()
                .or_else(|| self.poll_workspace_watcher())
        }
    }

    fn poll_workspace_watcher(&self) -> Option<FsEvent> {
        let cursor = self.workspace_watch_cursor.get();
        let watcher_ids: Vec<u64> = {
            let watchers = self.workspace_watchers.borrow();
            watchers
                .range((Excluded(cursor), Unbounded))
                .chain(watchers.range((Unbounded, Included(cursor))))
                .map(|(&id, _)| id)
                .collect()
        };
        for watcher_id in watcher_ids {
            let events = {
                let watchers = self.workspace_watchers.borrow();
                let Some(entry) = watchers.get(&watcher_id) else {
                    continue;
                };
                match &entry.watcher {
                    WorkspaceWatcher::Live(w) => w.try_recv(),
                    WorkspaceWatcher::Fixture(preview_id) => self
                        .fixture_fs()
                        .and_then(|fs| fs.take_workspace_watcher_events(*preview_id)),
                }
            };
            if let Some(events) = events {
                self.workspace_watch_cursor.set(watcher_id);
                return Some(FsEvent::WorkspaceWatch { watcher_id, events });
            }
        }
        None
    }

    fn poll_system_watcher(&self) -> Option<FsEvent> {
        let cursor = self.system_watch_cursor.get();
        let watches = self.system_dir_watches.borrow();
        for (&id, watch) in watches
            .range((Excluded(cursor), Unbounded))
            .chain(watches.range((Unbounded, Included(cursor))))
        {
            if let Some(batch) = watch.watcher.try_recv() {
                self.system_watch_cursor.set(id);
                return Some(FsEvent::SystemDirectory(id, batch));
            }
        }
        None
    }

    fn close_system_root(&self, id: SystemDirId) {
        self.system_roots.borrow_mut().remove(&id);
        self.system_dir_watches
            .borrow_mut()
            .retain(|_, watch| watch.directory != id);
    }

    fn active_system_roots(&self) -> Vec<Root> {
        self.system_roots
            .borrow()
            .values()
            .filter(|root| !root.is_entry_only())
            .cloned()
            .collect()
    }

    fn system_scope(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        id: SystemDirId,
        mode: FileMode,
        active: Arc<Vec<Root>>,
    ) -> JsResult<Scope> {
        let roots = self.system_roots.borrow();
        let root = roots
            .get(&id)
            .ok_or_else(|| throw_file_error(s, "InvalidState", "system directory is closed"))?;
        self.require_system_mode(s, mode)?;
        if mode.can_write() && !root.mode().can_write() {
            return Err(throw_file_error(
                s,
                "E_CAPABILITY",
                "system directory grant is read-only",
            ));
        }
        Ok(Scope::with_roots(root.clone(), active))
    }

    fn require_system_mode(&self, s: &mut v8::PinScope<'_, '_>, mode: FileMode) -> JsResult<()> {
        system::require_cap(s, self.system_caps.read, "read")?;
        if mode.can_write() {
            system::require_cap(s, self.system_caps.write, "write")?;
        }
        Ok(())
    }

    fn open_system(&self, path: &Path, mode: FileMode) -> Result<Root, ServiceError> {
        match self.fixture_fs() {
            Some(fs) => fs.open_system(path, mode),
            None => Root::open(path, mode),
        }
    }

    fn reopen_system(&self, path: PathBuf, mode: FileMode) -> Result<Root, ServiceError> {
        match self.fixture_fs() {
            Some(fs) => fs.reopen_system(&path, mode),
            None => Root::reopen(path, mode),
        }
    }

    fn locate_drop(&self, path: &Path) -> Option<(PathBuf, EntryKind)> {
        match self.fixture_fs() {
            Some(fs) => fs.locate_dropped_entry(path).ok(),
            None => host_services::fs::locate_dropped_entry(path).ok(),
        }
    }

    fn dropped_system_root(&self, path: PathBuf, kind: EntryKind) -> Option<(Root, String)> {
        if !self.system_caps.read || kind == EntryKind::Other {
            return None;
        }
        if let Some(root) = self
            .system_roots
            .borrow()
            .values()
            .filter(|root| !root.is_entry_only() && path.starts_with(root.path()))
            .max_by_key(|root| (root.mode().can_write(), root.path().as_os_str().len()))
        {
            return Some((root.clone(), root.relative_path(&path)?));
        }
        if kind == EntryKind::Dir {
            let root = self
                .reopen_system(path, FileMode::Read)
                .ok()?
                .with_user_authorization();
            return Some((root, String::new()));
        }
        let parent = self
            .reopen_system(path.parent()?.to_owned(), FileMode::Read)
            .ok()?;
        let relative = parent.relative_path(&path)?;
        Some((parent.confine_to_entry(path.file_name()?), relative))
    }

    pub(super) fn stop(&self) {
        self.workspace_pending.borrow_mut().clear();
        for pending in std::mem::take(&mut *self.system_pending.borrow_mut()).into_values() {
            pending.control.cancel();
        }
        if let FsBackend::Fixture { preview_worker, .. } = &self.backend
            && let Some(worker) = preview_worker.get()
        {
            worker.stop();
        }
        for watch in self.volume_watches.borrow().values() {
            watch.control.cancel();
        }
        for watch in self.system_dir_watches.borrow().values() {
            watch.watcher.stop();
        }
        self.ready.borrow_mut().clear();
    }

    pub(super) fn wait_for_shutdown(&self) {
        // Waiting workers are explicitly woken before disposal. Bound teardown if
        // a live filesystem blocks a syscall; counts still report that worker.
        let end = Instant::now() + Duration::from_millis(75);
        loop {
            while self.rx.try_recv().is_ok() {}
            self.reap();
            let preview_done = match &self.backend {
                FsBackend::Fixture { preview_worker, .. } => {
                    preview_worker.get().is_none_or(PreviewWorker::is_finished)
                }
                FsBackend::Live { .. } => true,
            };
            if (self.background_workers.borrow().is_empty() && preview_done)
                || Instant::now() >= end
            {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Release isolate roots without touching the native registrations used by shutdown.
    pub(super) fn clear_v8_handles(&self) {
        for watch in self.workspace_watchers.borrow_mut().values_mut() {
            watch.callback.take();
        }
        for pending in self.system_pending.borrow_mut().values_mut() {
            pending.on_progress.take();
            pending.on_conflict.take();
        }
        for watch in self.system_dir_watches.borrow_mut().values_mut() {
            watch.callback.take();
        }
        for watch in self.volume_watches.borrow_mut().values_mut() {
            watch.callback.take();
        }
    }

    pub(super) fn clear(&self) {
        self.clear_v8_handles();
        let ws_watchers = std::mem::take(&mut *self.workspace_watchers.borrow_mut());
        for (_, entry) in ws_watchers {
            match entry.watcher {
                WorkspaceWatcher::Live(w) => w.stop(),
                WorkspaceWatcher::Fixture(id) => {
                    if let Some(fs) = self.fixture_fs() {
                        fs.remove_workspace_watcher(id);
                    }
                }
            }
        }
        self.workspace_handles.borrow_mut().clear();
        self.workspace_pending.borrow_mut().clear();
        self.external_tokens.borrow_mut().clear();
        self.system_roots.borrow_mut().clear();
        self.volume_watches.borrow_mut().clear();
        self.system_dir_watches.borrow_mut().clear();
        self.ready.borrow_mut().clear();
        while self.rx.try_recv().is_ok() {}
    }
}

impl Work {
    pub(super) fn install_fs<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        self.install_workspace_fs(s, services)?;
        self.install_system_fs(s, services)
    }

    pub(super) fn next_fs_event(&self) -> Option<FsEvent> {
        (self.mode.get() == Mode::Mounted)
            .then(|| self.fs.next_event())
            .flatten()
    }

    pub(super) fn settle_fs_event<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        event: FsEvent,
    ) -> JsResult<()> {
        if self.mode.get() != Mode::Mounted {
            return Ok(());
        }
        match event {
            FsEvent::WorkspaceDone { op_id, result } => {
                self.settle_workspace_done(s, op_id, result)
            }
            FsEvent::WorkspaceWatch { watcher_id, events } => {
                self.settle_workspace_watch(s, watcher_id, events)
            }
            other => self.settle_system_event(s, other),
        }
    }
}
