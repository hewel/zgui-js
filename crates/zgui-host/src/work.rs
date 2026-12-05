//! Owner-thread roots and registrations; workers receive only owned service requests.
use crate::runtime_capabilities::ResolvedCapabilities;
use crate::session::ResourceCounts;
use crate::{
    assets::{AssetError, AssetProvider, AssetSource, Delivery, MAX_SAFE_ID},
    package::Package,
    shell::Shell,
};
use host_services::Completion;
pub(super) use js_runtime::v8_helpers::{read_uint8_array, set_method, set_prop};
use js_runtime::{
    JsResult, PendingException, new_closure, register_teardown_hook, v8,
    v8_helpers::{
        alloc_string, get_prop, read_bounded_utf8, read_uint8_array_arc, read_uint8_array_arc_vec,
        throw_range_error, throw_reference_error, throw_type_error,
    },
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, HashMap, VecDeque, hash_map::Entry},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};
use zgui::{
    platform::{SurfaceId, WakeReason, Waker},
    runtime::{AppTimers, ImageBlobs},
    view::{
        HostHandle,
        host::{FrameRequestId, Repeat, TimerId},
    },
    vocab::Timestamp,
};

mod clipboard;
mod coordinator;
mod external;
mod fonts;
mod fs;
mod invocation;
mod locale;
mod network;
mod node_capture;
mod sqlite;
mod workers;

use coordinator::{
    CancelOrigin, ClockTag, ImageLedger, ImagePool, PromiseSlot, PromiseSlots, SlotSpec,
};
pub(crate) use coordinator::{ImagePoolLedgerSnapshot, StopStage, WorkPhase};
pub(crate) use fs::DroppedEntries;
pub(crate) use invocation::Launch;
pub(crate) use node_capture::{CaptureTargetError, ResolvedCaptureTarget};
pub(crate) use workers::WorkerStep;

const MAX_CALLBACKS: usize = 1024;
const MAX_CONSOLE_LINE_BYTES: usize = 4096;
// Match the binary socket frame cap; direct images have a separate session budget.
const MAX_DIRECT_IMAGE_BYTES: u32 = 8 * 1024 * 1024;
const MAX_DIRECT_IMAGES: u32 = 64;
const MAX_DIRECT_BYTES_PER_SESSION: u32 = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Loading,
    Mounting,
    Mounted,
    Stopping,
    Disposed,
}
#[derive(Clone, Copy)]
pub(super) enum Arguments {
    Timer,
    Frame(f64),
}
pub(super) struct ScheduledCall {
    id: u64,
    pub callback: Rc<v8::Global<v8::Function>>,
    pub arguments: Arguments,
}
enum IntervalSchedule {
    Armed(TimerId),
    InFlight,
}
enum NativeRegistration {
    Timer(TimerId),
    Interval {
        schedule: IntervalSchedule,
        period: Duration,
    },
    Frame {
        host: HostHandle,
        id: FrameRequestId,
        pinned: bool,
    },
}
struct Registration {
    native: NativeRegistration,
    callback: Rc<v8::Global<v8::Function>>,
}

struct FrameHostEntry {
    surface: SurfaceId,
    host: HostHandle,
    occluded: bool,
}

enum Scheduler {
    Window(HostHandle),
    Shell(AppTimers),
}

/// Package and service authority owned by one generation of Work.
pub(crate) struct WorkSession {
    pub(crate) package: Option<Rc<Package>>,
    pub(crate) capabilities: Arc<crate::package::Capabilities>,
    pub(crate) generation: u64,
    pub(crate) assets: AssetSource,
    pub(crate) fonts: zgui::app::Fonts,
    pub(crate) offscreen_capture_supported: bool,
    pub(crate) launch: Launch,
    pub(crate) resolved: ResolvedCapabilities,
}

