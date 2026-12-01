//! Owner-thread roots and registrations; workers receive only owned service requests.
use crate::runtime_capabilities::ResolvedCapabilities;
use crate::session::ResourceCounts;
use crate::{
    assets::{AssetError, AssetProvider, AssetSource, Delivery, MAX_SAFE_ID},
    package::Package,
    shell::Shell,
};
use host_services::Completion;
use rquickjs::{
    Array, Ctx, Exception, Function, IntoJs, Object, Persistent, TypedArray, Value,
    function::{Func, Opt, Rest},
    object::Property,
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, HashMap, VecDeque, hash_map::Entry},
    fmt::Write,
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
pub(crate) use coordinator::{StopStage, WorkPhase};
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
    pub callback: Persistent<Function<'static>>,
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
    callback: Persistent<Function<'static>>,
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
    error_stack_getter: RefCell<Option<Persistent<Function<'static>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Work {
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
    pub(crate) fn install_region_frame_api<'js>(
        self: &Rc<Self>,
        api: &Object<'js>,
        host: HostHandle,
    ) -> rquickjs::Result<()> {
        let weak = Rc::downgrade(self);
        api.set(
            "requestAnimationFrame",
            Func::from(move |ctx: Ctx<'js>, callback: Function<'js>| {
                owner(&weak, &ctx)?.register_frame(&ctx, callback, Some(host.clone()))
            }),
        )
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
    fn asset_error(&self, ctx: &Ctx<'_>, error: AssetError) -> rquickjs::Error {
        match error {
            AssetError::Type(message) => Exception::throw_type(ctx, &message),
            AssetError::Range(message) => Exception::throw_range(ctx, &message),
            AssetError::Contract(failure) => {
                match service_error(ctx, failure.code, &failure.message) {
                    Ok(error) => ctx.throw(error.into_value()),
                    Err(error) => error,
                }
            }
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

    fn require_creation(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        if !self.can_create_work() {
            return Err(Exception::throw_type(
                ctx,
                "host work is unavailable during preflight or disposal",
            ));
        }
        Ok(())
    }
    fn id(&self, ctx: &Ctx<'_>) -> rquickjs::Result<u64> {
        self.provider
            .registration_id()
            .ok_or_else(|| Exception::throw_range(ctx, "host registration identifiers exhausted"))
    }

    pub(crate) fn install<'js>(self: &Rc<Self>, ctx: &Ctx<'js>) -> rquickjs::Result<()> {
        if self.error_stack_getter.borrow().is_none() {
            *self.error_stack_getter.borrow_mut() = capture_native_error_stack_getter(ctx);
        }
        let console = Object::new(ctx.clone())?;
        for level in ["log", "info", "warn", "error", "debug"] {
            let weak = Rc::downgrade(self);
            console.set(
                level,
                Func::from(
                    move |ctx: Ctx<'js>, values: Rest<Value<'js>>| -> rquickjs::Result<()> {
                        let getter = weak
                            .upgrade()
                            .and_then(|work| work.error_stack_getter(&ctx));
                        let line = format_console_line(&ctx, &values.0, getter.as_ref())?;
                        eprintln!("js[{level}]: {line}");
                        Ok(())
                    },
                ),
            )?;
        }
        ctx.globals().set("console", console)?;
        let weak = Rc::downgrade(self);
        ctx.globals().set("setTimeout", Func::from(move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| {
            let owner = owner(&weak, &ctx)?;
            let delay = validate_timer_delay(&ctx, delay.0)?;
            owner.register_timer(&ctx, callback, Duration::from_secs_f64(delay / 1000.0), None)
        }))?;
        let weak = Rc::downgrade(self);
        ctx.globals().set("setInterval", Func::from(move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| {
            let owner = owner(&weak, &ctx)?;
            let delay = validate_timer_delay(&ctx, delay.0)?;
            let period = Duration::from_secs_f64(delay.max(1.0) / 1000.0);
            owner.register_timer(&ctx, callback, period, Some(period))
        }))?;
        let weak = Rc::downgrade(self);
        js_runtime::set_abort_timeout_scheduler(ctx, move |ctx, callback, delay_ms| {
            let owner = owner(&weak, ctx)?;
            owner.register_timer(ctx, callback, Duration::from_secs_f64(delay_ms / 1000.0), None)?;
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        ctx.globals().set(
            "requestAnimationFrame",
            Func::from(move |ctx: Ctx<'js>, callback: Function<'js>| {
                owner(&weak, &ctx)?.register_frame(&ctx, callback, None)
            }),
        )?;
        for name in ["clearTimeout", "clearInterval"] {
            let weak = Rc::downgrade(self);
            ctx.globals().set(
                name,
                Func::from(move |ctx: Ctx<'js>, value: Opt<Value<'js>>| {
                    let owner = owner(&weak, &ctx)?;
                    let Some(value) = value.0.filter(|v| !v.is_undefined() && !v.is_null()) else {
                        return Ok::<(), rquickjs::Error>(());
                    };
                    let number: f64 = rquickjs::FromJs::from_js(&ctx, value)?;
                    let id = registration_id(&ctx, number)?;
                    owner.cancel_registration(id, false);
                    Ok::<(), rquickjs::Error>(())
                }),
            )?;
        }
        let weak = Rc::downgrade(self);
        ctx.globals().set(
            "cancelAnimationFrame",
            Func::from(move |ctx: Ctx<'js>, value: f64| {
                let id = registration_id(&ctx, value)?;
                owner(&weak, &ctx)?.cancel_registration(id, true);
                Ok::<(), rquickjs::Error>(())
            }),
        )?;
        let services = Object::new(ctx.clone())?;
        let weak = Rc::downgrade(self);
        services.set(
            "readTextAsset",
            Func::from(move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let owner = owner(&weak, &ctx)?;
                owner
                    .provider
                    .validate_arguments(
                        args.0.len(),
                        args.0.first().is_some_and(|value| value.is_string()),
                    )
                    .map_err(|error| owner.asset_error(&ctx, error))?;
                let value = args
                    .0
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| Value::new_undefined(ctx.clone()));
                let path: String = rquickjs::FromJs::from_js(&ctx, value)?;
                owner.read_asset(&ctx, path)
            }),
        )?;
        let weak = Rc::downgrade(self);
        services.set(
            "registerImageAsset",
            Func::from(
                move |ctx: Ctx<'js>, path: Opt<Value<'js>>, extra: Opt<Value<'js>>| {
                    let owner = owner(&weak, &ctx)?;
                    owner.require_creation(&ctx)?;
                    let (Some(path), None) = (path.0, extra.0) else {
                        return Err(Exception::throw_type(
                            &ctx,
                            "registerImageAsset requires exactly one string path",
                        ));
                    };
                    let path: String = rquickjs::FromJs::from_js(&ctx, path)?;
                    let bytes = owner
                        .provider
                        .image_asset(&path)
                        .map_err(|error| owner.asset_error(&ctx, error))?;
                    owner.lease_encoded_image(&ctx, ImagePool::Package, bytes)
                },
            ),
        )?;
        let weak = Rc::downgrade(self);
        services.set(
            "registerImageBytes",
            Func::from(
                move |ctx: Ctx<'js>, bytes: Opt<Value<'js>>, extra: Opt<Value<'js>>| {
                    let owner = owner(&weak, &ctx)?;
                    owner.require_creation(&ctx)?;
                    let (Some(bytes), None) = (bytes.0, extra.0) else {
                        return Err(Exception::throw_type(
                            &ctx,
                            "registerImageBytes requires exactly one Uint8Array",
                        ));
                    };
                    owner.direct_image_handle(&ctx, bytes)
                },
            ),
        )?;
        let weak = Rc::downgrade(self);
        services.set(
            "registerImagePixels",
            Func::from(
                move |ctx: Ctx<'js>,
                      bytes: Opt<Value<'js>>,
                      width: Opt<Value<'js>>,
                      height: Opt<Value<'js>>,
                      options: Opt<Value<'js>>,
                      extra: Opt<Value<'js>>| {
                    let owner = owner(&weak, &ctx)?;
                    owner.require_creation(&ctx)?;
                    let (Some(bytes), Some(width), Some(height), None) =
                        (bytes.0, width.0, height.0, extra.0)
                    else {
                        return Err(Exception::throw_type(
                            &ctx,
                            "registerImagePixels requires a Uint8Array, width, height, and optional options",
                        ));
                    };
                    let width = raw_image_dimension(&ctx, &width)?;
                    let height = raw_image_dimension(&ctx, &height)?;
                    let len = ImageBlobs::raw_rgba_len(width, height).ok_or_else(|| {
                        Exception::throw_range(&ctx, "image dimensions must be between 1 and 8192")
                    })?;
                    // Options can run JS getters. Read them before taking a view of the buffer
                    // or checking the remaining budget.
                    let premultiplied = raw_image_premultiplied(&ctx, options.0)?;
                    let pixels = owner.direct_image_bytes(&ctx, bytes, Some(len))?;
                    owner.lease_raw_rgba_image(
                        &ctx,
                        ImagePool::Direct,
                        width,
                        height,
                        pixels,
                        premultiplied,
                    )
                },
            ),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "getResolvedCapabilities",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                owner(&weak, &ctx)?.capability_snapshot(&ctx)
            })),
        )?;
        self.install_clipboard(&services)?;
        self.install_fonts(&services)?;
        self.install_node_capture(&services)?;
        self.install_fs(&services)?;
        self.install_invocations(&services)?;
        self.install_locale(&services)?;
        self.install_network(&services)?;
        self.install_sqlite(&services)?;
        self.install_workers(&services)?;
        self.install_external(&services)?;
        ctx.globals().set("__zguiServices", services)?;
        Ok(())
    }

    fn capability_snapshot<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        let paths = |paths: &[String]| -> rquickjs::Result<Array<'js>> {
            let array = Array::new(ctx.clone())?;
            for (index, path) in paths.iter().enumerate() {
                let index = u32::try_from(index)
                    .map_err(|_| Exception::throw_range(ctx, "too many capability paths"))?;
                array
                    .as_object()
                    .prop(index, data_property(path.as_str()))?;
            }
            Ok(array)
        };
        let snapshot = Object::new(ctx.clone())?;
        let named_paths =
            |paths: &BTreeMap<String, Option<String>>| -> rquickjs::Result<Object<'js>> {
                let named = Object::new(ctx.clone())?;
                named.set_prototype(None)?;
                for (name, path) in paths {
                    named.prop(
                        name.as_str(),
                        data_property(path_value(ctx, path.as_deref())?),
                    )?;
                }
                Ok(named)
            };
        snapshot.prop(
            "imagePrefixes",
            data_property(paths(self.resolved.image_prefixes())?),
        )?;
        snapshot.prop(
            "namedImagePrefixes",
            data_property(named_paths(self.resolved.named_image_prefixes())?),
        )?;
        snapshot.prop(
            "unixSockets",
            data_property(paths(self.resolved.unix_sockets())?),
        )?;
        snapshot.prop(
            "namedSockets",
            data_property(named_paths(self.resolved.named_sockets())?),
        )?;
        Ok(snapshot)
    }

    fn reserve_callback_id(&self, ctx: &Ctx<'_>) -> rquickjs::Result<u64> {
        self.require_creation(ctx)?;
        let registrations = self.registrations.borrow();
        let ready = self.ready.borrow();
        let distinct_ready = ready
            .iter()
            .filter(|call| !registrations.contains_key(&call.id))
            .count();
        if registrations.len() + distinct_ready >= MAX_CALLBACKS {
            return Err(Exception::throw_range(
                ctx,
                "native scheduled callback limit reached",
            ));
        }
        drop(ready);
        drop(registrations);
        self.id(ctx)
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

    fn register_timer<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        callback: Function<'js>,
        delay: Duration,
        repeat: Option<Duration>,
    ) -> rquickjs::Result<f64> {
        let id = self.reserve_callback_id(ctx)?;
        let timer = self.schedule_native_timer(id, delay).ok_or_else(|| {
            Exception::throw_reference(ctx, "application timer scheduler is unavailable")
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
                callback: Persistent::save(ctx, callback),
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

    fn register_frame<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        callback: Function<'js>,
        explicit_host: Option<HostHandle>,
    ) -> rquickjs::Result<f64> {
        let id = self.reserve_callback_id(ctx)?;
        let (host, pinned) = match explicit_host {
            Some(host) if self.has_frame_host(&host) => (host, true),
            _ => {
                let fallback = self.pick_frame_host().ok_or_else(|| {
                    Exception::throw_reference(
                        ctx,
                        "requestAnimationFrame requires an open surface",
                    )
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
                callback: Persistent::save(ctx, callback),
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

    fn read_asset<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        path: String,
    ) -> rquickjs::Result<Object<'js>> {
        self.provider
            .validate_request(
                &path,
                self.can_create_work(),
                self.asset_slots.borrow().len(),
            )
            .map_err(|error| self.asset_error(ctx, error))?;
        let id = self.id(ctx)?;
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
            self.admit_slot_request(ctx, spec, "asset request cancelled")?;
        match self.provider.submit(id, path, cancelled) {
            Ok(Some(error)) => {
                self.reject_slot_error(ctx, slot, error.code, &error.message)?;
            }
            Ok(None) => {
                self.asset_slots.borrow_mut().insert(id, slot);
            }
            Err(error) => {
                self.slots.drop_silently(slot, &self.images);
                return Err(self.asset_error(ctx, error));
            }
        }
        Ok(object)
    }

    fn direct_image_handle<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        value: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let bytes = self.direct_image_bytes(ctx, value, None)?;
        self.lease_encoded_image(ctx, ImagePool::Direct, bytes)
    }

    fn direct_image_bytes<'js>(
        &self,
        ctx: &Ctx<'js>,
        value: Value<'js>,
        expected_len: Option<usize>,
    ) -> rquickjs::Result<Arc<[u8]>> {
        let view = TypedArray::<u8>::from_value(value)
            .map_err(|_| Exception::throw_type(ctx, "image bytes must be a Uint8Array"))?;
        // Use the intrinsic view length: TypedArray::len reads a shadowable JS property.
        let raw = view.as_raw().ok_or_else(|| {
            Exception::throw_type(ctx, "image bytes view is detached or out of bounds")
        })?;
        match u32::try_from(raw.len()) {
            Ok(len) if (1..=MAX_DIRECT_IMAGE_BYTES).contains(&len) => {}
            _ => {
                return Err(Exception::throw_range(
                    ctx,
                    "image bytes must contain between 1 byte and 8 MiB",
                ));
            }
        }
        if expected_len.is_some_and(|expected| expected != raw.len()) {
            return Err(Exception::throw_range(
                ctx,
                "RGBA8 image bytes must contain exactly four bytes per pixel",
            ));
        }
        if !self.images.can_admit(ImagePool::Direct, raw.len()) {
            return Err(Exception::throw_range(
                ctx,
                "session direct image budget exceeded",
            ));
        }
        // SAFETY: the view keeps the backing buffer alive. Arc::from copies the
        // slice before any JS can run and mutate, resize, or detach the buffer.
        Ok(Arc::from(unsafe { raw.as_ref() }))
    }

    pub(crate) fn settle<'js>(
        &self,
        ctx: &Ctx<'js>,
        completion: Completion,
    ) -> rquickjs::Result<()> {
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
                self.resolve_slot_with(ctx, slot, |ctx| {
                    js_runtime::alloc_string(ctx, &text).map(rquickjs::String::into_value)
                })?;
                Ok(())
            }
            Err(error) => {
                self.reject_slot_error(ctx, slot, error.code, &error.message)?;
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_stop(&self) {
        let _ = self.stop(StopStage::Begin);
    }

    /// Account for service leases left by app cleanup before forcibly releasing them.
    pub(crate) fn finish_stop(&self) -> ResourceCounts {
        self.stop(StopStage::Finish).unwrap_or_default()
    }

    pub(crate) fn error_stack_getter<'js>(&self, ctx: &Ctx<'js>) -> Option<Function<'js>> {
        self.error_stack_getter
            .borrow()
            .as_ref()
            .and_then(|getter| getter.clone().restore(ctx).ok())
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        self.finish_stop();
    }
}

