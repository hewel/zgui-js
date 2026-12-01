#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Condvar, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};

use super::{
    Scope,
    path::{Access, encode_name, fd_path, pin},
};
use crate::{
    ServiceError,
    fs::workspace::{
        MAX_WATCH_DEBOUNCE_MS, MIN_WATCH_DEBOUNCE_MS, WatchEvent, WatchEventKind, map_io_error,
    },
};

const MAX_NAMES: usize = 4096;

/// Changes to immediate children of one system directory. `events[].path` is an
/// encoded basename, never an absolute path or an out-of-directory rename peer.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SystemWatchBatch {
    pub events: Vec<WatchEvent>,
    /// Some events were dropped; refresh the directory listing.
    pub rescan: bool,
    /// The original watched directory was deleted, moved, or unmounted. Terminal.
    pub invalidated: bool,
}

/// An owned directory subscription. Dropping it stops the watch without joining.
#[derive(Debug)]
pub struct SystemDirectoryWatcher {
    port: Arc<WatchPort>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct WatchPort {
    state: Mutex<State>,
    signal: Condvar,
    wake: Wake,
}

impl std::fmt::Debug for WatchPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchPort").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    stopped: bool,
    terminal: bool,
    pending: Changes,
    ready: Changes,
}

#[derive(Default)]
struct Changes {
    names: BTreeMap<String, WatchEventKind>,
    rescan: bool,
    invalidated: bool,
}

impl Changes {
    fn add(&mut self, name: String, kind: WatchEventKind) {
        if self.rescan || self.invalidated {
            return;
        }
        self.names
            .entry(name)
            .and_modify(|old| {
                if !matches!(
                    (*old, kind),
                    (WatchEventKind::Create, WatchEventKind::Modify)
                ) {
                    *old = kind;
                }
            })
            .or_insert(kind);
        if self.names.len() > MAX_NAMES {
            self.rescan();
        }
    }

    fn rescan(&mut self) {
        self.names.clear();
        self.rescan = true;
    }

    fn invalidate(&mut self) {
        self.names.clear();
        self.invalidated = true;
    }

    fn merge(&mut self, incoming: Self) {
        if incoming.rescan {
            self.rescan();
        }
        if incoming.invalidated {
            self.invalidate();
        }
        for (name, kind) in incoming.names {
            self.add(name, kind);
        }
    }

    fn has_events(&self) -> bool {
        self.rescan || self.invalidated || !self.names.is_empty()
    }
}

impl SystemDirectoryWatcher {
    /// Watch a listable directory non-recursively. The watcher binds to the
    /// resolved inode, not to a path that could be substituted during setup.
    pub fn start(
        scope: &Scope,
        relative: &str,
        debounce_ms: u64,
        wake: Wake,
    ) -> Result<Self, ServiceError> {
        scope.require_listable()?;
        let (original, pin_fd) =
            scope.follow_with(relative, Access::Read, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let watched = fd_path(&pin_fd);
        let port = Arc::new(WatchPort::new(wake));
        let input = Arc::clone(&port);
        let mut watcher = RecommendedWatcher::new(
            move |event| input.accept(&watched, event),
            notify::Config::default(),
        )
        .map_err(watch_error)?;
        watcher
            .watch(&fd_path(&pin_fd), RecursiveMode::NonRecursive)
            .map_err(watch_error)?;
        // inotify now holds the watch. Drop our file reference so unlink can
        // produce DELETE_SELF immediately, and detect a move during setup.
        use std::os::unix::fs::MetadataExt;
        let pinned = pin_fd.metadata().map_err(map_io_error)?;
        if !pin(&original, libc::O_PATH | libc::O_DIRECTORY)
            .and_then(|fd| fd.metadata())
            .is_ok_and(|current| pinned.dev() == current.dev() && pinned.ino() == current.ino())
        {
            port.state
                .lock()
                .expect("watch state poisoned")
                .pending
                .invalidate();
        }
        drop(pin_fd);
        let debounce =
            Duration::from_millis(debounce_ms.clamp(MIN_WATCH_DEBOUNCE_MS, MAX_WATCH_DEBOUNCE_MS));
        let worker = Arc::clone(&port);
        thread::Builder::new()
            .name("zgui-system-watch".into())
            .spawn(move || {
                worker.run(debounce);
                drop(watcher);
            })
            .map_err(map_io_error)?;
        Ok(Self { port })
    }

    /// Poll the next coalesced batch without waiting.
    pub fn try_recv(&self) -> Option<SystemWatchBatch> {
        let mut state = self.port.state.lock().expect("watch state poisoned");
        if !state.ready.has_events() {
            return None;
        }
        let ready = std::mem::take(&mut state.ready);
        drop(state);
        Some(SystemWatchBatch {
            events: ready
                .names
                .into_iter()
                .map(|(path, kind)| WatchEvent { path, kind })
                .collect(),
            rescan: ready.rescan,
            invalidated: ready.invalidated,
        })
    }

    /// Stop watching and discard undelivered changes.
    pub fn stop(&self) {
        {
            let mut state = self.port.state.lock().expect("watch state poisoned");
            *state = State {
                stopped: true,
                ..State::default()
            };
        }
        self.port.signal.notify_one();
    }

    pub(crate) fn preview(wake: Wake) -> (Self, Weak<WatchPort>) {
        let port = Arc::new(WatchPort::new(wake));
        let feed = Arc::downgrade(&port);
        (Self { port }, feed)
    }
}

impl Drop for SystemDirectoryWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl WatchPort {
    fn new(wake: Wake) -> Self {
        Self {
            state: Mutex::default(),
            signal: Condvar::new(),
            wake,
        }
    }