pub(crate) struct Work {
    registrations: RefCell<HashMap<u64, Registration>>,
    ready: RefCell<VecDeque<ScheduledCall>>,
    slots: PromiseSlots,
    asset_slots: RefCell<HashMap<u64, PromiseSlot>>,
    mode: Cell<Mode>,
    cleanup_shell: OnceCell<Rc<Shell>>,
    gesture_source: OnceCell<Rc<ui_bridge::BridgeGroup>>,
    generation: u64,
    scheduler: Scheduler,
    frame_hosts: RefCell<Vec<FrameHostEntry>>,
    provider: Box<dyn AssetProvider>,
    image_blobs: ImageBlobs,
    pub(crate) frame_streams: Rc<crate::frame_stream::Streams>,
    images: ImageLedger,
    fast_cursor: Cell<u8>,
    io_cursor: Cell<u8>,
    clipboard: clipboard::ClipboardState,
    fonts: fonts::FontsState,
    node_capture: node_capture::NodeCaptureState,
    fs: fs::FsCoordinator,
    invocations: invocation::Invocations,
    locale: host_services::locale::LocaleContext,
    network: network::NetworkState,
    sqlite: sqlite::SqliteState,
    workers: workers::WorkersState,
    external: external::External,
    resolved: ResolvedCapabilities,
    error_stack_getter: RefCell<Option<v8::Global<v8::Function>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Work {
    pub(crate) fn image_pool_snapshot(&self) -> ImagePoolLedgerSnapshot {
        self.images.snapshot()
    }

    pub(crate) fn worker_reserved_heap_bytes(&self) -> u64 {
        self.workers.reserved_heap_bytes()
    }

    /// Builds the owner-thread services for a primary surface.
    pub(crate) fn new(
        session: WorkSession,
        host: HostHandle,
        surface: SurfaceId,
        waker: Arc<dyn Waker>,
    ) -> Rc<Self> {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            waker.wake(WakeReason::ReactiveWork {
                surfaces: vec![surface].into_boxed_slice(),
            })
        });
        let frame_hosts = vec![FrameHostEntry {
            surface,
            host: host.clone(),
            occluded: false,
        }];
        Self::with_scheduler(session, wake, Scheduler::Window(host), frame_hosts)
    }

    /// Uses application timing and wakes that remain valid without surfaces.
    pub(crate) fn new_shell(
        session: WorkSession,
        timers: AppTimers,
        waker: Arc<dyn Waker>,
    ) -> Rc<Self> {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || waker.wake(WakeReason::AppWork));
        Self::with_scheduler(session, wake, Scheduler::Shell(timers), Vec::new())
    }

    fn with_scheduler(
        session: WorkSession,
        wake: Arc<dyn Fn() + Send + Sync>,
        scheduler: Scheduler,
        frame_hosts: Vec<FrameHostEntry>,
    ) -> Rc<Self> {
        let WorkSession {
            package,
            capabilities,
            generation,
            assets,
            fonts: app_fonts,
            offscreen_capture_supported,
            resolved,
            launch,
        } = session;
        let allow_clipboard_read = capabilities.clipboard.read;
        let allow_offscreen_capture = capabilities.offscreen_capture;
        let fonts = fonts::FontsState::new(app_fonts, &assets);
        let node_capture = node_capture::NodeCaptureState::new(
            allow_offscreen_capture,
            offscreen_capture_supported,
        );
        let fs = fs::FsCoordinator::new(
            package.as_deref(),
            capabilities.files.workspace_grant_ceiling(),
            capabilities.system_files.clone(),
            &assets,
        );
        let invocations = invocation::Invocations::new(&assets, launch);
        let locale = match &assets {
            AssetSource::Live(_) => host_services::locale::LocaleContext::live(),
            AssetSource::Fixture(fixture) => fixture.locale().clone(),
        };
        let network = network::NetworkState::new(&capabilities, &assets);
        let sqlite = sqlite::SqliteState::new(package.clone(), Arc::clone(&capabilities), &assets);
        let workers = workers::WorkersState::new(package.clone(), &assets);
        let external = external::External::new(package.clone(), capabilities, &assets);
        Rc::new(Self {
            registrations: RefCell::new(HashMap::new()),
            ready: RefCell::new(VecDeque::new()),
            slots: PromiseSlots::default(),
            asset_slots: RefCell::new(HashMap::new()),
            mode: Cell::new(Mode::Loading),
            cleanup_shell: OnceCell::new(),
            gesture_source: OnceCell::new(),
            generation,
            scheduler,
            frame_hosts: RefCell::new(frame_hosts),
            provider: assets.bind(package, generation, wake.clone()),
            image_blobs: ImageBlobs::new(generation),
            frame_streams: Rc::new(crate::frame_stream::Streams::new(generation)),
            images: ImageLedger::default(),
            fast_cursor: Cell::new(0),
            io_cursor: Cell::new(0),
            clipboard: clipboard::ClipboardState::new(allow_clipboard_read),
            fonts,
            node_capture,
            fs,
            invocations,
            locale,
            network,
            sqlite,
            workers,
            external,
            resolved,
            error_stack_getter: RefCell::new(None),
            wake,
        })
    }

    /// Share the session's disposal barrier with every Work creation path.
    pub(crate) fn guard_cleanup_with(&self, shell: Rc<Shell>) {
        assert!(
            self.cleanup_shell.set(shell).is_ok(),
            "work cleanup barrier must be bound once for generation {}",
            self.generation
        );
    }

    /// Share the session's bridge group so gesture-gated services can verify active user input.
    pub(crate) fn set_gesture_source(&self, bridges: Rc<ui_bridge::BridgeGroup>) {
        assert!(
            self.gesture_source.set(bridges).is_ok(),
            "work gesture source must be bound once for generation {}",
            self.generation
        );
    }

    pub(crate) fn in_user_gesture(&self) -> bool {
        self.gesture_source
            .get()
            .is_some_and(|bridges| bridges.in_user_gesture())
    }

    /// Registers a live surface as an available frame source.
    pub(crate) fn add_frame_host(self: &Rc<Self>, surface: SurfaceId, host: HostHandle) {
        {
            let mut hosts = self.frame_hosts.borrow_mut();
            if hosts.iter().any(|entry| entry.host.ptr_eq(&host)) {
                return;
            }
            hosts.push(FrameHostEntry {
                surface,
                host: host.clone(),
                occluded: false,
            });
        }
        self.migrate_unscoped_frames(&host, |current| {
            !current.ptr_eq(&host) && self.is_frame_host_occluded(current)
        });
    }

    /// Removes a retiring surface and migrates any remaining pending frame callbacks to a
    /// live non-occluded surface rather than cancelling them mid-flight.
    pub(crate) fn remove_frame_host(self: &Rc<Self>, removed: &HostHandle) {
        self.frame_hosts
            .borrow_mut()
            .retain(|entry| !entry.host.ptr_eq(removed));
        let replacement = self.pick_frame_host();
        let mut migrated = false;
        let mut registrations = self.registrations.borrow_mut();
        let ids: Vec<u64> = registrations
            .iter()
            .filter_map(|(&id, reg)| match &reg.native {
                NativeRegistration::Frame { host, .. } if host.ptr_eq(removed) => Some(id),
                _ => None,
            })
            .collect();
        for id in ids {
            let Some(reg) = registrations.get_mut(&id) else {
                continue;
            };
            let NativeRegistration::Frame {
                host,
                id: old_native,
                ..
            } = &reg.native
            else {
                continue;
            };
            host.cancel_frame_callback(*old_native);
            if let Some(target) = &replacement {
                let new_native = self.schedule_native_frame(id, target);
                reg.native = NativeRegistration::Frame {
                    host: target.clone(),
                    id: new_native,
                    pinned: false,
                };
                migrated = true;
            } else {
                registrations.remove(&id);
            }
        }
        drop(registrations);
        if migrated {
            (self.wake)();
        }
    }

    /// Updates occlusion state for a surface and migrates unscoped callbacks off occluded hosts.
    pub(crate) fn set_frame_host_occluded(self: &Rc<Self>, surface: SurfaceId, occluded: bool) {
        let changed = {
            let mut hosts = self.frame_hosts.borrow_mut();
            let Some(entry) = hosts.iter_mut().find(|entry| entry.surface == surface) else {
                return;
            };
            if entry.occluded == occluded {
                None
            } else {
                entry.occluded = occluded;
                Some(entry.host.clone())
            }
        };
        let Some(changed_host) = changed else {
            return;
        };
        if occluded {
            if let Some(replacement) = self.pick_non_occluded_host_other_than(&changed_host) {
                self.migrate_unscoped_frames(&replacement, |current| current.ptr_eq(&changed_host));
            }
        } else {
            self.migrate_unscoped_frames(&changed_host, |current| {
                !current.ptr_eq(&changed_host) && self.is_frame_host_occluded(current)
            });
        }
    }

    fn has_frame_host(&self, target: &HostHandle) -> bool {
        self.frame_hosts
            .borrow()
            .iter()
            .any(|entry| entry.host.ptr_eq(target))
    }

    fn pick_frame_host(&self) -> Option<HostHandle> {
        let hosts = self.frame_hosts.borrow();
        hosts
            .iter()
            .find(|entry| !entry.occluded)
            .or_else(|| hosts.first())
            .map(|entry| entry.host.clone())
    }

    fn pick_non_occluded_host_other_than(&self, excluded: &HostHandle) -> Option<HostHandle> {
        self.frame_hosts
            .borrow()
            .iter()
            .find(|entry| !entry.occluded && !entry.host.ptr_eq(excluded))
            .map(|entry| entry.host.clone())
    }

    fn is_frame_host_occluded(&self, target: &HostHandle) -> bool {
        self.frame_hosts
            .borrow()
            .iter()
            .find(|entry| entry.host.ptr_eq(target))
            .is_some_and(|entry| entry.occluded)
    }

    fn schedule_native_frame(self: &Rc<Self>, id: u64, host: &HostHandle) -> FrameRequestId {
        let weak = Rc::downgrade(self);
        host.request_frame_callback(Rc::new(move |timestamp: Timestamp| {
            if let Some(owner) = weak.upgrade() {
                owner.fire(
                    id,
                    Arguments::Frame(timestamp.since_origin().as_secs_f64() * 1000.0),
                );
            }
        }))
    }

    fn migrate_unscoped_frames(
        self: &Rc<Self>,
        to: &HostHandle,
        should_migrate: impl Fn(&HostHandle) -> bool,
    ) {
        let mut migrated = false;
        let mut registrations = self.registrations.borrow_mut();
        for (&id, reg) in registrations.iter_mut() {
            if let NativeRegistration::Frame {
                host,
                id: old_native,
                pinned: false,
            } = &reg.native
                && should_migrate(host)
            {
                host.cancel_frame_callback(*old_native);
                let new_native = self.schedule_native_frame(id, to);
                reg.native = NativeRegistration::Frame {
                    host: to.clone(),
                    id: new_native,
                    pinned: false,
                };
                migrated = true;
            }
        }
        drop(registrations);
        if migrated {
            (self.wake)();
        }
    }

    /// Attaches a region-scoped `requestAnimationFrame` onto a bridge API object so springs and
    /// effects inside that surface tick on its own Wayland/native frame cadence.
    pub(crate) fn install_region_frame_api<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        api: v8::Local<'s, v8::Object>,
        host: HostHandle,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, api, "requestAnimationFrame", move |s, args| {
            let callback = expect_function(s, args.get(0))?;
            let id = owner(&weak, s)?.register_frame(s, callback, Some(host.clone()))?;
            Ok(v8::Number::new(s, id).into())
        })
    }

    pub(crate) fn contract_failure(&self) -> Option<crate::assets::ContractFailure> {
        self.provider.contract_failure()
    }

    pub(crate) fn image_blobs(&self) -> &ImageBlobs {
        &self.image_blobs
    }

    /// Reclaim image storage after the retiring session has counted leaked handles.
    pub(crate) fn clear_images(&self) {
        self.image_blobs.clear();
        self.images.clear();
    }

    /// Returns the path grants used by service admission and native images.
    #[must_use]
    pub(crate) fn resolved_capabilities(&self) -> &ResolvedCapabilities {
        &self.resolved
    }

    /// Registers host-owned encoded bytes directly in the active session.
    pub(crate) fn register_image_bytes(&self, bytes: Arc<[u8]>) -> std::io::Result<String> {
        if !self.can_create_work() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "image registration requires an active session",
            ));
        }
        self.image_blobs.register(bytes)
    }

    /// Provider rejection to a JavaScript exception. Type/Range map to the
    /// ordinary exception classes; Contract is the sticky fixture failure with
    /// its machine-readable code.
    pub(super) fn asset_error(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        error: AssetError,
    ) -> PendingException {
        match error {
            AssetError::Type(message) => throw_type_error(s, &message),
            AssetError::Range(message) => throw_range_error(s, &message),
            AssetError::Contract(failure) => throw_service_error(s, failure.code, &failure.message),
        }
    }
    pub(crate) fn mounting(&self) {
        self.mode.set(Mode::Mounting);
    }
    pub(crate) fn mounted(&self) {
        self.mode.set(Mode::Mounted);
    }
    pub(super) fn next_call(&self) -> Option<ScheduledCall> {
        self.ready.borrow_mut().pop_front()
    }
    #[cfg(test)]
    pub(crate) fn next_completion(&self) -> Option<Completion> {
        if self.mode.get() != Mode::Mounted {
            return None;
        }
        self.provider.next_completion()
    }
    pub(crate) fn has_deliverable_work(&self) -> bool {
        self.mode.get() == Mode::Mounted
            && (self.has_phase_work(WorkPhase::FastCompletions)
                || self.has_phase_work(WorkPhase::ScheduledCalls)
                || self.clipboard.has_ops()
                || self.has_phase_work(WorkPhase::HostIo)
                || self.has_phase_work(WorkPhase::Network)
                || self.workers.has_events())
    }

    /// Operations that the preview must wait for on wall time, not fixture time.
    /// Open-ended subscriptions, delayed fixture deliveries and lockstep worker
    /// quanta are deliberately not part of this barrier.
    pub(crate) fn has_inflight_host_ops(&self) -> bool {
        self.mode.get() == Mode::Mounted
            && self
                .slots
                .has_inflight_wall_clock(self.fs.has_preview_worker())
    }

    /// Owner-visible backlog. Live worker mailboxes contribute once an event
    /// has been selected for delivery; idle registrations are not queued work.
    pub(crate) fn pending_count(&self) -> usize {
        self.ready.borrow().len()
            + self.slots.counted_requests()
            + self.invocations.pending()
            + self.network.pending_count(self.generation)
            + self.workers.pending_count()
            + self.external.pending_count(self.generation)
    }
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        let registrations = self.registrations.borrow();
        let ready = self.ready.borrow();
        let active_timers = registrations
            .values()
            .filter(|item| {
                matches!(
                    item.native,
                    NativeRegistration::Timer(_)
                        | NativeRegistration::Interval {
                            schedule: IntervalSchedule::Armed(_),
                            ..
                        }
                )
            })
            .count();
        let ready_timers = ready
            .iter()
            .filter(|item| matches!(item.arguments, Arguments::Timer))
            .count();
        let executing_intervals = registrations
            .iter()
            .filter(|(id, item)| {
                matches!(
                    item.native,
                    NativeRegistration::Interval {
                        schedule: IntervalSchedule::InFlight,
                        ..
                    }
                ) && !ready
                    .iter()
                    .any(|call| call.id == **id && matches!(call.arguments, Arguments::Timer))
            })
            .count();
        let timers = active_timers + ready_timers + executing_intervals;
        let frames = registrations
            .values()
            .filter(|item| matches!(item.native, NativeRegistration::Frame { .. }))
            .count()
            + ready
                .iter()
                .filter(|item| matches!(item.arguments, Arguments::Frame(_)))
                .count();
        (timers, frames, self.slots.counted_requests())
    }

    fn service_resources(&self) -> ResourceCounts {
        let external = self.external.counts();
        let sqlite = self.sqlite.counts();
        let fs = self.fs.counts(&self.slots);
        let network = self.network.counts();
        ResourceCounts {
            image_handles: self.image_blobs.len(),
            frame_streams: self.frame_streams.count(),
            imported_frame_fds: self.frame_streams.budget.fds(),
            unix_sockets: external.sockets,
            child_processes: external.processes,
            control_listeners: external.listeners,
            sqlite_databases: sqlite.databases,
            sqlite_transactions: sqlite.transactions,
            file_handles: fs.workspace_handles,
            fs_watchers: fs.workspace_watchers,
            system_file_handles: fs.system_handles,
            file_jobs: fs.file_jobs,
            file_conflicts: fs.file_conflicts,
            volume_watchers: fs.volume_watchers,
            http_requests: network.http_requests,
            event_streams: network.event_streams,
            web_sockets: network.web_sockets,
            workers: self.workers.count(),
            ..ResourceCounts::default()
        }
    }

    pub(crate) fn resources(&self) -> ResourceCounts {
        let (timers, frame_callbacks, requests) = self.counts();
        ResourceCounts {
            timers,
            frame_callbacks,
            requests,
            ..self.service_resources()
        }
    }

    fn can_create_work(&self) -> bool {
        matches!(self.mode.get(), Mode::Mounting | Mode::Mounted)
            && self
                .cleanup_shell
                .get()
                .is_none_or(|shell| !shell.cleanup_in_progress())
    }

    pub(super) fn require_creation(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
        if !self.can_create_work() {
            return Err(throw_type_error(
                s,
                "host work is unavailable during preflight or disposal",
            ));
        }
        Ok(())
    }

    pub(super) fn id(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<u64> {
        self.provider
            .registration_id()
            .ok_or_else(|| throw_range_error(s, "host registration identifiers exhausted"))
    }

    pub(crate) fn install<'s>(self: &Rc<Self>, s: &mut v8::PinScope<'s, '_>) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        register_teardown_hook(s, move || {
            if let Some(work) = weak.upgrade() {
                work.clear_v8_handles();
            }
        })?;
        // Capture V8's native frames rather than formatting a lazy .stack through guest hooks.
        s.set_capture_stack_trace_for_uncaught_exceptions(true, MAX_CONSOLE_STACK_FRAMES as i32);
        let getter = capture_native_error_stack_getter(s)?;
        *self.error_stack_getter.borrow_mut() = Some(getter);

        let globals = s.get_current_context().global(s);
        let console = v8::Object::new(s);
        for level in ["log", "info", "warn", "error", "debug"] {
            let weak = Rc::downgrade(self);
            install_fn(s, console, level, move |s, args| {
                let getter = weak.upgrade().and_then(|work| work.error_stack_getter(s));
                let mut values = [v8::undefined(s).into(); 32];
                let len = args.length().min(values.len() as i32) as usize;
                for (i, value) in values[..len].iter_mut().enumerate() {
                    *value = args.get(i as i32);
                }
                let line = format_console_line(s, &values[..len], getter)?;
                eprintln!("js[{level}]: {line}");
                Ok(v8::undefined(s).into())
            })?;
        }
        set_prop(s, globals, "console", console.into())?;

        for (name, repeat) in [("setTimeout", false), ("setInterval", true)] {
            let weak = Rc::downgrade(self);
            install_fn(s, globals, name, move |s, args| {
                let callback = expect_function(s, args.get(0))?;
                let delay = if args.length() >= 2 {
                    expect_f64(s, args.get(1))?
                } else {
                    0.0
                };
                let delay = validate_timer_delay(s, delay)?;
                let period =
                    Duration::from_secs_f64(if repeat { delay.max(1.0) } else { delay } / 1000.0);
                let id = owner(&weak, s)?.register_timer(
                    s,
                    callback,
                    period,
                    repeat.then_some(period),
                )?;
                Ok(v8::Number::new(s, id).into())
            })?;
        }
        let weak = Rc::downgrade(self);
        js_runtime::set_abort_timeout_scheduler(s, move |s, callback, delay_ms| {
            owner(&weak, s)?.register_timer(
                s,
                callback,
                Duration::from_secs_f64(delay_ms / 1000.0),
                None,
            )?;
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, globals, "requestAnimationFrame", move |s, args| {
            let callback = expect_function(s, args.get(0))?;
            let id = owner(&weak, s)?.register_frame(s, callback, None)?;
            Ok(v8::Number::new(s, id).into())
        })?;
        for name in ["clearTimeout", "clearInterval"] {
            let weak = Rc::downgrade(self);
            install_fn(s, globals, name, move |s, args| {
                let owner = owner(&weak, s)?;
                let value = args.get(0);
                if !value.is_null_or_undefined() {
                    let number = expect_f64(s, value)?;
                    owner.cancel_registration(registration_id(s, number)?, false);
                }
                Ok(v8::undefined(s).into())
            })?;
        }
        let weak = Rc::downgrade(self);
        install_fn(s, globals, "cancelAnimationFrame", move |s, args| {
            let number = expect_f64(s, args.get(0))?;
            let id = registration_id(s, number)?;
            owner(&weak, s)?.cancel_registration(id, true);
            Ok(v8::undefined(s).into())
        })?;

        let services = v8::Object::new(s);
        let weak = Rc::downgrade(self);
        install_fn(s, services, "readTextAsset", move |s, args| {
            let work = owner(&weak, s)?;
            let path = args.get(0);
            work.provider
                .validate_arguments(args.length() as usize, path.is_string())
                .map_err(|error| work.asset_error(s, error))?;
            let path = expect_string(s, path)?;
            Ok(work.read_asset(s, path)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "registerImageAsset", move |s, args| {
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            if args.length() != 1 {
                return Err(throw_type_error(
                    s,
                    "registerImageAsset requires exactly one string path",
                ));
            }
            let path = expect_string(s, args.get(0))?;
            let bytes = work
                .provider
                .image_asset(&path)
                .map_err(|error| work.asset_error(s, error))?;
            Ok(work
                .lease_encoded_image(s, ImagePool::Package, bytes)?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "registerImageBytes", move |s, args| {
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            if args.length() != 1 {
                return Err(throw_type_error(
                    s,
                    "registerImageBytes requires exactly one Uint8Array",
                ));
            }
            let view = work.direct_image_view(s, args.get(0), None)?;
            let bytes = read_uint8_array_arc(
                s,
                view,
                MAX_DIRECT_IMAGE_BYTES as usize,
                "image bytes",
                |_, _| Ok(()),
            )?;
            Ok(work
                .lease_encoded_image(s, ImagePool::Direct, bytes)?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "registerImagePixels", move |s, args| {
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            if !(3..=4).contains(&args.length()) {
                return Err(throw_type_error(
                    s,
                    "registerImagePixels requires a Uint8Array, width, height, and optional options",
                ));
            }
            let width = raw_image_dimension(s, args.get(1))?;
            let height = raw_image_dimension(s, args.get(2))?;
            let len = ImageBlobs::raw_rgba_len(width, height).ok_or_else(|| {
                throw_range_error(s, "image dimensions must be between 1 and 8192")
            })?;
            // Options can run JS getters. Read them before inspecting the view or its budget.
            let premultiplied = raw_image_premultiplied(s, args.get(3))?;
            let view = work.direct_image_view(s, args.get(0), Some(len))?;
            let pixels = read_uint8_array_arc_vec(
                s,
                view,
                MAX_DIRECT_IMAGE_BYTES as usize,
                "image bytes",
                |_, _| Ok(()),
            )?;
            Ok(work
                .lease_raw_rgba_image(s, ImagePool::Direct, width, height, pixels, premultiplied)?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getResolvedCapabilities", move |s, _| {
            Ok(owner(&weak, s)?.capability_snapshot(s)?.into())
        })?;
        self.install_clipboard(s, services)?;
        self.install_fonts(s, services)?;
        self.install_node_capture(s, services)?;
        self.install_fs(s, services)?;
        self.install_invocations(s, services)?;
        self.install_locale(s, services)?;
        self.install_network(s, services)?;
        self.install_sqlite(s, services)?;
        self.install_workers(s, services)?;
        self.install_external(s, services)?;
        set_prop(s, globals, "__zguiServices", services.into())
    }

    fn capability_snapshot<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let paths = |s: &mut v8::PinScope<'s, '_>, paths: &[String]| -> JsResult<_> {
            let len = i32::try_from(paths.len())
                .map_err(|_| throw_range_error(s, "too many capability paths"))?;
            let array = v8::Array::new(s, len);
            for (index, path) in (0..).zip(paths) {
                let value = alloc_string(s, path)?;
                set_array_index(s, array, index, value.into())?;
            }
            Ok(array)
        };
        let named_paths = |s: &mut v8::PinScope<'s, '_>,
                           paths: &BTreeMap<String, Option<String>>|
         -> JsResult<_> {
            let named = v8::Object::new(s);
            let null = v8::null(s);
            match named.set_prototype(s, null.into()) {
                Some(true) => {}
                Some(false) => {
                    return Err(throw_type_error(s, "cannot set capability map prototype"));
                }
                None => return Err(PendingException),
            }
            for (name, path) in paths {
                let value = path_value(s, path.as_deref())?;
                set_prop(s, named, name, value)?;
            }
            Ok(named)
        };
        let snapshot = v8::Object::new(s);
        let image_prefixes = paths(s, self.resolved.image_prefixes())?;
        set_prop(s, snapshot, "imagePrefixes", image_prefixes.into())?;
        let named_image_prefixes = named_paths(s, self.resolved.named_image_prefixes())?;
        set_prop(
            s,
            snapshot,
            "namedImagePrefixes",
            named_image_prefixes.into(),
        )?;
        let unix_sockets = paths(s, self.resolved.unix_sockets())?;
        set_prop(s, snapshot, "unixSockets", unix_sockets.into())?;
        let named_sockets = named_paths(s, self.resolved.named_sockets())?;
        set_prop(s, snapshot, "namedSockets", named_sockets.into())?;
        Ok(snapshot)
    }

    fn reserve_callback_id(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<u64> {
        self.require_creation(s)?;
        let exhausted = {
            let registrations = self.registrations.borrow();
            let ready = self.ready.borrow();
            let distinct_ready = ready
                .iter()
                .filter(|call| !registrations.contains_key(&call.id))
                .count();
            registrations.len() + distinct_ready >= MAX_CALLBACKS
        };
        if exhausted {
            return Err(throw_range_error(
                s,
                "native scheduled callback limit reached",
            ));
        }
        self.id(s)
    }

    fn schedule_native_timer(self: &Rc<Self>, id: u64, delay: Duration) -> Option<TimerId> {
        let weak = Rc::downgrade(self);
        let native_cb = Rc::new(move || {
            if let Some(owner) = weak.upgrade() {
                owner.fire(id, Arguments::Timer);
            }
        });
        match &self.scheduler {
            Scheduler::Window(host) => Some(host.schedule(delay, Repeat::Once, native_cb)),
            Scheduler::Shell(timers) => timers.schedule(delay, native_cb),
        }
    }

    fn register_timer<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        callback: v8::Local<'s, v8::Function>,
        delay: Duration,
        repeat: Option<Duration>,
    ) -> JsResult<f64> {
        let id = self.reserve_callback_id(s)?;
        let timer = self.schedule_native_timer(id, delay).ok_or_else(|| {
            throw_reference_error(s, "application timer scheduler is unavailable")
        })?;
        let native = match repeat {
            Some(period) => NativeRegistration::Interval {
                schedule: IntervalSchedule::Armed(timer),
                period,
            },
            None => NativeRegistration::Timer(timer),
        };
        self.registrations.borrow_mut().insert(
            id,
            Registration {
                native,
                callback: Rc::new(v8::Global::new(s, callback)),
            },
        );
        Ok(id as f64)
    }

    pub(super) fn rearm_interval_if_active(self: &Rc<Self>, id: u64) {
        if self.mode.get() != Mode::Mounted {
            let mut registrations = self.registrations.borrow_mut();
            if matches!(
                registrations.get(&id).map(|reg| &reg.native),
                Some(NativeRegistration::Interval {
                    schedule: IntervalSchedule::InFlight,
                    ..
                })
            ) {
                registrations.remove(&id);
            }
            return;
        }
        let period = match self.registrations.borrow().get(&id).map(|reg| &reg.native) {
            Some(NativeRegistration::Interval {
                schedule: IntervalSchedule::InFlight,
                period,
            }) => *period,
            _ => return,
        };
        let Some(timer) = self.schedule_native_timer(id, period) else {
            self.registrations.borrow_mut().remove(&id);
            return;
        };
        let mut registrations = self.registrations.borrow_mut();
        if let Some(Registration {
            native:
                NativeRegistration::Interval {
                    schedule: schedule @ IntervalSchedule::InFlight,
                    ..
                },
            ..
        }) = registrations.get_mut(&id)
        {
            *schedule = IntervalSchedule::Armed(timer);
        } else {
            drop(registrations);
            self.cancel_native_timer(timer);
        }
    }

    fn register_frame<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        callback: v8::Local<'s, v8::Function>,
        explicit_host: Option<HostHandle>,
    ) -> JsResult<f64> {
        let id = self.reserve_callback_id(s)?;
        let (host, pinned) = match explicit_host {
            Some(host) if self.has_frame_host(&host) => (host, true),
            _ => {
                let fallback = self.pick_frame_host().ok_or_else(|| {
                    throw_reference_error(s, "requestAnimationFrame requires an open surface")
                })?;
                (fallback, false)
            }
        };
        let native_id = self.schedule_native_frame(id, &host);
        self.registrations.borrow_mut().insert(
            id,
            Registration {
                native: NativeRegistration::Frame {
                    host,
                    id: native_id,
                    pinned,
                },
                callback: Rc::new(v8::Global::new(s, callback)),
            },
        );
        Ok(id as f64)
    }

    fn fire(&self, id: u64, arguments: Arguments) {
        let callback = {
            let mut registrations = self.registrations.borrow_mut();
            let Entry::Occupied(mut entry) = registrations.entry(id) else {
                return;
            };
            match &mut entry.get_mut().native {
                NativeRegistration::Interval { schedule, .. } => {
                    if self.mode.get() != Mode::Mounted {
                        entry.remove();
                        return;
                    }
                    if matches!(schedule, IntervalSchedule::InFlight) {
                        return;
                    }
                    *schedule = IntervalSchedule::InFlight;
                    entry.get().callback.clone()
                }
                NativeRegistration::Timer(_) | NativeRegistration::Frame { .. } => {
                    let registration = entry.remove();
                    if self.mode.get() != Mode::Mounted {
                        return;
                    }
                    registration.callback
                }
            }
        };
        // The owner checkpoint follows native delivery. Drain the batch with
        // a shared budget, rather than resetting a budget per timer or frame.
        self.ready.borrow_mut().push_back(ScheduledCall {
            id,
            callback,
            arguments,
        });
        if matches!(self.scheduler, Scheduler::Shell(_)) && matches!(arguments, Arguments::Timer) {
            (self.wake)();
        }
    }
    fn cancel_registration(&self, id: u64, frame: bool) {
        self.ready.borrow_mut().retain(|call| {
            !(call.id == id && matches!(call.arguments, Arguments::Frame(_)) == frame)
        });
        let mut registrations = self.registrations.borrow_mut();
        let Entry::Occupied(entry) = registrations.entry(id) else {
            return;
        };
        let is_frame = matches!(entry.get().native, NativeRegistration::Frame { .. });
        if is_frame != frame {
            return;
        }
        let registration = entry.remove();
        drop(registrations);
        self.cancel_native(registration.native);
    }
    fn cancel_native_timer(&self, id: TimerId) {
        match &self.scheduler {
            Scheduler::Window(host) => host.cancel_timer(id),
            Scheduler::Shell(timers) => timers.cancel(id),
        }
    }
    fn cancel_native(&self, native: NativeRegistration) {
        match native {
            NativeRegistration::Timer(id)
            | NativeRegistration::Interval {
                schedule: IntervalSchedule::Armed(id),
                ..
            } => self.cancel_native_timer(id),
            NativeRegistration::Interval {
                schedule: IntervalSchedule::InFlight,
                ..
            } => {}
            NativeRegistration::Frame { host, id, .. } => host.cancel_frame_callback(id),
        }
    }

    fn read_asset<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        path: String,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.provider
            .validate_request(
                &path,
                self.can_create_work(),
                self.asset_slots.borrow().len(),
            )
            .map_err(|error| self.asset_error(s, error))?;
        let id = self.id(s)?;
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(ClockTag::Virtual).with_on_cancel(move |origin| {
            if let Some(work) = weak.upgrade() {
                work.asset_slots.borrow_mut().remove(&id);
                if origin == CancelOrigin::Explicit {
                    work.provider.cancel(id);
                }
            }
        });
        let (slot, cancelled, object) =
            self.admit_slot_request(s, spec, "asset request cancelled")?;
        match self.provider.submit(id, path, cancelled) {
            Ok(Some(error)) => {
                self.reject_slot_error(s, slot, error.code, &error.message)?;
            }
            Ok(None) => {
                self.asset_slots.borrow_mut().insert(id, slot);
            }
            Err(error) => {
                self.slots.drop_silently(slot, &self.images);
                return Err(self.asset_error(s, error));
            }
        }
        Ok(object)
    }

    fn direct_image_view<'s>(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        value: v8::Local<'s, v8::Value>,
        expected_len: Option<usize>,
    ) -> JsResult<v8::Local<'s, v8::Uint8Array>> {
        let view = v8::Local::<v8::Uint8Array>::try_from(value)
            .map_err(|_| throw_type_error(s, "image bytes must be a Uint8Array"))?;
        let len = view.byte_length();
        if len == 0 && view.has_buffer() && view.buffer(s).ok_or(PendingException)?.was_detached() {
            return Err(throw_type_error(s, "image bytes view is detached"));
        }
        if !(1..=MAX_DIRECT_IMAGE_BYTES as usize).contains(&len) {
            return Err(throw_range_error(
                s,
                "image bytes must contain between 1 byte and 8 MiB",
            ));
        }
        if expected_len.is_some_and(|expected| expected != len) {
            return Err(throw_range_error(
                s,
                "RGBA8 image bytes must contain exactly four bytes per pixel",
            ));
        }
        if !self.images.can_admit(ImagePool::Direct, len) {
            return Err(throw_range_error(s, "session direct image budget exceeded"));
        }
        Ok(view)
    }

    pub(crate) fn settle<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        completion: Completion,
    ) -> JsResult<()> {
        if completion.generation != self.generation || self.mode.get() != Mode::Mounted {
            self.provider.settled(
                completion.request_id,
                Delivery::Ignored("stale generation or inactive session"),
            );
            return Ok(());
        }
        let slot = self.asset_slots.borrow_mut().remove(&completion.request_id);
        let Some(slot) = slot.filter(|&slot| self.slots.contains(slot)) else {
            self.provider.settled(
                completion.request_id,
                Delivery::Ignored("request already settled or cancelled"),
            );
            return Ok(());
        };
        self.provider.settled(
            completion.request_id,
            Delivery::Delivered {
                failed: completion.result.is_err(),
            },
        );
        match completion.result {
            Ok(text) => {
                self.resolve_slot_with(s, slot, |s| Ok(alloc_string(s, &text)?.into()))?;
            }
            Err(error) => {
                self.reject_slot_error(s, slot, error.code, &error.message)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn begin_stop(&self) {
        let _ = self.stop(StopStage::Begin);
    }

    /// Account for service leases left by app cleanup before forcibly releasing them.
    pub(crate) fn finish_stop(&self) -> ResourceCounts {
        self.stop(StopStage::Finish).unwrap_or_default()
    }

    pub(crate) fn error_stack_getter<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
    ) -> Option<v8::Local<'s, v8::Function>> {
        self.error_stack_getter
            .borrow()
            .as_ref()
            .map(|getter| v8::Local::new(s, getter))
    }

    pub(super) fn clear_v8_handles(&self) {
        let registrations = std::mem::take(&mut *self.registrations.borrow_mut());
        for registration in registrations.into_values() {
            self.cancel_native(registration.native);
        }
        self.ready.borrow_mut().clear();
        self.error_stack_getter.borrow_mut().take();
        self.slots.clear_v8_handles();
        self.invocations.clear_v8_handles();
        self.fs.clear_v8_handles();
        self.network.clear_v8_handles();
        self.workers.clear_v8_handles();
        self.external.clear_v8_handles();
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        self.finish_stop();
    }
}

pub(super) fn owner(weak: &Weak<Work>, s: &mut v8::PinScope<'_, '_>) -> JsResult<Rc<Work>> {
    weak.upgrade()
        .ok_or_else(|| throw_reference_error(s, "host work session is disposed"))
}

fn validate_timer_delay(s: &mut v8::PinScope<'_, '_>, delay: f64) -> JsResult<f64> {
    if !(0.0..=f64::from(u32::MAX)).contains(&delay) {
        return Err(throw_range_error(
            s,
            "timeout delay must be finite nonnegative milliseconds within u32 range",
        ));
    }
    Ok(delay)
}

fn registration_id(s: &mut v8::PinScope<'_, '_>, value: f64) -> JsResult<u64> {
    if value.fract() != 0.0 || !(1.0..=MAX_SAFE_ID as f64).contains(&value) {
        return Err(throw_range_error(
            s,
            "registration ID must be a positive safe integer",
        ));
    }
    Ok(value as u64)
}

pub(super) fn path_value<'s>(
    s: &mut v8::PinScope<'s, '_>,
    path: Option<&str>,
) -> JsResult<v8::Local<'s, v8::Value>> {
    match path {
        Some(path) => Ok(alloc_string(s, path)?.into()),
        None => Ok(v8::null(s).into()),
    }
}