fn owner(weak: &Weak<Work>, ctx: &Ctx<'_>) -> rquickjs::Result<Rc<Work>> {
    weak.upgrade()
        .ok_or_else(|| Exception::throw_reference(ctx, "host work session is disposed"))
}
fn validate_timer_delay(ctx: &Ctx<'_>, delay: Option<f64>) -> rquickjs::Result<f64> {
    let delay = delay.unwrap_or(0.0);
    if !delay.is_finite() || !(0.0..=u32::MAX as f64).contains(&delay) {
        return Err(Exception::throw_range(
            ctx,
            "timeout delay must be finite nonnegative milliseconds within u32 range",
        ));
    }
    Ok(delay)
}
fn registration_id(ctx: &Ctx<'_>, value: f64) -> rquickjs::Result<u64> {
    if !value.is_finite() || value.fract() != 0.0 || !(1.0..=MAX_SAFE_ID as f64).contains(&value) {
        return Err(Exception::throw_range(
            ctx,
            "registration ID must be a positive safe integer",
        ));
    }
    Ok(value as u64)
}
fn path_value<'js>(ctx: &Ctx<'js>, path: Option<&str>) -> rquickjs::Result<Value<'js>> {
    match path {
        Some(path) => path.into_js(ctx),
        None => Ok(Value::new_null(ctx.clone())),
    }
}