    fn accept(&self, watched: &Path, event: notify::Result<Event>) {
        let mut state = self.state.lock().expect("watch state poisoned");
        if state.stopped || state.terminal || state.pending.invalidated {
            return;
        }
        match event {
            Ok(event)
                if event.paths.iter().any(|path| path == watched)
                    && (event.info() == Some("unmount")
                        || matches!(
                            event.kind,
                            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                        )) =>
            {
                state.pending.invalidate();
            }
            Ok(event) if !event.need_rescan() => {
                let kind = match event.kind {
                    EventKind::Access(_) => return,
                    EventKind::Create(_) => WatchEventKind::Create,
                    EventKind::Modify(ModifyKind::Name(_)) => WatchEventKind::Rename,
                    EventKind::Modify(_) => WatchEventKind::Modify,
                    EventKind::Remove(_) => WatchEventKind::Remove,
                    _ => WatchEventKind::Other,
                };
                for path in event.paths {
                    if path.parent() == Some(watched)
                        && let Some(name) = path.file_name()
                    {
                        state.pending.add(encode_name(name), kind);
                    }
                }
            }
            _ => state.pending.rescan(),
        }
        drop(state);
        self.signal.notify_one();
    }

    fn run(&self, debounce: Duration) {
        let mut state = self.state.lock().expect("watch state poisoned");
        while !state.stopped {
            state = self
                .signal
                .wait_while(state, |s| !s.stopped && !s.pending.has_events())
                .expect("watch state poisoned");
            let deadline = Instant::now() + debounce;
            while !state.stopped && !state.pending.invalidated {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                (state, _) = self
                    .signal
                    .wait_timeout(state, remaining)
                    .expect("watch state poisoned");
            }
            if state.stopped {
                return;
            }
            let pending = std::mem::take(&mut state.pending);
            let terminal = pending.invalidated;
            state.terminal = terminal;
            let wake = !state.ready.has_events() || terminal;
            state.ready.merge(pending);
            drop(state);
            if wake {
                (self.wake)();
            }
            if terminal {
                return;
            }
            state = self.state.lock().expect("watch state poisoned");
        }
    }

    pub(crate) fn publish_preview(&self, batch: &SystemWatchBatch) {
        if batch.events.is_empty() && !batch.rescan && !batch.invalidated {
            return;
        }
        let mut state = self.state.lock().expect("watch state poisoned");
        if state.stopped || state.terminal {
            return;
        }
        let wake = !state.ready.has_events() || batch.invalidated;
        state.terminal = batch.invalidated;
        if batch.rescan {
            state.ready.rescan();
        }
        if batch.invalidated {
            state.ready.invalidate();
        }
        for event in &batch.events {
            state.ready.add(event.path.clone(), event.kind);
        }
        drop(state);
        if wake {
            (self.wake)();
        }
    }
}

fn watch_error(error: notify::Error) -> ServiceError {
    ServiceError::new("Io", format!("system directory watch failed: {error}"))
}