pub(crate) fn service_error<'s>(
    s: &mut v8::PinScope<'s, '_>,
    code: &str,
    message: &str,
) -> JsResult<v8::Local<'s, v8::Object>> {
    if s.is_execution_terminating() {
        return Err(PendingException);
    }
    let message = alloc_string(s, message)?;
    let error = v8::Local::<v8::Object>::try_from(v8::Exception::error(s, message))
        .map_err(|_| PendingException)?;
    let code = alloc_string(s, code)?;
    set_prop(s, error, "code", code.into())?;
    Ok(error)
}

pub(super) fn throw_service_error(
    s: &mut v8::PinScope<'_, '_>,
    code: &str,
    message: &str,
) -> PendingException {
    if let Ok(error) = service_error(s, code, message) {
        s.throw_exception(error.into());
    }
    PendingException
}

pub(super) fn install_fn<'s>(
    s: &mut v8::PinScope<'s, '_>,
    target: v8::Local<'s, v8::Object>,
    name: &str,
    f: impl for<'a, 'i> Fn(
        &mut v8::PinScope<'a, 'i>,
        v8::FunctionCallbackArguments<'a>,
    ) -> JsResult<v8::Local<'a, v8::Value>>
    + 'static,
) -> JsResult<()> {
    let function = new_closure(s, move |s, args, mut rv| {
        if let Ok(value) = f(s, args) {
            rv.set(value);
        }
    })?;
    function.set_name(alloc_string(s, name)?);
    set_method(s, target, name, function)
}