pub(crate) fn service_error<'js>(
    ctx: &Ctx<'js>,
    code: &str,
    message: &str,
) -> rquickjs::Result<Object<'js>> {
    let error = Exception::from_message(ctx.clone(), message)?.into_object();
    error.prop("code", data_property(code))?;
    Ok(error)
}

// Define own data properties without invoking application-installed prototype setters.
fn data_property<T>(value: T) -> Property<T> {
    Property::from(value).writable().enumerable().configurable()
}

fn raw_image_dimension(ctx: &Ctx<'_>, value: &Value<'_>) -> rquickjs::Result<u32> {
    let number = value
        .as_number()
        .ok_or_else(|| Exception::throw_type(ctx, "image dimensions must be numbers"))?;
    if !(1.0..=f64::from(u32::MAX)).contains(&number) || number.fract() != 0.0 {
        return Err(Exception::throw_range(
            ctx,
            "image dimensions must be positive integers",
        ));
    }
    Ok(number as u32)
}

fn raw_image_premultiplied<'js>(
    ctx: &Ctx<'js>,
    options: Option<Value<'js>>,
) -> rquickjs::Result<bool> {
    let Some(value) = options.filter(|value| !value.is_undefined()) else {
        return Ok(false);
    };
    let object = value
        .as_object()
        .filter(|object| !object.is_array() && !object.is_function())
        .ok_or_else(|| {
            Exception::throw_type(ctx, "registerImagePixels options must be an object")
        })?;
    let flag: Value<'js> = object.get("premultiplied")?;
    if flag.is_undefined() {
        return Ok(false);
    }
    flag.as_bool().ok_or_else(|| {
        Exception::throw_type(
            ctx,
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

#[allow(unsafe_code)]
unsafe fn clear_js_exception(ctx_ptr: *mut rquickjs::qjs::JSContext) {
    // SAFETY: caller ensures `ctx_ptr` is the active single-threaded QuickJS context.
    if unsafe { rquickjs::qjs::JS_HasException(ctx_ptr) } {
        let exc = unsafe { rquickjs::qjs::JS_GetException(ctx_ptr) };
        unsafe { rquickjs::qjs::JS_FreeValue(ctx_ptr, exc) };
    }
}

#[allow(unsafe_code)]
fn capture_native_error_stack_getter(ctx: &Ctx<'_>) -> Option<Persistent<Function<'static>>> {
    let error_ctor: Object<'_> = ctx.globals().get("Error").ok()?;
    let error_proto: Object<'_> = error_ctor.get("prototype").ok()?;
    let ctx_ptr = ctx.as_raw().as_ptr();
    // SAFETY: `ctx_ptr` and `error_proto.as_raw()` belong to the active single-threaded QuickJS context,
    // and every `JSAtom`/`JSValue` returned by `JS_GetOwnProperty` is freed before returning.
    unsafe {
        let atom = rquickjs::qjs::JS_NewAtom(ctx_ptr, c"stack".as_ptr());
        if atom == rquickjs::qjs::JS_ATOM_NULL {
            clear_js_exception(ctx_ptr);
            return None;
        }
        let mut desc = std::mem::MaybeUninit::<rquickjs::qjs::JSPropertyDescriptor>::zeroed();
        let rc = rquickjs::qjs::JS_GetOwnProperty(
            ctx_ptr,
            desc.as_mut_ptr(),
            error_proto.as_raw(),
            atom,
        );
        rquickjs::qjs::JS_FreeAtom(ctx_ptr, atom);
        if rc <= 0 {
            if rc < 0 {
                clear_js_exception(ctx_ptr);
            }
            return None;
        }
        let desc = desc.assume_init();
        let is_getset =
            (desc.flags as u32 & rquickjs::qjs::JS_PROP_TMASK) == rquickjs::qjs::JS_PROP_GETSET;
        rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.value);
        rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.setter);
        if !is_getset {
            rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.getter);
            return None;
        }
        let getter = Value::from_raw(ctx.clone(), desc.getter).into_function()?;
        Some(Persistent::save(ctx, getter))
    }
}

enum OwnPropKind {
    DataString(String),
    NonStringData,
    Absent,
    NativeErrorStackGetter,
    AccessorOrExotic,
}

#[allow(unsafe_code)]
fn inspect_own_prop<'js>(
    ctx: &Ctx<'js>,
    obj: &Value<'js>,
    name: &std::ffi::CStr,
    native_stack_getter: Option<&Function<'js>>,
) -> OwnPropKind {
    let ctx_ptr = ctx.as_raw().as_ptr();
    // SAFETY: `ctx_ptr` and `obj.as_raw()` belong to the active single-threaded QuickJS context;
    // proxies are excluded before `JS_GetOwnProperty` and every descriptor handle is freed.
    unsafe {
        if !obj.is_object() || rquickjs::qjs::JS_IsProxy(obj.as_raw()) {
            return OwnPropKind::AccessorOrExotic;
        }
        let atom = rquickjs::qjs::JS_NewAtom(ctx_ptr, name.as_ptr());
        if atom == rquickjs::qjs::JS_ATOM_NULL {
            clear_js_exception(ctx_ptr);
            return OwnPropKind::AccessorOrExotic;
        }
        let mut desc = std::mem::MaybeUninit::<rquickjs::qjs::JSPropertyDescriptor>::zeroed();
        let rc = rquickjs::qjs::JS_GetOwnProperty(ctx_ptr, desc.as_mut_ptr(), obj.as_raw(), atom);
        rquickjs::qjs::JS_FreeAtom(ctx_ptr, atom);
        if rc == 0 {
            return OwnPropKind::Absent;
        }
        if rc < 0 {
            clear_js_exception(ctx_ptr);
            return OwnPropKind::AccessorOrExotic;
        }
        let desc = desc.assume_init();
        let kind_flags = desc.flags as u32 & rquickjs::qjs::JS_PROP_TMASK;
        if kind_flags == rquickjs::qjs::JS_PROP_NORMAL {
            rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.getter);
            rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.setter);
            let val = Value::from_raw(ctx.clone(), desc.value);
            return match val.as_string().and_then(|s| s.to_string().ok()) {
                Some(text) => OwnPropKind::DataString(text),
                None => OwnPropKind::NonStringData,
            };
        }
        let matches_native_stack = kind_flags == rquickjs::qjs::JS_PROP_GETSET
            && native_stack_getter.is_some_and(|getter| {
                rquickjs::qjs::JS_IsStrictEqual(ctx_ptr, desc.getter, getter.as_raw())
            });
        rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.value);
        rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.getter);
        rquickjs::qjs::JS_FreeValue(ctx_ptr, desc.setter);
        if matches_native_stack {
            OwnPropKind::NativeErrorStackGetter
        } else {
            OwnPropKind::AccessorOrExotic
        }
    }
}