pub(super) fn set_array_index<'s>(
    s: &mut v8::PinScope<'s, '_>,
    target: v8::Local<'s, v8::Array>,
    index: u32,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<()> {
    let key = v8::Integer::new_from_unsigned(s, index)
        .to_string(s)
        .ok_or(PendingException)?;
    match target.create_data_property(s, key.into(), value) {
        Some(true) => Ok(()),
        Some(false) => Err(throw_type_error(s, "cannot define array element")),
        None => Err(PendingException),
    }
}

pub(super) fn expect_string(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<String> {
    let text = v8::Local::<v8::String>::try_from(value)
        .map_err(|_| throw_type_error(s, "expected a string"))?;
    let len = text.utf8_length(s);
    string_to_utf8(s, text, len)
}

fn string_to_utf8(
    s: &mut v8::PinScope<'_, '_>,
    text: v8::Local<'_, v8::String>,
    len: usize,
) -> JsResult<String> {
    let mut bytes = vec![0; len];
    let written = text.write_utf8_v2(s, &mut bytes, v8::WriteFlags::empty(), None);
    bytes.truncate(written);
    String::from_utf8(bytes).map_err(|_| throw_type_error(s, "string contains invalid UTF-8"))
}

// Use on `Option<String>` inputs. For `Opt<String>`, check argument presence and
// call `expect_string` on any supplied argument, including null.
pub(super) fn optional_string(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<Option<String>> {
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        expect_string(s, value).map(Some)
    }
}

pub(super) fn expect_bool(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<bool> {
    v8::Local::<v8::Boolean>::try_from(value)
        .map(|value| value.is_true())
        .map_err(|_| throw_type_error(s, "expected a boolean"))
}

pub(super) fn expect_f64(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<f64> {
    v8::Local::<v8::Number>::try_from(value)
        .map(|value| value.value())
        .map_err(|_| throw_type_error(s, "expected a number"))
}

#[cfg(test)]
pub(super) fn expect_i32(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<i32> {
    Ok(expect_f64(s, value)? as i32)
}

fn unsigned_number(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    max: f64,
) -> JsResult<f64> {
    let number = expect_f64(s, value)?;
    // These conversions truncate fractions. NaN converts to zero, as with a Rust float cast.
    if number < 0.0 || number > max {
        return Err(throw_type_error(
            s,
            "number is out of range for the unsigned integer",
        ));
    }
    Ok(number)
}

pub(super) fn expect_u32(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<u32> {
    Ok(unsigned_number(s, value, f64::from(u32::MAX))? as u32)
}

pub(super) fn expect_object<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<v8::Local<'s, v8::Object>> {
    v8::Local::<v8::Object>::try_from(value).map_err(|_| throw_type_error(s, "expected an object"))
}

pub(super) fn expect_array<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<v8::Local<'s, v8::Array>> {
    v8::Local::<v8::Array>::try_from(value).map_err(|_| throw_type_error(s, "expected an array"))
}

pub(super) fn expect_function<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<v8::Local<'s, v8::Function>> {
    v8::Local::<v8::Function>::try_from(value)
        .map_err(|_| throw_type_error(s, "expected a function"))
}

fn raw_image_dimension(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<u32> {
    let number = v8::Local::<v8::Number>::try_from(value)
        .map_err(|_| throw_type_error(s, "image dimensions must be numbers"))?
        .value();
    if !(1.0..=f64::from(u32::MAX)).contains(&number) || number.fract() != 0.0 {
        return Err(throw_range_error(
            s,
            "image dimensions must be positive integers",
        ));
    }
    Ok(number as u32)
}

fn raw_image_premultiplied<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Value>,
) -> JsResult<bool> {
    if options.is_undefined() {
        return Ok(false);
    }
    let object = v8::Local::<v8::Object>::try_from(options)
        .ok()
        .filter(|obj| !obj.is_array() && !obj.is_function())
        .ok_or_else(|| throw_type_error(s, "registerImagePixels options must be an object"))?;
    let flag = get_prop(s, object, "premultiplied")?;
    if flag.is_undefined() {
        return Ok(false);
    }
    v8::Local::<v8::Boolean>::try_from(flag)
        .map(|flag| flag.is_true())
        .map_err(|_| {
            throw_type_error(
                s,
                "registerImagePixels options.premultiplied must be a boolean",
            )
        })
}

fn push_console_truncated(line: &mut String, text: &str) {
    let remaining = MAX_CONSOLE_LINE_BYTES.saturating_sub(line.len());
    if remaining == 0 || text.is_empty() {
        return;
    }
    let end = text.floor_char_boundary(text.len().min(remaining));
    line.push_str(&text[..end]);
}

const MAX_CONSOLE_PROTO_HOPS: usize = 8;

const MAX_CONSOLE_STACK_FRAMES: usize = 10;

fn capture_native_error_stack_getter(
    s: &mut v8::PinScope<'_, '_>,
) -> JsResult<v8::Global<v8::Function>> {
    let empty = v8::String::empty(s);
    let error = v8::Exception::error(s, empty);
    let error = v8::Local::<v8::Object>::try_from(error).map_err(|_| PendingException)?;
    let stack = alloc_string(s, "stack")?;
    let descriptor = error
        .get_own_property_descriptor(s, stack.into())
        .ok_or(PendingException)?;
    let descriptor = v8::Local::<v8::Object>::try_from(descriptor)
        .map_err(|_| throw_type_error(s, "V8 Error.stack descriptor is unavailable"))?;
    let getter = get_prop(s, descriptor, "get")?;
    let getter = expect_function(s, getter)?;
    Ok(v8::Global::new(s, getter))
}

enum OwnPropKind<'s> {
    DataString(v8::Local<'s, v8::String>),
    NonStringData,
    Absent,
    NativeErrorStackGetter,
    AccessorOrExotic,
}

fn inspect_own_prop<'s>(
    s: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    key: v8::Local<'s, v8::String>,
    native_stack_getter: Option<v8::Local<'s, v8::Function>>,
) -> JsResult<OwnPropKind<'s>> {
    if obj.is_proxy() || obj.is_module_namespace_object() || obj.is_arguments_object() {
        return Ok(OwnPropKind::AccessorOrExotic);
    }
    v8::tc_scope!(let tc, s);
    tc.set_capture_message(false);
    let inspected = (|| -> JsResult<OwnPropKind<'s>> {
        let descriptor = obj
            .get_own_property_descriptor(tc, key.into())
            .ok_or(PendingException)?;
        if descriptor.is_undefined() {
            return Ok(OwnPropKind::Absent);
        }
        let descriptor =
            v8::Local::<v8::Object>::try_from(descriptor).map_err(|_| PendingException)?;
        let value_key = alloc_string(tc, "value")?;
        if descriptor
            .has_own_property(tc, value_key.into())
            .ok_or(PendingException)?
        {
            let value = descriptor
                .get(tc, value_key.into())
                .ok_or(PendingException)?;
            return Ok(match v8::Local::<v8::String>::try_from(value) {
                Ok(text) => OwnPropKind::DataString(text),
                Err(_) => OwnPropKind::NonStringData,
            });
        }
        if let Some(expected) = native_stack_getter.filter(|_| obj.is_native_error()) {
            let get_key = alloc_string(tc, "get")?;
            if descriptor
                .has_own_property(tc, get_key.into())
                .ok_or(PendingException)?
            {
                let get = descriptor.get(tc, get_key.into()).ok_or(PendingException)?;
                if get.strict_equals(expected.into()) {
                    return Ok(OwnPropKind::NativeErrorStackGetter);
                }
            }
        }
        Ok(OwnPropKind::AccessorOrExotic)
    })();
    if tc.has_terminated() {
        tc.rethrow();
        return Err(PendingException);
    }
    Ok(inspected.unwrap_or(OwnPropKind::AccessorOrExotic))
}

fn error_property<'s>(
    s: &mut v8::PinScope<'s, '_>,
    error: v8::Local<'s, v8::Object>,
    name: &str,
    native_stack_getter: Option<v8::Local<'s, v8::Function>>,
) -> JsResult<OwnPropKind<'s>> {
    let key = alloc_string(s, name)?;
    let mut current = error;
    for hop in 0..MAX_CONSOLE_PROTO_HOPS {
        let getter = if hop == 0 { native_stack_getter } else { None };
        match inspect_own_prop(s, current, key, getter)? {
            OwnPropKind::Absent => {
                let proto = current.get_prototype(s).ok_or(PendingException)?;
                let Ok(object) = v8::Local::<v8::Object>::try_from(proto) else {
                    break;
                };
                current = object;
            }
            kind => return Ok(kind),
        }
    }
    Ok(OwnPropKind::Absent)
}

fn error_data_string<'s>(
    s: &mut v8::PinScope<'s, '_>,
    error: v8::Local<'s, v8::Object>,
    name: &str,
) -> JsResult<Option<v8::Local<'s, v8::String>>> {
    Ok(match error_property(s, error, name, None)? {
        OwnPropKind::DataString(text) => Some(text),
        _ => None,
    })
}

fn push_native_stack(
    s: &mut v8::PinScope<'_, '_>,
    line: &mut String,
    trace: v8::Local<'_, v8::StackTrace>,
) {
    for i in 0..trace.get_frame_count().min(MAX_CONSOLE_STACK_FRAMES) {
        if line.len() >= MAX_CONSOLE_LINE_BYTES {
            break;
        }
        let Some(frame) = trace.get_frame(s, i) else {
            break;
        };
        push_console_truncated(line, "\n    at ");
        let function = frame.get_function_name(s).filter(|name| name.length() != 0);
        if let Some(function) = function {
            push_console_js_string(s, line, function);
            push_console_truncated(line, " (");
        }
        match frame
            .get_script_name_or_source_url(s)
            .filter(|name| name.length() != 0)
        {
            Some(name) => push_console_js_string(s, line, name),
            None => push_console_truncated(
                line,
                if frame.is_eval() {
                    "<eval>"
                } else {
                    "<anonymous>"
                },
            ),
        }
        push_console_truncated(
            line,
            &format!(":{}:{}", frame.get_line_number(), frame.get_column()),
        );
        if function.is_some() {
            push_console_truncated(line, ")");
        }
    }
}