fn error_proto_data_string<'js>(
    ctx: &Ctx<'js>,
    error: &Value<'js>,
    name: &std::ffi::CStr,
) -> Option<String> {
    if !error.is_error() {
        return None;
    }
    let mut current = error.clone();
    for _ in 0..MAX_CONSOLE_PROTO_HOPS {
        match inspect_own_prop(ctx, &current, name, None) {
            OwnPropKind::DataString(text) => return Some(text),
            OwnPropKind::NonStringData
            | OwnPropKind::NativeErrorStackGetter
            | OwnPropKind::AccessorOrExotic => return None,
            OwnPropKind::Absent => {
                let proto = current.as_object().and_then(|obj| obj.get_prototype())?;
                current = proto.into_value();
            }
        }
    }
    None
}

#[allow(unsafe_code)]
fn error_stack_string<'js>(
    ctx: &Ctx<'js>,
    error: &Value<'js>,
    native_stack_getter: Option<&Function<'js>>,
) -> Option<String> {
    if !error.is_error() {
        return None;
    }
    let mut current = error.clone();
    for hop in 0..MAX_CONSOLE_PROTO_HOPS {
        let expected_getter = if hop == 0 { None } else { native_stack_getter };
        match inspect_own_prop(ctx, &current, c"stack", expected_getter) {
            OwnPropKind::DataString(text) => return Some(text),
            OwnPropKind::NativeErrorStackGetter => {
                let getter = native_stack_getter?;
                let stack_val: Value<'js> =
                    match getter.call((rquickjs::function::This(error.clone()),)) {
                        Ok(val) => val,
                        Err(_) => {
                            // SAFETY: active single-threaded QuickJS context.
                            unsafe { clear_js_exception(ctx.as_raw().as_ptr()) };
                            return None;
                        }
                    };
                return stack_val.as_string()?.to_string().ok();
            }
            OwnPropKind::NonStringData | OwnPropKind::AccessorOrExotic => return None,
            OwnPropKind::Absent => {
                let proto = current.as_object().and_then(|obj| obj.get_prototype())?;
                current = proto.into_value();
            }
        }
    }
    None
}

pub(crate) fn format_console_line<'js>(
    ctx: &Ctx<'js>,
    values: &[Value<'js>],
    native_stack_getter: Option<&Function<'js>>,
) -> rquickjs::Result<String> {
    let mut line = String::with_capacity(256);
    for value in values.iter().take(32) {
        if line.len() >= MAX_CONSOLE_LINE_BYTES {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        if let Some(string) = value.as_string() {
            let string = string.clone().to_cstring()?;
            push_console_truncated(&mut line, string.as_ref());
        } else if let Some(number) = value.as_number() {
            let mut formatted = String::new();
            let _ = write!(formatted, "{number}");
            push_console_truncated(&mut line, &formatted);
        } else if let Some(boolean) = value.as_bool() {
            push_console_truncated(&mut line, if boolean { "true" } else { "false" });
        } else if value.is_error() {
            let own_name = error_proto_data_string(ctx, value, c"name").filter(|s| !s.is_empty());
            let own_msg = error_proto_data_string(ctx, value, c"message");
            let own_stack =
                error_stack_string(ctx, value, native_stack_getter).filter(|s| !s.is_empty());
            if own_msg.is_some() || own_stack.is_some() {
                let label = own_name.as_deref().unwrap_or("Error");
                match (own_msg.as_deref(), own_stack.as_deref()) {
                    (Some(msg), Some(stk)) if !msg.is_empty() => {
                        push_console_truncated(&mut line, label);
                        push_console_truncated(&mut line, ": ");
                        push_console_truncated(&mut line, msg);
                        push_console_truncated(&mut line, "\n");
                        push_console_truncated(&mut line, stk);
                    }
                    (_, Some(stk)) => {
                        push_console_truncated(&mut line, label);
                        push_console_truncated(&mut line, "\n");
                        push_console_truncated(&mut line, stk);
                    }
                    (Some(msg), None) if !msg.is_empty() => {
                        push_console_truncated(&mut line, label);
                        push_console_truncated(&mut line, ": ");
                        push_console_truncated(&mut line, msg);
                    }
                    (Some(_), None) => {
                        push_console_truncated(&mut line, label);
                    }
                    (None, None) => unreachable!(),
                }
            } else {
                push_console_truncated(&mut line, "<exception>");
            }
        } else {
            let mut formatted = String::new();
            let _ = write!(formatted, "<{}>", value.type_of().as_str());
            push_console_truncated(&mut line, &formatted);
        }
    }
    Ok(line)
}

#[cfg(test)]
mod tests;