fn push_console_js_string(
    s: &mut v8::PinScope<'_, '_>,
    line: &mut String,
    text: v8::Local<'_, v8::String>,
) {
    let remaining = MAX_CONSOLE_LINE_BYTES.saturating_sub(line.len());
    if remaining > 0 {
        let text = read_bounded_utf8(s, text, remaining);
        line.push_str(&text);
    }
}

pub(crate) fn format_console_line<'s>(
    s: &mut v8::PinScope<'s, '_>,
    values: &[v8::Local<'s, v8::Value>],
    native_stack_getter: Option<v8::Local<'s, v8::Function>>,
) -> JsResult<String> {
    let mut line = String::with_capacity(256);
    for &value in values.iter().take(32) {
        if line.len() >= MAX_CONSOLE_LINE_BYTES {
            break;
        }
        if !line.is_empty() {
            push_console_truncated(&mut line, " ");
        }
        if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
            push_console_js_string(s, &mut line, text);
        } else if let Ok(number) = v8::Local::<v8::Number>::try_from(value) {
            push_console_truncated(&mut line, &number.value().to_string());
        } else if let Ok(flag) = v8::Local::<v8::Boolean>::try_from(value) {
            push_console_truncated(&mut line, if flag.is_true() { "true" } else { "false" });
        } else if !value.is_proxy() && value.is_native_error() {
            let error = v8::Local::<v8::Object>::try_from(value).map_err(|_| PendingException)?;
            let name = error_data_string(s, error, "name")?.filter(|name| name.length() != 0);
            let message = error_data_string(s, error, "message")?;
            let stack = error_property(s, error, "stack", native_stack_getter)?;
            // Calling even the genuine getter can execute Error.prepareStackTrace or
            // look up/coerce a hostile name. Use V8's captured frames without formatting .stack.
            let trace = if matches!(stack, OwnPropKind::NativeErrorStackGetter) {
                v8::Exception::get_stack_trace(s, value)
                    .filter(|trace| trace.get_frame_count() != 0)
            } else {
                None
            };
            let stack = match stack {
                OwnPropKind::DataString(text) if text.length() != 0 => Some(text),
                _ => None,
            };
            if message.is_none() && stack.is_none() && trace.is_none() {
                push_console_truncated(&mut line, "<exception>");
                continue;
            }
            match name {
                Some(name) => push_console_js_string(s, &mut line, name),
                None => push_console_truncated(&mut line, "Error"),
            }
            if let Some(message) = message.filter(|message| message.length() != 0) {
                push_console_truncated(&mut line, ": ");
                push_console_js_string(s, &mut line, message);
            }
            if let Some(stack) = stack {
                push_console_truncated(&mut line, "\n");
                push_console_js_string(s, &mut line, stack);
            } else if let Some(trace) = trace {
                push_native_stack(s, &mut line, trace);
            }
        } else {
            let placeholder = if value.is_proxy() {
                "<object>"
            } else if value.is_undefined() {
                "<undefined>"
            } else if value.is_null() {
                "<null>"
            } else if value.is_array() {
                "<array>"
            } else if value.is_function() {
                "<function>"
            } else if value.is_symbol() {
                "<symbol>"
            } else if value.is_big_int() {
                "<bigint>"
            } else {
                "<object>"
            };
            push_console_truncated(&mut line, placeholder);
        }
    }
    Ok(line)
}

#[cfg(test)]
mod tests;
