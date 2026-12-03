//! Owner-thread native tree bridge. JavaScript sees branded objects, never native IDs.
//! A structural turn is one outermost JavaScript entry; pending removals expire at its end.
#![forbid(unsafe_code)]

pub mod dnd;
pub mod registry;
mod properties;
mod events;
mod dismiss;
mod focus;
mod geometry;
mod scroll;
mod canvas;

use std::{cell::{Cell, RefCell}, collections::{BTreeMap, HashMap, VecDeque}, fmt, marker::PhantomData, rc::{Rc, Weak}, sync::Arc};
use rquickjs::{class::Trace, function::{Func, Opt}, Class, Ctx, Exception, FromJs, JsLifetime, Object, Persistent, Value};
use registry::{BridgeError, Handle, LargeChildrenWarning, NodeRegistry, Snapshot};
use zgui::platform::BackgroundBlurMode;

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct NativeNode {
    #[qjs(skip_trace)]
    handle: Handle,
}

/// Bounded capacity for deferred native notifications awaiting a host flush.
pub const MAX_QUEUED_NOTIFICATIONS: usize = 256;

/// Host-selected failure policy, motion preference, and capability state for one session.
#[derive(Clone, Copy, Debug, Default)]
pub struct BridgeOptions {
    /// Preview rejects invalid style maps; live sessions retain their last valid map.
    pub strict_styles: bool,
    /// Suppresses shared SDK motion durations through ThemeProvider.
    pub reduced_motion: bool,
    /// Selected compositor background blur mode for eligible surfaces.
    pub background_blur_mode: BackgroundBlurMode,
    /// Holds mount-generated sheets until the session admits them.
    pub defer_stylesheet_install: bool,
}

/// A rejected application styling contribution; unrelated props remain applicable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StyleDiagnostic {
    pub code: &'static str,
    pub message: String,
}

/// Returned by [`UiBridge::has_queued_notifications`] after queue overflow retires the bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueOverflow;

impl fmt::Display for QueueOverflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nested native notification queue exhausted")
    }
}

impl std::error::Error for QueueOverflow {}

/// Outcome reported by a synchronous host dispatcher attempting immediate JS entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum DispatchOutcome {
    Executed,
    Faulted,
    Busy,
    Retired,
}

struct DeferredEvent {
    id: u64,
    snapshot: events::EventSnapshot,
}

enum QueuedNotification {
    Event(DeferredEvent),
    Geometry { id: u64, value: zgui::view::ObservedValue, scale: f32 },
}

enum DispatchPayload<'a> {
    LiveEvent {
        id: u64,
        snapshot: &'a mut Option<events::EventSnapshot>,
        grant: Option<zgui::view::GestureGrant>,
        apply: &'a mut dyn FnMut(events::DispatchControl),
    },
    QueuedEvent(DeferredEvent),
    Geometry {
        id: u64,
        slot: &'a mut Option<zgui::view::ObservedValue>,
        scale: f32,
    },
}

/// Callback handle handed to the host closure inside [`BridgeStep::run_turn`] or
/// [`UiBridge::flush_notification`].
#[must_use]
pub struct BridgeCallback<'a> {
    bridge: &'a UiBridge,
    payload: DispatchPayload<'a>,
}

impl<'a> BridgeCallback<'a> {
    /// Dispatches the notification into JavaScript inside the active structural turn.
    pub fn call<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<()> {
        match self.payload {
            DispatchPayload::LiveEvent { id, snapshot, grant, apply } => {
                let snapshot = snapshot.take().expect("live event snapshot consumed twice");
                self.bridge.invoke_snapshot(ctx, id, snapshot, grant, Some(apply))
            }
            DispatchPayload::QueuedEvent(event) => {
                self.bridge.invoke_snapshot(ctx, event.id, event.snapshot, None, None)
            }
            DispatchPayload::Geometry { id, slot, scale } => {
                let value = slot.take().expect("geometry observation consumed twice");
                self.bridge.invoke_geometry_inner(ctx, id, value, scale)
            }
        }
    }
}

impl fmt::Debug for BridgeCallback<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeCallback").finish_non_exhaustive()
    }
}

/// Pending synchronous native notification awaiting a host JS engine turn.
#[must_use]
pub struct BridgeStep<'a> {
    bridge: &'a UiBridge,
    payload: DispatchPayload<'a>,
}

impl fmt::Debug for BridgeStep<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeStep").finish_non_exhaustive()
    }
}

impl<'a> BridgeStep<'a> {
    /// Executes the notification inside an active bridge structural turn.
    pub fn run_turn<J, E>(
        self,
        mut js: J,
        enter: impl FnOnce(&mut J, BridgeCallback<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let bridge = self.bridge;
        let payload = self.payload;
        bridge.execute_turn(|| enter(&mut js, BridgeCallback { bridge, payload }))
    }
}

/// Borrowed proof of an active structural turn inside [`UiBridge::run_turn`].
pub struct BridgeTurn<'turn> {
    bridge: &'turn UiBridge,
    _marker: PhantomData<&'turn mut UiBridge>,
}

impl fmt::Debug for BridgeTurn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeTurn").finish_non_exhaustive()
    }
}

impl<'turn> BridgeTurn<'turn> {
    /// Exposes the native mount-region root wrapper within the active structural turn.
    pub fn root<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        self.bridge.root(ctx)
    }

    /// Drains one queued notification inside this active structural turn.
    /// Returns `Ok(false)` if the internal queue is empty or disposed.
    pub fn flush_notification<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<bool> {
        let item = self.bridge.pending.borrow_mut().pop_front();
        let Some(item) = item else {
            return Ok(false);
        };
        match item {
            QueuedNotification::Event(event) => {
                self.bridge.invoke_snapshot(ctx, event.id, event.snapshot, None, None)?;
            }
            QueuedNotification::Geometry { id, value, scale } => {
                self.bridge.invoke_geometry_inner(ctx, id, value, scale)?;
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Default)]
enum WakeTarget {
    #[default]
    None,
    Live {
        surface: zgui::platform::SurfaceId,
        waker: Arc<dyn zgui::platform::Waker>,
    },
}

type HostDispatcher = Rc<dyn Fn(BridgeStep<'_>) -> DispatchOutcome>;

/// Host integration port supplied to [`UiBridge::new`] controlling whether idle
/// notifications dispatch synchronously or queue for the host's next flush.
#[derive(Clone, Default)]
pub struct HostPort {
    wake: WakeTarget,
    dispatch: Option<HostDispatcher>,
}

impl fmt::Debug for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostPort")
            .field("synchronous", &self.dispatch.is_some())
            .finish_non_exhaustive()
    }
}

impl HostPort {
    /// Queues every notification internally until drained by [`UiBridge::flush_notification`]
    /// or [`BridgeTurn::flush_notification`].
    pub fn queued() -> Self {
        Self::default()
    }

    /// Attempts synchronous JS dispatch when idle using `enter`, and signals `waker`
    /// for `surface` whenever queued notifications or geometry watches need host work.
    pub fn live<T: 'static>(
        surface: zgui::platform::SurfaceId,
        waker: Arc<dyn zgui::platform::Waker>,
        owner: Weak<T>,
        enter: fn(&T, BridgeStep<'_>) -> DispatchOutcome,
    ) -> Self {
        Self {
            wake: WakeTarget::Live { surface, waker },
            dispatch: Some(Self::make_dispatcher(owner, enter)),
        }
    }

    /// Synchronous dispatch port without an OS waker, intended for unit harnesses.
    pub fn synchronous<T: 'static>(
        owner: Weak<T>,
        enter: fn(&T, BridgeStep<'_>) -> DispatchOutcome,
    ) -> Self {
        Self {
            wake: WakeTarget::None,
            dispatch: Some(Self::make_dispatcher(owner, enter)),
        }
    }

    fn make_dispatcher<T: 'static>(
        owner: Weak<T>,
        enter: fn(&T, BridgeStep<'_>) -> DispatchOutcome,
    ) -> Rc<dyn Fn(BridgeStep<'_>) -> DispatchOutcome> {
        Rc::new(move |step| {
            let Some(owner) = owner.upgrade() else {
                return DispatchOutcome::Retired;
            };
            enter(&owner, step)
        })
    }
}

struct TurnActiveGuard<'a>(&'a UiBridge);

impl<'a> TurnActiveGuard<'a> {
    fn enter(bridge: &'a UiBridge) -> Self {
        assert!(!bridge.active.replace(true), "nested bridge entry");
        Self(bridge)
    }
}

impl Drop for TurnActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.active.set(false);
    }
}

struct GestureGuard<'a> {
    bridge: &'a UiBridge,
    group: Option<Rc<BridgeGroup>>,
}

impl Drop for GestureGuard<'_> {
    fn drop(&mut self) {
        self.bridge.user_gesture_depth.set(self.bridge.user_gesture_depth.get().saturating_sub(1));
        if let Some(group) = &self.group {
            group.user_gesture_depth.set(group.user_gesture_depth.get().saturating_sub(1));
        }
    }
}

type GrantStackEntry = Option<(zgui::view::DocumentId, zgui::view::GestureGrant)>;

struct GrantScopeGuard<'a> {
    bridge: &'a UiBridge,
    group: Option<Rc<BridgeGroup>>,
}

impl<'a> GrantScopeGuard<'a> {
    fn enter(bridge: &'a UiBridge, entry: GrantStackEntry) -> Self {
        let group = bridge.group.borrow().upgrade();
        bridge.grant_stack.borrow_mut().push(entry.clone());
        if let Some(group) = &group {
            group.grant_stack.borrow_mut().push(entry);
        }
        Self { bridge, group }
    }
}

impl Drop for GrantScopeGuard<'_> {
    fn drop(&mut self) {
        self.bridge.grant_stack.borrow_mut().pop();
        if let Some(group) = &self.group {
            group.grant_stack.borrow_mut().pop();
        }
    }
}

fn take_grant_from_stack(
    stack: &[GrantStackEntry],
) -> Option<(zgui::view::DocumentId, zgui::platform::InputGrant)> {
    let (doc, grant) = stack.last()?.as_ref()?;
    let raw = grant.take()?;
    Some((
        *doc,
        zgui::platform::InputGrant::new(
            raw.seat_generation,
            zgui::platform::SurfaceId::new(raw.surface_raw),
            zgui::platform::InputSerial::new(raw.serial_raw),
        ),
    ))
}

/// The structural-turn boundary shared by every mount region in one JS engine.
///
/// The group owns its member bridges. Dispose and drop it before destroying the
/// engine, just as for a standalone [`UiBridge`].
#[derive(Default)]
pub struct BridgeGroup {
    bridges: RefCell<Vec<Rc<UiBridge>>>,
    cached_doms: RefCell<Vec<zgui::view::DomHandle>>,
    cached_live_bridges: Cell<usize>,
    doms_dirty: Cell<bool>,
    active: Cell<bool>,
    user_gesture_depth: Cell<u32>,
    grant_stack: RefCell<Vec<GrantStackEntry>>,
    large_children_warnings: Cell<bool>,
}

impl fmt::Debug for BridgeGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeGroup").finish_non_exhaustive()
    }
}

impl BridgeGroup {
    /// Creates an empty turn boundary, usable before the first mount region opens.
    pub fn new() -> Self { Self::default() }

    /// Enables a once-per-group diagnostic for large direct-child lists.
    pub fn with_large_children_warnings() -> Self {
        let group = Self::default();
        group.large_children_warnings.set(true);
        group
    }

    /// Returns the first settled warning and stops tracking it for this generation.
    pub fn take_large_children_warning(&self) -> Option<LargeChildrenWarning> {
        if !self.large_children_warnings.get() {
            return None;
        }
        let bridges = self.bridges.borrow();
        let warning = bridges.iter().find_map(|bridge| bridge.registry.borrow_mut().large_children_warning())?;
        self.large_children_warnings.set(false);
        for bridge in &*bridges {
            bridge.registry.borrow_mut().disable_large_children_warnings();
        }
        Some(warning)
    }

    /// Whether a user-initiated input event handler is currently executing in this group.
    pub fn in_user_gesture(&self) -> bool { self.user_gesture_depth.get() > 0 }

    /// Consumes the innermost unmasked physical gesture grant, if any live gesture handler is
    /// currently on top of the active dispatch stack.
    #[must_use]
    pub fn take_active_gesture_grant(
        &self,
    ) -> Option<(zgui::view::DocumentId, zgui::platform::InputGrant)> {
        take_grant_from_stack(&self.grant_stack.borrow())
    }

    /// Joins a live standalone bridge to this group's turns.
    ///
    /// # Panics
    ///
    /// Membership may change only between turns. The bridge must not already
    /// belong to a live group, be in a standalone turn, or have been disposed.
    /// When large-child diagnostics are enabled, join before creating nodes.
    pub fn add(self: &Rc<Self>, bridge: &Rc<UiBridge>) {
        self.add_inner(bridge, false);
    }

    /// Joins a lock region to the turn boundary without collecting dev diagnostics.
    ///
    /// The membership requirements of [`Self::add`] apply.
    pub fn add_lock_surface(self: &Rc<Self>, bridge: &Rc<UiBridge>) {
        self.add_inner(bridge, true);
    }

    fn add_inner(self: &Rc<Self>, bridge: &Rc<UiBridge>, lock_surface: bool) {
        let mut bridges = self.bridges.borrow_mut();
        assert!(!bridge.active.get() && !bridge.disposed.get(), "bridge must be live and idle");
        assert!(bridge.group.borrow().upgrade().is_none(), "bridge already belongs to a group");
        if self.large_children_warnings.get() && !lock_surface {
            bridge.registry.borrow_mut().enable_large_children_warnings();
        }
        bridges.push(bridge.clone());
        *bridge.group.borrow_mut() = Rc::downgrade(self);
        self.doms_dirty.set(true);
    }

    /// Removes a member without disposing it. Only call between turns.
    ///
    /// # Panics
    ///
    /// Panics if this group is running a turn.
    pub fn remove(&self, bridge: &UiBridge) {
        let mut bridges = self.bridges.borrow_mut();
        if let Some(index) = bridges.iter().position(|member| std::ptr::eq(member.as_ref(), bridge)) {
            *bridge.group.borrow_mut() = Weak::new();
            bridge.registry.borrow_mut().disable_large_children_warnings();
            bridges.remove(index);
            self.doms_dirty.set(true);
        }
    }

    /// Enters one JS turn with every member region active, even when the group is empty.
    ///
    /// # Errors
    ///
    /// Propagates `action`'s error after disposing every member bridge. Successful
    /// turns finalize pending detachments in all member regions.
    ///
    /// # Panics
    ///
    /// Panics on nested turn entry.
    pub fn run<J, T, E>(&self, mut js: J, action: impl FnOnce(&mut J) -> Result<T, E>) -> Result<T, E> {
        self.execute_turn(|| action(&mut js))
    }

    /// Prevents new tree resources from being allocated in any current member.
    pub fn begin_stop(&self) {
        for bridge in &*self.bridges.borrow() { bridge.begin_stop(); }
    }

    /// Revokes all current regions and releases their persistent JavaScript roots.
    pub fn dispose(&self) {
        self.grant_stack.borrow_mut().clear();
        self.doms_dirty.set(true);
        if let Ok(mut doms) = self.cached_doms.try_borrow_mut() {
            doms.clear();
            self.cached_live_bridges.set(0);
        }
        for bridge in &*self.bridges.borrow() { bridge.dispose(); }
    }

    fn execute_turn<T, E>(&self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let bridges = self.bridges.borrow();
        assert!(!self.active.replace(true), "nested bridge group entry");
        let mut guard = GroupActiveGuard { active: &self.active, entered: &[] };
        let mut live_bridges = 0usize;
        for (index, bridge) in bridges.iter().enumerate() {
            assert!(!bridge.active.replace(true), "nested bridge entry");
            guard.entered = &bridges[..=index];
            if !bridge.disposed.get() {
                bridge.registry.borrow_mut().begin_turn();
                live_bridges += 1;
            }
        }
        if self.doms_dirty.get() || live_bridges != self.cached_live_bridges.get() {
            let mut doms = self.cached_doms.borrow_mut();
            doms.clear();
            for bridge in bridges.iter().filter(|bridge| !bridge.disposed.get()) {
                let dom = bridge.registry.borrow().dom_handle();
                if !doms.iter().any(|seen| seen.ptr_eq(&dom)) {
                    doms.push(dom);
                }
            }
            self.cached_live_bridges.set(live_bridges);
            self.doms_dirty.set(false);
        }
        let result = {
            let doms = self.cached_doms.borrow();
            batch_doms(&doms, || {
                let result = action();
                if result.is_err() || bridges.iter().any(|bridge| bridge.overflowed.get()) {
                    self.dispose();
                } else {
                    for bridge in bridges.iter().filter(|bridge| !bridge.disposed.get()) {
                        bridge.finish_turn();
                    }
                }
                result
            })
        };
        if self.doms_dirty.get() {
            self.cached_doms.borrow_mut().clear();
            self.cached_live_bridges.set(0);
        }
        result
    }
}

fn batch_doms<R>(doms: &[zgui::view::DomHandle], body: impl FnOnce() -> R) -> R {
    if let Some((first, rest)) = doms.split_first() {
        first.batch_writes(|| batch_doms(rest, body))
    } else {
        body()
    }
}

impl Drop for BridgeGroup {
    fn drop(&mut self) { self.dispose(); }
}

struct GroupActiveGuard<'a> {
    active: &'a Cell<bool>,
    entered: &'a [Rc<UiBridge>],
}

impl Drop for GroupActiveGuard<'_> {
    fn drop(&mut self) {
        for bridge in self.entered { bridge.active.set(false); }
        self.active.set(false);
    }
}

type EventDispatcher = Rc<events::Dispatcher>;
type GeometryDispatcher = Rc<geometry::Dispatcher>;
#[derive(Clone, Copy)]
enum BlurSubscriptionKind {
    Supported,
    Mode,
}

const MAX_COMPILED_TEMPLATES: usize = 4096;
const MAX_TEMPLATE_NODES: usize = 1024;
const MAX_TEMPLATE_PROPS_PER_NODE: usize = 64;

enum CompiledProp {
    Mutation(properties::Mutation),
    InvalidStyle(StyleDiagnostic),
}

struct CompiledTemplate {
    nodes: Vec<registry::TemplateNodeSpec>,
    props: Vec<(usize, CompiledProp)>,
    exposed: Vec<usize>,
}

type BlurSubscribers = RefCell<BTreeMap<u64, Persistent<rquickjs::Function<'static>>>>;

/// Dispose and drop this before destroying its JS engine. For locals, declare
/// the engine first; for struct fields, place this bridge before the engine.
/// Installed callbacks hold only weak references, so the context cannot own its own roots.
pub struct UiBridge {
    registry: RefCell<NodeRegistry>,
    host: zgui::view::HostHandle,
    port: HostPort,
    wrappers: RefCell<HashMap<u64, Persistent<Object<'static>>>>,
    properties: RefCell<properties::Properties>,
    templates: RefCell<Vec<Rc<CompiledTemplate>>>,
    options: BridgeOptions,
    reduced_motion: Cell<bool>,
    reduced_motion_subscribers: RefCell<HashMap<u64, Persistent<rquickjs::Function<'static>>>>,
    next_reduced_motion_id: Cell<u64>,
    background_blur_mode: Cell<BackgroundBlurMode>,
    blur_support_subscribers: BlurSubscribers,
    blur_mode_subscribers: BlurSubscribers,
    next_background_blur_id: Cell<u64>,
    caps_lock: Cell<bool>,
    caps_lock_subscribers: RefCell<HashMap<u64, Persistent<rquickjs::Function<'static>>>>,
    next_caps_lock_id: Cell<u64>,
    style_diagnostics: RefCell<Vec<StyleDiagnostic>>,
    stylesheets: RefCell<Vec<(String, String)>>,
    stylesheet_install_deferred: Cell<bool>,
    events: RefCell<events::Events>,
    dnd: RefCell<dnd::DndListeners>,
    event_dispatcher: EventDispatcher,
    event_invoker: RefCell<Option<Persistent<rquickjs::Function<'static>>>>,
    geometry: RefCell<geometry::Geometry>,
    geometry_dispatcher: GeometryDispatcher,
    focus_traps: RefCell<focus::FocusTraps>,
    dismissals: RefCell<dismiss::Dismissals>,
    scroll_locks: RefCell<scroll::ScrollLocks>,
    canvas_scenes: RefCell<canvas::CanvasScenes>,
    pending: RefCell<VecDeque<QueuedNotification>>,
    wakes: Cell<usize>,
    overflowed: Cell<bool>,
    group: RefCell<Weak<BridgeGroup>>,
    active: Cell<bool>,
    user_gesture_depth: Cell<u32>,
    grant_stack: RefCell<Vec<GrantStackEntry>>,
    stopping: Cell<bool>,
    disposed: Cell<bool>,
}

impl UiBridge {
    /// Uses the host for this registry's native document and binds internal dispatchers
    /// to `port`. Editable values always go through its editing API, never reconciled text.
    pub fn new(registry: NodeRegistry, host: zgui::view::HostHandle, port: HostPort) -> Rc<Self> {
        Self::new_with_options(registry, host, port, BridgeOptions::default())
    }

    pub fn new_with_options(registry: NodeRegistry, host: zgui::view::HostHandle, port: HostPort, options: BridgeOptions) -> Rc<Self> {
        let dom = registry.dom_handle();
        let root_native = registry.native(registry.root()).expect("the session root is a live native node");
        let limit = registry.node_limit();
        let events = RefCell::new(events::Events::new(dom.clone()));
        let geometry = RefCell::new(geometry::Geometry::new(dom.clone(), root_native, host.clone(), limit.saturating_mul(4)));
        let focus_traps = RefCell::new(focus::FocusTraps::new(limit));
        let dismissals = RefCell::new(dismiss::Dismissals::new(dom.clone(), root_native, limit));
        let canvas_scenes = RefCell::new(canvas::CanvasScenes::new(dom.clone()));
        let scroll_locks = RefCell::new(scroll::ScrollLocks::new(dom, root_native, host.clone(), limit));
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let event_weak = weak.clone();
            let event_dispatcher: EventDispatcher = Rc::new(move |id, event| {
                if let Some(bridge) = event_weak.upgrade() {
                    bridge.dispatch_event(id, event);
                }
            });
            let geometry_weak = weak.clone();
            let geometry_dispatcher: GeometryDispatcher = Rc::new(move |id, value, scale| {
                if let Some(bridge) = geometry_weak.upgrade() {
                    bridge.dispatch_geometry(id, value, scale);
                }
            });
            Self {
                registry: RefCell::new(registry),
                host,
                port,
                wrappers: RefCell::new(HashMap::new()),
                properties: RefCell::new(properties::Properties::default()),
                templates: RefCell::new(Vec::new()),
                options,
                reduced_motion: Cell::new(options.reduced_motion),
                reduced_motion_subscribers: RefCell::new(HashMap::new()),
                next_reduced_motion_id: Cell::new(1),
                background_blur_mode: Cell::new(options.background_blur_mode),
                blur_support_subscribers: BlurSubscribers::default(),
                blur_mode_subscribers: BlurSubscribers::default(),
                next_background_blur_id: Cell::new(1),
                caps_lock: Cell::new(false),
                caps_lock_subscribers: RefCell::new(HashMap::new()),
                next_caps_lock_id: Cell::new(1),
                style_diagnostics: RefCell::new(Vec::new()),
                stylesheets: RefCell::new(Vec::new()),
                stylesheet_install_deferred: Cell::new(options.defer_stylesheet_install),
                events,
                dnd: RefCell::new(dnd::DndListeners::default()),
                event_dispatcher,
                event_invoker: RefCell::new(None),
                geometry,
                geometry_dispatcher,
                focus_traps,
                dismissals,
                scroll_locks,
                canvas_scenes,
                pending: RefCell::new(VecDeque::new()),
                wakes: Cell::new(0),
                overflowed: Cell::new(false),
                group: RefCell::new(Weak::new()),
                active: Cell::new(false),
                user_gesture_depth: Cell::new(0),
                grant_stack: RefCell::new(Vec::new()),
                stopping: Cell::new(false),
                disposed: Cell::new(false),
            }
        })
    }

    /// Drains styling diagnostics for the host's structured diagnostic stream.
    pub fn take_style_diagnostics(&self) -> Vec<StyleDiagnostic> {
        std::mem::take(&mut *self.style_diagnostics.borrow_mut())
    }

    /// Returns mount-generated stylesheet candidates for validation outside the JS entry.
    pub fn stylesheet_candidates(&self) -> Vec<(String, String)> {
        self.stylesheets.borrow().iter().map(|(name, css)| (name.clone(), css.clone())).collect()
    }

    /// Installs all admitted mount-generated sheets and enables ordinary queued updates.
    pub fn arm_stylesheets(&self) {
        if !self.stylesheet_install_deferred.get() { return; }
        for (name, css) in self.stylesheet_candidates() {
            self.host.install_stylesheet(&name, &css);
        }
        self.stylesheet_install_deferred.set(false);
    }

    fn style_result<T>(&self, ctx: &Ctx<'_>, result: Result<T, StyleDiagnostic>) -> rquickjs::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(diagnostic) => {
                let fail = self.options.strict_styles;
                let message = fail.then(|| format!("{}: {}", diagnostic.code, diagnostic.message));
                self.style_diagnostics.borrow_mut().push(diagnostic);
                if let Some(message) = message { Err(Exception::throw_type(ctx, &message)) } else { Ok(None) }
            }
        }
    }

    /// Runs `action` inside an outermost structural turn and passes a [`BridgeTurn`] token.
    /// Finalizes detachments on `Ok` and disposes on `Err`, across the entire group
    /// if this bridge belongs to one.
    pub fn run_turn<J, T, E>(
        &self,
        mut js: J,
        action: impl for<'turn> FnOnce(&BridgeTurn<'turn>, &mut J) -> Result<T, E>,
    ) -> Result<T, E> {
        let turn = BridgeTurn { bridge: self, _marker: PhantomData };
        self.execute_turn(|| action(&turn, &mut js))
    }

    /// Pops and runs one queued notification inside an active structural turn.
    /// Returns `Ok(false)` when the queue is empty or disposed.
    pub fn flush_notification<J, E>(
        &self,
        mut js: J,
        enter: impl FnOnce(&mut J, BridgeCallback<'_>) -> Result<(), E>,
    ) -> Result<bool, E> {
        let item = self.pending.borrow_mut().pop_front();
        let Some(item) = item else {
            return Ok(false);
        };
        match item {
            QueuedNotification::Event(event) => {
                let payload = DispatchPayload::QueuedEvent(event);
                self.execute_turn(|| enter(&mut js, BridgeCallback { bridge: self, payload }))?;
            }
            QueuedNotification::Geometry { id, value, scale } => {
                let mut slot = Some(value);
                let payload = DispatchPayload::Geometry { id, slot: &mut slot, scale };
                self.execute_turn(|| enter(&mut js, BridgeCallback { bridge: self, payload }))?;
            }
        }
        Ok(true)
    }

    /// Reports whether queued notifications remain, or `Err(QueueOverflow)` if overflow retired the bridge.
    pub fn has_queued_notifications(&self) -> Result<bool, QueueOverflow> {
        if self.overflowed.get() {
            return Err(QueueOverflow);
        }
        Ok(!self.pending.borrow().is_empty())
    }

    /// Returns and clears the count of wake signals emitted since the last call.
    pub fn take_wakes(&self) -> usize {
        self.wakes.replace(0)
    }

    fn execute_turn<T, E>(&self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let group = self.group.borrow().upgrade();
        if let Some(group) = group {
            return group.execute_turn(action);
        }
        let guard = TurnActiveGuard::enter(self);
        let dom = {
            let mut registry = self.registry.borrow_mut();
            registry.begin_turn();
            registry.dom_handle()
        };
        dom.batch_writes(|| {
            let result = action();
            drop(guard);
            if result.is_err() || self.disposed.get() {
                self.dispose();
            } else {
                self.finish_turn();
            }
            result
        })
    }

    fn finish_turn(&self) {
        let invalid = self.registry.borrow_mut().finish_turn();
        {
            let mut properties = self.properties.borrow_mut();
            if properties.has_dirty_classes() {
                let registry = self.registry.borrow();
                let dom = registry.dom_handle();
                properties.finish_turn(&dom, |token| registry.native_token(token).ok());
            }
        }
        if !invalid.is_empty() {
            for callback in self.dismissals.borrow_mut().remove_nodes(&invalid) {
                self.events.borrow_mut().remove_callback(callback);
            }
            self.geometry.borrow_mut().remove_nodes(&invalid);
            self.scroll_locks.borrow_mut().remove_nodes(&invalid);
            self.canvas_scenes.borrow_mut().remove_nodes(&invalid);
            let traps = self.focus_traps.borrow_mut().remove_nodes(&invalid);
            for trap in traps { drop(trap); }
            let mut wrappers = self.wrappers.borrow_mut();
            let mut properties = self.properties.borrow_mut();
            let mut events = self.events.borrow_mut();
            let mut dnd = self.dnd.borrow_mut();
            for handle in invalid {
                let token = handle.token();
                wrappers.remove(&token);
                properties.remove(token);
                events.remove(token);
                dnd.remove_owner(token);
            }
        }
    }

    pub fn live_count(&self) -> usize { self.registry.borrow().live_count() }
    pub fn wrapper_count(&self) -> usize { self.wrappers.borrow().len() }
    pub fn is_disposed(&self) -> bool { self.disposed.get() }
    pub fn callback_count(&self) -> usize {
        self.events.borrow().len() + self.geometry.borrow().len() + self.dnd.borrow().len()
    }

    /// Resolves a branded `NativeNode` owned by this bridge into its native `NodeId`.
    pub fn resolve_native_node(&self, ctx: &Ctx<'_>, node: &Class<'_, NativeNode>) -> rquickjs::Result<zgui::view::NodeId> {
        let handle = node.borrow().handle;
        self.registry.borrow().native(handle).map_err(|e| host_error(ctx, e))
    }

    /// Resolves a branded `NativeNode` owned by this bridge without throwing into QuickJS,
    /// returning a human-readable ownership/liveness failure reason on mismatch.
    pub fn resolve_owned_native_node(&self, node: &Class<'_, NativeNode>) -> Result<zgui::view::NodeId, String> {
        if self.disposed.get() {
            return Err(BridgeError::Disposed.to_string());
        }
        let handle = node.borrow().handle;
        self.registry.borrow().native(handle).map_err(|e| e.to_string())
    }

    /// Returns whether `node`, any of its ancestors, or any of its descendants in this bridge
    /// carries `secure` or `Role::PasswordInput`.
    pub fn has_secure_in_chain_or_subtree(&self, node: &Class<'_, NativeNode>) -> Result<bool, BridgeError> {
        if self.disposed.get() {
            return Err(BridgeError::Disposed);
        }
        let handle = node.borrow().handle;
        let registry = self.registry.borrow();
        let properties = self.properties.borrow();
        registry.any_token_in_chain_or_subtree(handle, |token, _native| {
            properties.is_secure_token(token)
        })
    }

    /// Returns whether `native` is still live and effectively inert (itself or any native ancestor
    /// carries `UiState::INERT`).
    #[must_use]
    pub fn is_native_node_effectively_inert(&self, native: zgui::view::NodeId) -> bool {
        if self.disposed.get() {
            return false;
        }
        let registry = self.registry.borrow();
        let dom = registry.dom_handle();
        dom.is_effectively_inert(native)
    }

    /// Returns whether `native` is still live and attached under this bridge's root.
    #[must_use]
    pub fn is_native_node_attached(&self, native: zgui::view::NodeId) -> bool {
        if self.disposed.get() {
            return false;
        }
        let registry = self.registry.borrow();
        let dom = registry.dom_handle();
        if !dom.is_live(native) {
            return false;
        }
        let Ok(root_native) = registry.native(registry.root()) else {
            return false;
        };
        let mut cursor = Some(native);
        let mut hops = 0usize;
        while let Some(id) = cursor {
            if id == root_native {
                return true;
            }
            hops += 1;
            if hops > 4096 {
                return false;
            }
            cursor = dom.parent(id);
        }
        false
    }

    /// Returns the registered JS DnD callback for `(native, kind)`, if any.
    #[must_use]
    pub fn dnd_callback(
        &self,
        native: zgui::view::NodeId,
        kind: dnd::DndEventKind,
    ) -> Option<Persistent<rquickjs::Function<'static>>> {
        self.dnd.borrow().callback(native, kind)
    }
    pub fn focus_trap_count(&self) -> usize { self.focus_traps.borrow().len() }
    pub fn scroll_lock_count(&self) -> usize { self.scroll_locks.borrow().len() }
    /// Returns the number of retained canvas scenes still owned by this session.
    pub fn canvas_scene_count(&self) -> usize { self.canvas_scenes.borrow().len() }

    /// Copies the attached live tree without entering JavaScript. The returned
    /// snapshot owns its records and holds no registry borrow during subsequent
    /// native queries. See [`NodeRegistry::snapshot`] for ordering and limits.
    pub fn snapshot(&self, max_nodes: usize) -> Snapshot {
        self.registry.borrow().snapshot(max_nodes)
    }

    /// Diagnostic changes need a fresh validation frame even without native DOM changes.
    pub fn metadata_revision(&self) -> u64 { self.registry.borrow().metadata_revision() }

    /// Monotonic counter bumped whenever inline font, custom-property, or raw CSS style text changes.
    #[must_use]
    pub fn font_style_revision(&self) -> u64 {
        self.properties.borrow().font_style_revision()
    }

    /// Number of live bridge nodes holding inline font, custom-property, or raw CSS style text.
    #[must_use]
    pub fn inline_font_style_count(&self) -> usize {
        self.properties.borrow().inline_font_style_count()
    }

    /// Whether any runtime bridge stylesheet is currently installed on this region.
    #[must_use]
    pub fn has_runtime_stylesheets(&self) -> bool {
        !self.stylesheets.borrow().is_empty()
    }

    fn wake(&self) {
        self.wakes.set(self.wakes.get().saturating_add(1));
        if let WakeTarget::Live { surface, waker } = &self.port.wake {
            waker.wake(zgui::platform::WakeReason::ReactiveWork {
                surfaces: vec![*surface].into_boxed_slice(),
            });
        }
    }

    fn can_dispatch_synchronously(&self) -> bool {
        self.port.dispatch.is_some()
            && !self.active.get()
            && !self.disposed.get()
            && !self.overflowed.get()
            && self.pending.borrow().is_empty()
    }

    fn enqueue(&self, item: QueuedNotification) {
        if self.disposed.get() {
            return;
        }
        if self.pending.borrow().len() >= MAX_QUEUED_NOTIFICATIONS {
            self.overflowed.set(true);
            self.dispose();
            return;
        }
        self.pending.borrow_mut().push_back(item);
        self.wake();
    }

    fn try_dispatch_synchronously<'a>(&'a self, payload: DispatchPayload<'a>) -> bool {
        let Some(dispatch) = self.port.dispatch.as_ref().filter(|_| self.can_dispatch_synchronously()) else {
            return false;
        };
        match dispatch(BridgeStep { bridge: self, payload }) {
            DispatchOutcome::Executed | DispatchOutcome::Retired => true,
            DispatchOutcome::Faulted => {
                self.dispose();
                true
            }
            DispatchOutcome::Busy => false,
        }
    }

    fn dispatch_event(&self, id: u64, event: &mut zgui::view::EventCx<'_>) {
        if self.disposed.get() {
            return;
        }
        let mut snapshot_slot = Some(events::EventSnapshot::capture(event));
        let grant = event.gesture_grant().cloned();
        let mut native_slot = Some(event);
        let mut apply = |control: events::DispatchControl| {
            if let Some(native) = native_slot.take() {
                control.expire_and_apply(native);
            }
        };
        let payload = DispatchPayload::LiveEvent {
            id,
            snapshot: &mut snapshot_slot,
            grant,
            apply: &mut apply,
        };
        if !self.try_dispatch_synchronously(payload)
            && let Some(snapshot) = snapshot_slot.take()
        {
            self.enqueue(QueuedNotification::Event(DeferredEvent { id, snapshot }));
        }
    }

    fn dispatch_geometry(&self, id: u64, value: zgui::view::ObservedValue, scale: f32) {
        if self.disposed.get() {
            return;
        }
        let mut value_slot = Some(value);
        let payload = DispatchPayload::Geometry { id, slot: &mut value_slot, scale };
        if !self.try_dispatch_synchronously(payload)
            && let Some(value) = value_slot.take()
        {
            self.enqueue(QueuedNotification::Geometry { id, value, scale });
        }
    }

    fn invoke_geometry_inner<'js>(&self, ctx: &Ctx<'js>, id: u64, value: zgui::view::ObservedValue, scale: f32) -> rquickjs::Result<()> {
        self.require_turn(ctx)?;
        let prepared = self.geometry.borrow_mut().prepare(ctx, id, value, scale)?;
        let Some((callback, measurement)) = prepared else { return Ok(()); };
        let object = measurement.into_js(ctx)?;
        let _grant_scope = GrantScopeGuard::enter(self, None);
        callback.restore(ctx)?.call::<_, Value>((object,)).map(|_| ())
    }

    fn sync_geometry_attachment<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<()> {
        if !self.geometry.borrow().has_attachments() {
            return Ok(());
        }
        let changes = self.geometry.borrow().attachment_changes(&self.registry.borrow());
        for id in changes {
            // Earlier callbacks may cancel a lease or mutate the tree before this one runs.
            let change = self.geometry.borrow_mut().prepare_attachment(id, &self.registry.borrow());
            if let Some((callback, attached)) = change {
                let _grant_scope = GrantScopeGuard::enter(self, None);
                callback.restore(ctx)?.call::<_, Value>((attached,))?;
            }
        }
        Ok(())
    }

    /// Invokes a registered JS event callback, routing through the bridge's single
    /// SDK event invoker adapter when installed (avoiding per-listener wrapper closures).
    ///
    /// # Errors
    ///
    /// Propagates any JavaScript exception thrown by the adapter or callback.
    pub fn invoke_event_callback<'js>(
        &self,
        ctx: &Ctx<'js>,
        callback: Persistent<rquickjs::Function<'static>>,
        event: Object<'js>,
    ) -> rquickjs::Result<()> {
        let invoker = self.event_invoker.borrow().clone();
        let callback = callback.restore(ctx)?;
        if let Some(invoker) = invoker {
            invoker.restore(ctx)?.call::<_, Value>((callback, event)).map(|_| ())
        } else {
            callback.call::<_, Value>((event,)).map(|_| ())
        }
    }

    fn invoke_snapshot<'js>(
        &self,
        ctx: &Ctx<'js>,
        id: u64,
        snapshot: events::EventSnapshot,
        grant: Option<zgui::view::GestureGrant>,
        apply: Option<&mut dyn FnMut(events::DispatchControl)>,
    ) -> rquickjs::Result<()> {
        self.require_turn(ctx)?;
        let (callback, dismiss) = {
            let events = self.events.borrow();
            (events.callback(id), events.is_dismiss(id))
        };
        let Some(callback) = callback else { return Ok(()); };
        if dismiss {
            if let Some(reason) = snapshot.dismiss_reason() {
                let _grant_scope = GrantScopeGuard::enter(self, None);
                callback.restore(ctx)?.call::<_, Value>((reason.name(),))?;
            }
            return Ok(());
        }
        let (document, target, current) = {
            let registry = self.registry.borrow();
            (
                registry.root().document(),
                registry.event_handle(snapshot.target),
                registry.event_handle(snapshot.current_target),
            )
        };
        let (Some(target), Some(current)) = (target, current) else { return Ok(()); };
        let target = self.wrap(ctx, target)?;
        let current = self.wrap(ctx, current)?;
        let (object, control) = snapshot.to_js(ctx, &target, &current)?;
        let _gesture = snapshot.is_user_gesture().then(|| self.enter_user_gesture());
        let _grant_scope = GrantScopeGuard::enter(self, grant.map(|cell| (document, cell)));
        if let Some(apply) = apply {
            let result = self.invoke_event_callback(ctx, callback, object);
            apply(control);
            result
        } else {
            drop(control);
            self.invoke_event_callback(ctx, callback, object)
        }
    }

    /// Consumes the innermost unmasked physical gesture grant on this bridge (or its group).
    #[must_use]
    pub fn take_active_gesture_grant(
        &self,
    ) -> Option<(zgui::view::DocumentId, zgui::platform::InputGrant)> {
        if let Some(group) = self.group.borrow().upgrade() {
            return group.take_active_gesture_grant();
        }
        take_grant_from_stack(&self.grant_stack.borrow())
    }

    /// Whether a user-initiated input event handler is currently executing on this bridge.
    pub fn in_user_gesture(&self) -> bool {
        self.user_gesture_depth.get() > 0
            || self.group.borrow().upgrade().is_some_and(|group| group.in_user_gesture())
    }

    fn enter_user_gesture(&self) -> GestureGuard<'_> {
        let group = self.group.borrow().upgrade();
        self.user_gesture_depth.set(self.user_gesture_depth.get().saturating_add(1));
        if let Some(group) = &group {
            group.user_gesture_depth.set(group.user_gesture_depth.get().saturating_add(1));
        }
        GestureGuard { bridge: self, group }
    }

    /// Retiring owners may remove resources, but cannot allocate or register new work.
    pub fn begin_stop(&self) { self.stopping.set(true); }

    pub fn dispose(&self) {
        let stylesheets: Vec<String> = self.stylesheets.borrow_mut().drain(..).map(|(name, _)| name).collect();
        for name in stylesheets { self.host.remove_stylesheet(&name); }
        for callback in self.dismissals.borrow_mut().clear() {
            self.events.borrow_mut().remove_callback(callback);
        }
        self.events.borrow_mut().clear();
        self.dnd.borrow_mut().clear();
        *self.event_invoker.borrow_mut() = None;
        self.geometry.borrow_mut().clear();
        self.scroll_locks.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        let traps = self.focus_traps.borrow_mut().take_all();
        for trap in traps { drop(trap); }
        if !self.disposed.replace(true) { self.registry.borrow_mut().dispose(); }
        self.canvas_scenes.borrow_mut().clear();
        self.reduced_motion_subscribers.borrow_mut().clear();
        self.blur_support_subscribers.borrow_mut().clear();
        self.blur_mode_subscribers.borrow_mut().clear();
        self.caps_lock_subscribers.borrow_mut().clear();
        self.grant_stack.borrow_mut().clear();
        self.wrappers.borrow_mut().clear();
        self.properties.borrow_mut().clear();
        self.templates.borrow_mut().clear();
    }

    /// Sets the initial reduced-motion preference before JS mounts (no subscriber dispatch).
    pub fn seed_reduced_motion(&self, value: bool) {
        self.reduced_motion.set(value);
    }

    /// Sets the background blur mode before any subscribers are notified.
    pub fn seed_background_blur_mode(&self, mode: BackgroundBlurMode) {
        self.background_blur_mode.set(mode);
    }

    /// Sets the initial Caps Lock state before JS mounts (no subscriber dispatch).
    pub fn seed_caps_lock(&self, value: bool) {
        self.caps_lock.set(value);
    }

    /// Current Caps Lock state last reported to this mount region's surface.
    #[must_use]
    pub fn caps_lock(&self) -> bool {
        self.caps_lock.get()
    }

    /// Updates the bridge's live reduced-motion preference and notifies JS subscribers.
    ///
    /// # Errors
    ///
    /// Propagates any JavaScript exception thrown by a subscriber callback.
    pub fn set_reduced_motion(&self, ctx: &Ctx<'_>, value: bool) -> rquickjs::Result<bool> {
        if self.reduced_motion.get() == value {
            return Ok(false);
        }
        self.reduced_motion.set(value);
        let ids: Vec<u64> = self.reduced_motion_subscribers.borrow().keys().copied().collect();
        for id in ids {
            let callback = self.reduced_motion_subscribers.borrow().get(&id).cloned();
            if let Some(callback) = callback {
                callback.restore(ctx)?.call::<_, ()>((value,))?;
            }
        }
        Ok(true)
    }

    /// Notifies JS subscribers of changes to the stored background blur mode.
    ///
    /// # Errors
    ///
    /// Propagates any JavaScript exception thrown by a subscriber callback.
    pub fn dispatch_background_blur_mode(&self, ctx: &Ctx<'_>, previous: BackgroundBlurMode) -> rquickjs::Result<()> {
        let mode = self.background_blur_mode.get();
        if mode != previous {
            Self::notify_blur(ctx, &self.blur_mode_subscribers, mode.as_str())?;
            if mode.is_supported() != previous.is_supported() {
                Self::notify_blur(ctx, &self.blur_support_subscribers, mode.is_supported())?;
            }
        }
        Ok(())
    }

    fn notify_blur<'js>(
        ctx: &Ctx<'js>,
        subscribers: &BlurSubscribers,
        value: impl rquickjs::IntoJs<'js> + Copy,
    ) -> rquickjs::Result<()> {
        let ids: Vec<_> = subscribers.borrow().keys().copied().collect();
        for id in ids {
            let callback = subscribers.borrow().get(&id).cloned();
            if let Some(callback) = callback {
                callback.restore(ctx)?.call::<_, ()>((value,))?;
            }
        }
        Ok(())
    }

    fn blur_subscribers(&self, kind: BlurSubscriptionKind) -> &BlurSubscribers {
        match kind {
            BlurSubscriptionKind::Supported => &self.blur_support_subscribers,
            BlurSubscriptionKind::Mode => &self.blur_mode_subscribers,
        }
    }

    /// Number of currently active background-blur capability subscribers on this bridge.
    #[must_use]
    pub fn background_blur_subscriber_count(&self) -> usize {
        self.blur_support_subscribers.borrow().len() + self.blur_mode_subscribers.borrow().len()
    }

    /// Updates the bridge's live Caps Lock state and notifies JS subscribers in registration order.
    ///
    /// # Errors
    ///
    /// Propagates any JavaScript exception thrown by a subscriber callback.
    pub fn set_caps_lock(&self, ctx: &Ctx<'_>, value: bool) -> rquickjs::Result<bool> {
        if self.caps_lock.get() == value {
            return Ok(false);
        }
        self.caps_lock.set(value);
        let mut ids: Vec<u64> = self.caps_lock_subscribers.borrow().keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let callback = self.caps_lock_subscribers.borrow().get(&id).cloned();
            if let Some(callback) = callback {
                callback.restore(ctx)?.call::<_, ()>((value,))?;
            }
        }
        Ok(true)
    }

    /// Number of currently active Caps Lock subscribers on this bridge.
    #[must_use]
    pub fn caps_lock_subscriber_count(&self) -> usize {
        self.caps_lock_subscribers.borrow().len()
    }

    fn require_turn(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        if self.disposed.get() { return Err(Exception::throw_reference(ctx, "native session is disposed")); }
        if !self.active.get() { return Err(Exception::throw_type(ctx, "native mutation outside a structural turn")); }
        Ok(())
    }

    fn require_creation(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        self.require_turn(ctx)?;
        if self.stopping.get() { return Err(Exception::throw_reference(ctx, "native session is stopping")); }
        Ok(())
    }

    fn wrap<'js>(&self, ctx: &Ctx<'js>, handle: Handle) -> rquickjs::Result<Object<'js>> {
        self.registry.borrow().native(handle).map_err(|error| host_error(ctx, error))?;
        let existing = self.wrappers.borrow().get(&handle.token()).cloned();
        if let Some(wrapper) = existing { return wrapper.restore(ctx); }
        let object = Class::instance(ctx.clone(), NativeNode { handle })?.into_inner();
        self.wrappers.borrow_mut().insert(handle.token(), Persistent::save(ctx, object.clone()));
        Ok(object)
    }

    /// Fast wrapper path for freshly allocated handles that cannot have an existing JS wrapper.
    fn wrap_fresh<'js>(&self, ctx: &Ctx<'js>, handle: Handle) -> rquickjs::Result<Object<'js>> {
        let object = Class::instance(ctx.clone(), NativeNode { handle })?.into_inner();
        self.wrappers.borrow_mut().insert(handle.token(), Persistent::save(ctx, object.clone()));
        Ok(object)
    }

    fn apply_named_property<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle: Handle,
        name: &str,
        value: Value<'js>,
    ) -> rquickjs::Result<()> {
        self.require_turn(ctx)?;
        if name == zgui::vocab::prop::drawing::CANVAS {
            return canvas::bind(self, ctx, handle, value);
        }
        if name.starts_with("on") {
            if !value.is_null() && !value.is_undefined() { self.require_creation(ctx)?; }
            let native = self.registry.borrow().native(handle).map_err(|e| host_error(ctx, e))?;
            if let Some(dnd_kind) = dnd::DndEventKind::parse(name) {
                return self.dnd.borrow_mut().set(ctx, handle, native, dnd_kind, value);
            }
            return self.events.borrow_mut().set(ctx, handle, native, name, value, self.event_dispatcher.clone());
        }
        if let Some(relation) = properties::ScalarRelation::parse(name) {
            let target_handle = scalar_relation_handle(ctx, name, value)?;
            let (dom, native, target_native) = {
                let registry = self.registry.borrow();
                let source_native = registry.native(handle).map_err(|e| host_error(ctx, e))?;
                if registry.is_text(handle).map_err(|e| host_error(ctx, e))? {
                    return Err(Exception::throw_type(ctx, &format!("{name} cannot be set on a raw text node")));
                }
                let target_native = match target_handle {
                    Some(target) => {
                        let native = registry.native(target).map_err(|e| host_error(ctx, e))?;
                        if registry.is_text(target).map_err(|e| host_error(ctx, e))? {
                            return Err(Exception::throw_type(ctx, &format!("{name} target cannot be a raw text node")));
                        }
                        Some(zgui::vocab::NodeId(native.as_u64()))
                    }
                    None => None,
                };
                (registry.dom_handle(), source_native, target_native)
            };
            let mutation = properties::Mutation::ScalarRelation(relation, target_native);
            let result = self.properties.borrow_mut().apply(&dom, native, handle.token(), mutation);
            self.style_result(ctx, result)?;
            return Ok(());
        }
        if let Some(relation) = properties::Relation::parse(name) {
            if matches!(relation, properties::Relation::PopupFor) && value.is_array() {
                return Err(Exception::throw_type(ctx, "ariaPopupFor requires a native node, null, or undefined"));
            }
            let limit = self.registry.borrow().node_limit();
            let handles = relation_handles(ctx, value, limit)?;
            let (dom, native, mutation) = {
                let registry = self.registry.borrow();
                let mut targets = Vec::with_capacity(handles.len());
                for target in handles {
                    let native = registry.native(target).map_err(|e| host_error(ctx, e))?;
                    targets.push(zgui::vocab::NodeId(native.as_u64()));
                }
                (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(ctx, e))?,
                    properties::Mutation::Relation(relation, targets))
            };
            let result = self.properties.borrow_mut().apply(&dom, native, handle.token(), mutation);
            self.style_result(ctx, result)?;
            return Ok(());
        }
        let mutation = match properties::Mutation::parse(ctx, name, value) {
            Ok(mutation) => mutation,
            Err(error) if name == "style" || name == "__zguiStyle" || name == "__zguiInvariantStyle" || name.starts_with("--") => {
                if !error.is_exception() { return Err(error); }
                let exception = ctx.catch();
                let message = exception.as_object().and_then(|object| object.get::<_, String>("message").ok()).unwrap_or_else(|| "invalid style value".into());
                if !message.starts_with("STYLE_") {
                    return Err(ctx.throw(exception));
                }
                self.style_result::<()>(ctx, Err(StyleDiagnostic { code: "STYLE_VALUE_INVALID", message }))?;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if matches!(&mutation, properties::Mutation::Attribute("src", Some(_))) {
            self.require_creation(ctx)?;
        }
        if let properties::Mutation::TestId(value) = mutation {
            return self.registry.borrow_mut().set_test_id(handle, value).map_err(|error| host_error(ctx, error));
        }
        if let properties::Mutation::Attribute("data-zgui-source", value) = mutation {
            let (dom, native) = {
                let registry = self.registry.borrow();
                (registry.dom_handle(), registry.native(handle).map_err(|error| host_error(ctx, error))?)
            };
            dom.set_attribute(native, zgui::view::AttrName::new("data-zgui-source"), value.as_deref());
            self.registry.borrow_mut().record_dev_source(handle.token(), value);
            return Ok(());
        }
        let (dom, native) = {
            let registry = self.registry.borrow();
            if mutation.requires_editable() {
                registry.require_editable(handle).map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Attribute("src", _)) {
                registry.require_image(handle).map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Attribute("secure", _)) {
                registry.require_field(handle).map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Drawing(_, _)) {
                registry.require_vector(handle).map_err(|e| host_error(ctx, e))?;
            }
            (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(ctx, e))?)
        };
        let result = self.properties.borrow_mut().apply(&dom, native, handle.token(), mutation);
        let value = self.style_result(ctx, result)?.flatten();
        // Native editing can notify listeners; release all registry/property
        // borrows before entering the host.
        if let Some(value) = value { self.host.set_value(native, &value); }
        Ok(())
    }

    pub fn root<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        let handle = self.registry.borrow().root();
        self.wrap(ctx, handle)
    }

    /// Installs the private host contract globally for a single-region frontend.
    pub fn install<'js>(self: &Rc<Self>, ctx: &Ctx<'js>) -> rquickjs::Result<()> {
        ctx.globals().set("__zgui", self.api(ctx)?)
    }

    /// Mount layer or lock content against this document without changing the primary bridge.
    ///
    /// # Errors
    ///
    /// Returns an error outside a bridge turn, if mounting throws, or if no disposer is returned.
    pub fn mount_shell_region<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        attach: &rquickjs::Function<'js>,
    ) -> rquickjs::Result<rquickjs::Function<'js>> {
        let api = self.api(ctx)?;
        self.mount_shell_region_with_api(ctx, attach, api)
    }

    /// Mount layer, popup, window, or lock content using a host-augmented region API object.
    ///
    /// # Errors
    ///
    /// Returns an error outside a bridge turn, if mounting throws, or if no disposer is returned.
    pub fn mount_shell_region_with_api<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        attach: &rquickjs::Function<'js>,
        api: Object<'js>,
    ) -> rquickjs::Result<rquickjs::Function<'js>> {
        self.require_turn(ctx)?;
        attach.call((self.root(ctx)?, api))
    }

    fn apply_static_props_object<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle: Handle,
        dom: &zgui::view::DomHandle,
        native: zgui::view::NodeId,
        props: Object<'js>,
    ) -> rquickjs::Result<()> {
        for entry in props.props::<String, Value<'js>>() {
            let (key, value) = entry?;
            match key.as_str() {
                "children" => continue,
                "class" | "__zguiClass" => {
                    let class_value = Option::<String>::from_js(ctx, value)?.map(Arc::<str>::from);
                    let attr = if key == "class" { "class" } else { "__zguiClass" };
                    let result = self.properties.borrow_mut().apply(
                        dom,
                        native,
                        handle.token(),
                        properties::Mutation::Class(attr, class_value),
                    );
                    let _ = self.style_result(ctx, result)?;
                }
                "onClick" | "onPointerDown" | "onPointerMove" | "onPointerUp" | "onPointerEnter"
                | "onPointerLeave" | "onKeyDown" | "onKeyUp" | "onFocus" | "onBlur" | "onInput"
                | "onChange" => {
                    if !value.is_null() && !value.is_undefined() {
                        self.require_creation(ctx)?;
                    }
                    self.events.borrow_mut().set(
                        ctx,
                        handle,
                        native,
                        &key,
                        value,
                        self.event_dispatcher.clone(),
                    )?;
                }
                _ => {
                    self.apply_named_property(ctx, handle, &key, value)?;
                }
            }
        }
        Ok(())
    }

    fn compile_template<'js>(self: &Rc<Self>, ctx: &Ctx<'js>, spec: Object<'js>) -> rquickjs::Result<u32> {
        self.require_turn(ctx)?;
        if self.templates.borrow().len() >= MAX_COMPILED_TEMPLATES {
            return Err(Exception::throw_range(ctx, "native template limit reached"));
        }
        let raw_nodes: rquickjs::Array<'js> = spec.get("n")
            .map_err(|_| Exception::throw_type(ctx, "template spec requires node array n"))?;
        let node_len = u32::try_from(raw_nodes.len())
            .map_err(|_| Exception::throw_range(ctx, "template node count out of bounds"))? as usize;
        if node_len == 0 || node_len > MAX_TEMPLATE_NODES {
            return Err(Exception::throw_range(ctx, "template node count out of bounds"));
        }
        let raw_exposed: rquickjs::Array<'js> = spec.get("e")
            .map_err(|_| Exception::throw_type(ctx, "template spec requires exposed array e"))?;
        let exposed_len = u32::try_from(raw_exposed.len())
            .map_err(|_| Exception::throw_range(ctx, "template exposed count out of bounds"))? as usize;
        if exposed_len == 0 || exposed_len > node_len {
            return Err(Exception::throw_range(ctx, "template exposed count out of bounds"));
        }

        let mut nodes: Vec<registry::TemplateNodeSpec> = Vec::with_capacity(node_len);
        let mut props: Vec<(usize, CompiledProp)> = Vec::new();
        for index in 0..node_len {
            let entry: Object<'js> = raw_nodes.get(index)
                .map_err(|_| Exception::throw_type(ctx, "template node must be an object"))?;
            let tag_id: i32 = entry.get("t")
                .map_err(|_| Exception::throw_type(ctx, "template node requires integer tag t"))?;
            let parent_raw: i32 = entry.get("p")
                .map_err(|_| Exception::throw_type(ctx, "template node requires integer parent p"))?;
            let parent = if index == 0 {
                if parent_raw != -1 {
                    return Err(Exception::throw_range(ctx, "template root parent must be -1"));
                }
                None
            } else {
                if parent_raw < 0 || (parent_raw as usize) >= index {
                    return Err(Exception::throw_range(ctx, "template parent must precede child"));
                }
                let parent_idx = parent_raw as usize;
                match nodes[parent_idx].kind {
                    registry::TemplateNodeKind::Text(_) => {
                        return Err(host_error(ctx, BridgeError::TextParent));
                    }
                    registry::TemplateNodeKind::Element { kind, .. } => {
                        kind.check_can_contain_children().map_err(|e| host_error(ctx, e))?;
                    }
                }
                Some(parent_idx)
            };

            if tag_id == -1 {
                let text: String = entry.get("x")
                    .map_err(|_| Exception::throw_type(ctx, "template text node requires string x"))?;
                nodes.push(registry::TemplateNodeSpec {
                    kind: registry::TemplateNodeKind::Text(Arc::<str>::from(text)),
                    parent,
                });
            } else {
                let tag_u8 = u8::try_from(tag_id)
                    .map_err(|_| host_error(ctx, BridgeError::UnsupportedTag(format!("#{tag_id}"))))?;
                let (kind, tag) = registry::Kind::from_tag_id(tag_u8).map_err(|e| host_error(ctx, e))?;
                nodes.push(registry::TemplateNodeSpec {
                    kind: registry::TemplateNodeKind::Element { kind, tag },
                    parent,
                });
                let raw_attrs: Value<'js> = entry.get("a")?;
                if !raw_attrs.is_undefined() && !raw_attrs.is_null() {
                    let attrs = raw_attrs.into_array()
                        .ok_or_else(|| Exception::throw_type(ctx, "template props a must be an array"))?;
                    let attr_len = u32::try_from(attrs.len())
                        .map_err(|_| Exception::throw_range(ctx, "template prop count out of bounds"))? as usize;
                    if !attr_len.is_multiple_of(2) || attr_len > MAX_TEMPLATE_PROPS_PER_NODE * 2 {
                        return Err(Exception::throw_range(ctx, "template prop count out of bounds"));
                    }
                    let mut pos = 0;
                    while pos < attr_len {
                        let key: String = attrs.get(pos)
                            .map_err(|_| Exception::throw_type(ctx, "template prop name must be a string"))?;
                        let val: Value<'js> = attrs.get(pos + 1)?;
                        pos += 2;
                        if key == "children" {
                            continue;
                        }
                        if key == zgui::vocab::prop::drawing::CANVAS
                            || key.starts_with("on")
                            || properties::ScalarRelation::parse(&key).is_some()
                            || properties::Relation::parse(&key).is_some()
                        {
                            return Err(Exception::throw_type(
                                ctx,
                                &format!("unsupported static template property: {key}"),
                            ));
                        }
                        match properties::Mutation::parse(ctx, &key, val) {
                            Ok(mutation) => {
                                if mutation.requires_editable()
                                    && !matches!(kind, registry::Kind::Field | registry::Kind::Editor)
                                {
                                    return Err(host_error(ctx, BridgeError::NotEditable));
                                }
                                if matches!(mutation, properties::Mutation::Attribute("src", _))
                                    && kind != registry::Kind::Image
                                {
                                    return Err(host_error(ctx, BridgeError::NotImage));
                                }
                                if matches!(mutation, properties::Mutation::Attribute("secure", _))
                                    && kind != registry::Kind::Field
                                {
                                    return Err(host_error(ctx, BridgeError::NotField));
                                }
                                if matches!(mutation, properties::Mutation::Drawing(_, _))
                                    && kind != registry::Kind::Vector
                                {
                                    return Err(host_error(ctx, BridgeError::NotVector));
                                }
                                props.push((index, CompiledProp::Mutation(mutation)));
                            }
                            Err(error)
                                if key == "style"
                                    || key == "__zguiStyle"
                                    || key == "__zguiInvariantStyle"
                                    || key.starts_with("--") =>
                            {
                                if !error.is_exception() {
                                    return Err(error);
                                }
                                let exception = ctx.catch();
                                let message = exception
                                    .as_object()
                                    .and_then(|object| object.get::<_, String>("message").ok())
                                    .unwrap_or_else(|| "invalid style value".into());
                                if !message.starts_with("STYLE_") {
                                    return Err(ctx.throw(exception));
                                }
                                props.push((
                                    index,
                                    CompiledProp::InvalidStyle(StyleDiagnostic {
                                        code: "STYLE_VALUE_INVALID",
                                        message,
                                    }),
                                ));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        }

        let mut exposed = Vec::with_capacity(exposed_len);
        for i in 0..exposed_len {
            let idx: u32 = raw_exposed.get(i)
                .map_err(|_| Exception::throw_type(ctx, "template exposed index must be an integer"))?;
            let idx = idx as usize;
            if idx >= node_len {
                return Err(Exception::throw_range(ctx, "template exposed index out of bounds"));
            }
            exposed.push(idx);
        }

        let mut templates = self.templates.borrow_mut();
        let id = u32::try_from(templates.len())
            .map_err(|_| Exception::throw_range(ctx, "native template limit reached"))?;
        templates.push(Rc::new(CompiledTemplate { nodes, props, exposed }));
        Ok(id)
    }

    fn instantiate_template<'js>(self: &Rc<Self>, ctx: &Ctx<'js>, template_id: u32) -> rquickjs::Result<Value<'js>> {
        self.require_creation(ctx)?;
        let template = self
            .templates
            .borrow()
            .get(template_id as usize)
            .cloned()
            .ok_or_else(|| Exception::throw_range(ctx, "unknown native template ID"))?;

        let mut created = Vec::with_capacity(template.nodes.len());
        let dom = {
            let mut registry = self.registry.borrow_mut();
            registry
                .instantiate_template(&template.nodes, &mut created)
                .map_err(|e| host_error(ctx, e))?;
            registry.dom_handle()
        };

        let mut pending_values: Vec<(zgui::view::NodeId, String)> = Vec::new();
        if !template.props.is_empty() {
            for (node_idx, prop) in &template.props {
                let (handle, native) = created[*node_idx];
                match prop {
                    CompiledProp::InvalidStyle(diagnostic) => {
                        self.style_result::<()>(ctx, Err(diagnostic.clone()))?;
                    }
                    CompiledProp::Mutation(properties::Mutation::TestId(value)) => {
                        self.registry
                            .borrow_mut()
                            .set_test_id(handle, value.clone())
                            .map_err(|e| host_error(ctx, e))?;
                    }
                    CompiledProp::Mutation(properties::Mutation::Attribute("data-zgui-source", value)) => {
                        dom.set_attribute(
                            native,
                            zgui::view::AttrName::new("data-zgui-source"),
                            value.as_deref(),
                        );
                        self.registry
                            .borrow_mut()
                            .record_dev_source(handle.token(), value.clone());
                    }
                    CompiledProp::Mutation(mutation) => {
                        let result = self.properties.borrow_mut().apply(
                            &dom,
                            native,
                            handle.token(),
                            mutation.clone(),
                        );
                        if let Some(value) = self.style_result(ctx, result)?.flatten() {
                            pending_values.push((native, value));
                        }
                    }
                }
            }
        }
        for (native, value) in pending_values {
            self.host.set_value(native, &value);
        }

        if template.exposed.len() == 1 {
            let handle = created[template.exposed[0]].0;
            return self.wrap_fresh(ctx, handle).map(Object::into_value);
        }
        let out = rquickjs::Array::new(ctx.clone())?;
        for (slot, &node_idx) in template.exposed.iter().enumerate() {
            let handle = created[node_idx].0;
            out.set(slot, self.wrap_fresh(ctx, handle)?)?;
        }
        Ok(out.into_value())
    }

    /// Builds the region's private host contract without changing any global binding.
    /// Node objects are branded and can only be used with their owning document.
    pub fn api<'js>(self: &Rc<Self>, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        let api = Object::new(ctx.clone())?;
        canvas::install(self, &api)?;
        let weak = Rc::downgrade(self);
        api.set("setProperty", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, name: String, value: Value<'js>, _previous: Opt<Value<'js>>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            bridge.apply_named_property(&ctx, handle, &name, value)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("setPropertyId", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, prop_id: u32, value: Value<'js>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            match prop_id {
                0 | 1 => {
                    bridge.require_turn(&ctx)?;
                    let class_value = Option::<String>::from_js(&ctx, value)?.map(Arc::<str>::from);
                    let (dom, native) = {
                        let registry = bridge.registry.borrow();
                        (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(&ctx, e))?)
                    };
                    let key = if prop_id == 0 { "class" } else { "__zguiClass" };
                    let result = bridge.properties.borrow_mut().apply(
                        &dom,
                        native,
                        handle.token(),
                        properties::Mutation::Class(key, class_value),
                    );
                    let _ = bridge.style_result(&ctx, result)?;
                    Ok(())
                }
                39 => {
                    bridge.require_turn(&ctx)?;
                    canvas::bind(&bridge, &ctx, handle, value)
                }
                40..=51 => {
                    bridge.require_turn(&ctx)?;
                    if !value.is_null() && !value.is_undefined() {
                        bridge.require_creation(&ctx)?;
                    }
                    let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
                    let name = prop_name_from_id(prop_id).expect("event prop id in 40..=51");
                    bridge.events.borrow_mut().set(&ctx, handle, native, name, value, bridge.event_dispatcher.clone())
                }
                _ => {
                    let name = prop_name_from_id(prop_id)
                        .ok_or_else(|| Exception::throw_range(&ctx, "unsupported native property ID"))?;
                    bridge.apply_named_property(&ctx, handle, name, value)
                }
            }
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getReducedMotion", Func::from(move |ctx: Ctx<'js>| -> rquickjs::Result<bool> {
            Ok(owner(&weak, &ctx)?.reduced_motion.get())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("subscribeReducedMotion", Func::from(move |ctx: Ctx<'js>, callback: rquickjs::Function<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let mut subs = bridge.reduced_motion_subscribers.borrow_mut();
            if subs.len() >= 128 {
                return Err(Exception::throw_range(&ctx, "reduced-motion subscription limit reached"));
            }
            let id = bridge.next_reduced_motion_id.get();
            bridge.next_reduced_motion_id.set(id.checked_add(1).ok_or_else(|| Exception::throw_range(&ctx, "reduced-motion subscriber IDs exhausted"))?);
            subs.insert(id, Persistent::save(&ctx, callback));
            drop(subs);
            let unsub_weak = weak.clone();
            rquickjs::Function::new(ctx, move || {
                if let Some(bridge) = unsub_weak.upgrade() {
                    bridge.reduced_motion_subscribers.borrow_mut().remove(&id);
                }
            })
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getBackgroundBlurSupported", Func::from(move |ctx: Ctx<'js>| -> rquickjs::Result<bool> {
            Ok(owner(&weak, &ctx)?.background_blur_mode.get().is_supported())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getBackgroundBlurMode", Func::from(move |ctx: Ctx<'js>| -> rquickjs::Result<&'static str> {
            Ok(owner(&weak, &ctx)?.background_blur_mode.get().as_str())
        }))?;
        for (name, kind) in [
            ("subscribeBackgroundBlurSupported", BlurSubscriptionKind::Supported),
            ("subscribeBackgroundBlurMode", BlurSubscriptionKind::Mode),
        ] {
            let weak = Rc::downgrade(self);
            api.set(name, Func::from(move |ctx: Ctx<'js>, callback: rquickjs::Function<'js>| {
                let bridge = owner(&weak, &ctx)?;
                bridge.require_creation(&ctx)?;
                let mut subs = bridge.blur_subscribers(kind).borrow_mut();
                if subs.len() >= 128 {
                    return Err(Exception::throw_range(&ctx, "background-blur subscription limit reached"));
                }
                let id = bridge.next_background_blur_id.get();
                bridge.next_background_blur_id.set(id.checked_add(1).ok_or_else(|| Exception::throw_range(&ctx, "background-blur subscriber IDs exhausted"))?);
                subs.insert(id, Persistent::save(&ctx, callback));
                let unsub_weak = weak.clone();
                rquickjs::Function::new(ctx, move || {
                    if let Some(bridge) = unsub_weak.upgrade() {
                        bridge.blur_subscribers(kind).borrow_mut().remove(&id);
                    }
                })
            }))?;
        }
        let weak = Rc::downgrade(self);
        api.set("getCapsLock", Func::from(move |ctx: Ctx<'js>| -> rquickjs::Result<bool> {
            Ok(owner(&weak, &ctx)?.caps_lock.get())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("subscribeCapsLock", Func::from(move |ctx: Ctx<'js>, callback: rquickjs::Function<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let mut subs = bridge.caps_lock_subscribers.borrow_mut();
            if subs.len() >= 128 {
                return Err(Exception::throw_range(&ctx, "caps-lock subscription limit reached"));
            }
            let id = bridge.next_caps_lock_id.get();
            bridge.next_caps_lock_id.set(id.checked_add(1).ok_or_else(|| Exception::throw_range(&ctx, "caps-lock subscriber IDs exhausted"))?);
            subs.insert(id, Persistent::save(&ctx, callback));
            drop(subs);
            let unsub_weak = weak.clone();
            rquickjs::Function::new(ctx, move || {
                if let Some(bridge) = unsub_weak.upgrade() {
                    bridge.caps_lock_subscribers.borrow_mut().remove(&id);
                }
            })
        }))?;
        let weak = Rc::downgrade(self);
        api.set("setEventInvoker", Func::from(move |ctx: Ctx<'js>, invoker: Value<'js>| -> rquickjs::Result<()> {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            if invoker.is_null() || invoker.is_undefined() {
                *bridge.event_invoker.borrow_mut() = None;
                return Ok(());
            }
            let func = invoker.into_function().ok_or_else(|| {
                Exception::throw_type(&ctx, "setEventInvoker requires a Function, null, or undefined")
            })?;
            *bridge.event_invoker.borrow_mut() = Some(Persistent::save(&ctx, func));
            Ok(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createElement", Func::from(move |ctx: Ctx<'js>, tag: String| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = bridge.registry.borrow_mut().create_element(&tag).map_err(|e| host_error(&ctx, e))?;
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createElementId", Func::from(move |ctx: Ctx<'js>, tag_id: u8| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = bridge.registry.borrow_mut().create_element_by_id(tag_id).map_err(|e| host_error(&ctx, e))?;
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createElementWithProps", Func::from(move |ctx: Ctx<'js>, tag_id: u8, props: Object<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = bridge.registry.borrow_mut().create_element_by_id(tag_id).map_err(|e| host_error(&ctx, e))?;
            let (dom, native) = {
                let registry = bridge.registry.borrow();
                (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(&ctx, e))?)
            };
            bridge.apply_static_props_object(&ctx, handle, &dom, native, props)?;
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createElementWithText", Func::from(move |ctx: Ctx<'js>, tag_id: u8, props: Option<Object<'js>>, text: String| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let (dom, handle, native) = {
                let mut registry = bridge.registry.borrow_mut();
                let (handle, native) = registry.create_element_with_text_by_id(tag_id, &text).map_err(|e| host_error(&ctx, e))?;
                (registry.dom_handle(), handle, native)
            };
            if let Some(props) = props {
                bridge.apply_static_props_object(&ctx, handle, &dom, native, props)?;
            }
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("compileTemplate", Func::from(move |ctx: Ctx<'js>, spec: Object<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.compile_template(&ctx, spec)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("instantiateTemplate", Func::from(move |ctx: Ctx<'js>, template_id: u32| {
            let bridge = owner(&weak, &ctx)?;
            bridge.instantiate_template(&ctx, template_id)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createPortal", Func::from(move |ctx: Ctx<'js>, layer: String| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let layer = overlay_layer(&ctx, &layer)?;
            let handle = bridge.registry.borrow_mut().create_portal(layer).map_err(|e| host_error(&ctx, e))?;
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("createTextNode", Func::from(move |ctx: Ctx<'js>, text: String| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = bridge.registry.borrow_mut().create_text(&text).map_err(|e| host_error(&ctx, e))?;
            bridge.wrap_fresh(&ctx, handle)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("replaceText", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, text: String| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let result = bridge.registry.borrow_mut().replace_text(handle, &text);
            result.map_err(|e| host_error(&ctx, e))
        }))?;
        let weak = Rc::downgrade(self);
        api.set("isTextNode", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let result = bridge.registry.borrow().is_text(handle);
            result.map_err(|e| host_error(&ctx, e))
        }))?;
        let weak = Rc::downgrade(self);
        api.set("insertNode", Func::from(move |ctx: Ctx<'js>, parent: Class<'js, NativeNode>, node: Class<'js, NativeNode>, anchor: Option<Class<'js, NativeNode>>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let parent = parent.borrow().handle;
            let node = node.borrow().handle;
            let anchor = anchor.map(|node| node.borrow().handle);
            let attachment_changed = bridge.registry.borrow_mut()
                .insert_tracking_attachments(parent, node, anchor)
                .map_err(|e| host_error(&ctx, e))?;
            if attachment_changed {
                bridge.sync_geometry_attachment(&ctx)?;
            }
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("removeNode", Func::from(move |ctx: Ctx<'js>, parent: Class<'js, NativeNode>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let parent = parent.borrow().handle;
            let node = node.borrow().handle;
            let attachment_changed = bridge.registry.borrow_mut()
                .remove_tracking_attachments(parent, node)
                .map_err(|e| host_error(&ctx, e))?;
            if attachment_changed {
                bridge.sync_geometry_attachment(&ctx)?;
            }
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("installStylesheet", Func::from(move |ctx: Ctx<'js>, name: String, css: String, target: Opt<Value<'js>>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            if let Some(target) = target.0.filter(|value| !value.is_undefined()) {
                let handle = target.as_object().and_then(|object| object.as_class::<NativeNode>())
                    .ok_or_else(|| Exception::throw_type(&ctx, "invalid native stylesheet target"))?
                    .borrow().handle;
                let registry = bridge.registry.borrow();
                registry.native(handle).map_err(|error| host_error(&ctx, error))?;
                if !registry.attached(handle.token()) {
                    return Err(Exception::throw_reference(&ctx, "native stylesheet target is detached"));
                }
            }
            let name = stylesheet_name(&ctx, &bridge.registry.borrow().stylesheet_prefix(), &name)?;
            {
                let mut stylesheets = bridge.stylesheets.borrow_mut();
                if let Some((_, installed)) = stylesheets.iter_mut().find(|(candidate, _)| candidate == &name) {
                    *installed = css.clone();
                } else {
                    stylesheets.push((name.clone(), css.clone()));
                }
            }
            if !bridge.stylesheet_install_deferred.get() {
                bridge.host.install_stylesheet(&name, &css);
            }
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("removeStylesheet", Func::from(move |ctx: Ctx<'js>, name: String| {
            let Some(bridge) = weak.upgrade() else { return Ok(()); };
            if bridge.disposed.get() { return Ok(()); }
            bridge.require_turn(&ctx)?;
            let name = stylesheet_name(&ctx, &bridge.registry.borrow().stylesheet_prefix(), &name)?;
            let index = { bridge.stylesheets.borrow().iter().position(|(candidate, _)| candidate == &name) };
            if let Some(index) = index {
                bridge.stylesheets.borrow_mut().remove(index);
                bridge.host.remove_stylesheet(&name);
            }
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("focus", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, reveal: Opt<bool>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            bridge.host.focus_with_reveal(native, reveal.0.unwrap_or(false));
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("trapFocus", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, wrap: bool, auto_focus: bool, restore: bool| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let id = bridge.focus_traps.borrow_mut().reserve(&ctx)?;
            let cancel = {
                let weak = Rc::downgrade(&bridge);
                rquickjs::Function::new(ctx.clone(), move || {
                    if let Some(bridge) = weak.upgrade() {
                        let trap = bridge.focus_traps.borrow_mut().take(id);
                        drop(trap);
                    }
                })?
            };
            let mut options = zgui::view::FocusTrapOptions::default();
            options.wrap = wrap;
            options.auto_focus = auto_focus;
            options.restore = restore;
            let native_id = bridge.host.push_focus_trap(native, options);
            let trap = zgui::view::FocusTrap::new(bridge.host.clone(), native, native_id);
            bridge.focus_traps.borrow_mut().add(id, handle, trap);
            Ok::<rquickjs::Function<'js>, rquickjs::Error>(cancel)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("lockScroll", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = node.borrow().handle;
            bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let id = bridge.scroll_locks.borrow_mut().reserve(&ctx)?;
            let cancel = {
                let weak = Rc::downgrade(&bridge);
                rquickjs::Function::new(ctx.clone(), move || {
                    if let Some(bridge) = weak.upgrade() { bridge.scroll_locks.borrow_mut().take(id); }
                })?
            };
            bridge.scroll_locks.borrow_mut().add(id, handle);
            Ok::<rquickjs::Function<'js>, rquickjs::Error>(cancel)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("scrollTo", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, left: Option<f64>, top: Option<f64>, behavior: Opt<String>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let scale = valid_host_scale(&ctx, bridge.host.scale())?;
            let behavior = parse_scroll_behavior(&ctx, behavior.0.as_deref())?;
            let current = if left.is_none() || top.is_none() {
                Some(bridge.host.scroll_position(native).offset)
            } else {
                None
            };
            let x = match left {
                Some(v) => zgui::geom::DevicePx(css_to_device(&ctx, v, scale, "left")?),
                None => current.expect("current offset sampled").x,
            };
            let y = match top {
                Some(v) => zgui::geom::DevicePx(css_to_device(&ctx, v, scale, "top")?),
                None => current.expect("current offset sampled").y,
            };
            bridge.host.scroll_to(
                native,
                zgui::view::ScrollTarget::Offset(zgui::geom::Point::new(x, y)),
                behavior,
            );
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("scrollBy", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, left: Option<f64>, top: Option<f64>, behavior: Opt<String>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let scale = valid_host_scale(&ctx, bridge.host.scale())?;
            let behavior = parse_scroll_behavior(&ctx, behavior.0.as_deref())?;
            let dx = css_to_device(&ctx, left.unwrap_or(0.0), scale, "left")?;
            let dy = css_to_device(&ctx, top.unwrap_or(0.0), scale, "top")?;
            bridge.host.scroll_to(
                native,
                zgui::view::ScrollTarget::By(zgui::geom::Point::new(
                    zgui::geom::DevicePx(dx),
                    zgui::geom::DevicePx(dy),
                )),
                behavior,
            );
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("scrollIntoView", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, block: Opt<String>, behavior: Opt<String>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let target = match block.0.as_deref().unwrap_or("nearest") {
                "nearest" => zgui::view::ScrollTarget::IntoView,
                "start" => zgui::view::ScrollTarget::IntoViewStart,
                "center" => zgui::view::ScrollTarget::IntoViewCenter,
                "end" => zgui::view::ScrollTarget::IntoViewEnd,
                other => return Err(Exception::throw_type(&ctx, &format!("unsupported scrollIntoView block: {other}"))),
            };
            let behavior = parse_scroll_behavior(&ctx, behavior.0.as_deref())?;
            bridge.host.scroll_to(native, target, behavior);
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getSelection", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| -> rquickjs::Result<Value<'js>> {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let native = {
                let registry = bridge.registry.borrow();
                registry.require_editable(handle).map_err(|e| host_error(&ctx, e))?;
                registry.native(handle).map_err(|e| host_error(&ctx, e))?
            };
            let Some(range) = bridge.host.selection(native) else {
                return Ok(Value::new_null(ctx.clone()));
            };
            let text = bridge.host.editable_text(native).unwrap_or_default();
            let object = Object::new(ctx.clone())?;
            object.set("start", events::utf8_byte_to_utf16(&text, range.start))?;
            object.set("end", events::utf8_byte_to_utf16(&text, range.end))?;
            Ok(object.into_value())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("setSelection", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, start: Value<'js>, end: Opt<Value<'js>>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = {
                let registry = bridge.registry.borrow();
                registry.require_editable(handle).map_err(|e| host_error(&ctx, e))?;
                registry.native(handle).map_err(|e| host_error(&ctx, e))?
            };
            let start_u16 = parse_selection_offset(&ctx, &start, "start")?;
            let end_u16 = match end.0 {
                None => start_u16,
                Some(ref val) if val.is_undefined() => start_u16,
                Some(ref val) => parse_selection_offset(&ctx, val, "end")?,
            }
            .max(start_u16);
            let text = bridge.host.editable_text(native).unwrap_or_default();
            let start_byte = events::utf16_to_utf8_byte(&text, start_u16);
            let end_byte = events::utf16_to_utf8_byte(&text, end_u16).max(start_byte);
            bridge.host.set_selection(native, start_byte..end_byte);
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("selectAll", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = node.borrow().handle;
            let native = {
                let registry = bridge.registry.borrow();
                registry.require_editable(handle).map_err(|e| host_error(&ctx, e))?;
                registry.native(handle).map_err(|e| host_error(&ctx, e))?
            };
            bridge.host.select_all(native);
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getDocumentSelection", Func::from(move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            let bridge = owner(&weak, &ctx)?;
            let Some(snapshot) = bridge.host.document_selection() else {
                return Ok(Value::new_null(ctx.clone()));
            };
            let handles = {
                let registry = bridge.registry.borrow();
                let Some(container) = registry.handle_for_native(snapshot.container) else {
                    return Ok(Value::new_null(ctx.clone()));
                };
                let Some(anchor) = registry.handle_for_native(snapshot.anchor_node) else {
                    return Ok(Value::new_null(ctx.clone()));
                };
                let Some(focus) = registry.handle_for_native(snapshot.focus_node) else {
                    return Ok(Value::new_null(ctx.clone()));
                };
                (container, anchor, focus)
            };
            let anchor_text = bridge.host.node_text(snapshot.anchor_node).unwrap_or_default();
            let focus_text = bridge.host.node_text(snapshot.focus_node).unwrap_or_default();
            let anchor_obj = Object::new(ctx.clone())?;
            anchor_obj.set("node", bridge.wrap(&ctx, handles.1)?)?;
            anchor_obj.set("offset", events::utf8_byte_to_utf16(&anchor_text, snapshot.anchor_offset))?;
            let focus_obj = Object::new(ctx.clone())?;
            focus_obj.set("node", bridge.wrap(&ctx, handles.2)?)?;
            focus_obj.set("offset", events::utf8_byte_to_utf16(&focus_text, snapshot.focus_offset))?;
            let out = Object::new(ctx.clone())?;
            out.set("container", bridge.wrap(&ctx, handles.0)?)?;
            out.set("anchor", anchor_obj)?;
            out.set("focus", focus_obj)?;
            out.set("text", snapshot.text)?;
            out.set("isCollapsed", snapshot.is_collapsed)?;
            Ok(out.into_value())
        }))?;
        let weak = Rc::downgrade(self);
        api.set(
            "setDocumentSelection",
            Func::from(move |
                ctx: Ctx<'js>,
                container: Class<'js, NativeNode>,
                anchor_node: Class<'js, NativeNode>,
                anchor_offset: Value<'js>,
                focus_node: Opt<Class<'js, NativeNode>>,
                focus_offset: Opt<Value<'js>>,
            | {
                let bridge = owner(&weak, &ctx)?;
                bridge.require_turn(&ctx)?;
                let container_handle = container.borrow().handle;
                let anchor_handle = anchor_node.borrow().handle;
                let focus_handle = focus_node
                    .0
                    .as_ref()
                    .map(|node| node.borrow().handle)
                    .unwrap_or(anchor_handle);
                let (container_native, anchor_native, focus_native) = {
                    let registry = bridge.registry.borrow();
                    (
                        registry.native(container_handle).map_err(|e| host_error(&ctx, e))?,
                        registry.native(anchor_handle).map_err(|e| host_error(&ctx, e))?,
                        registry.native(focus_handle).map_err(|e| host_error(&ctx, e))?,
                    )
                };
                let anchor_u16 = parse_selection_offset(&ctx, &anchor_offset, "anchor.offset")?;
                let focus_u16 = match focus_offset.0 {
                    None => anchor_u16,
                    Some(ref val) if val.is_undefined() => anchor_u16,
                    Some(ref val) => parse_selection_offset(&ctx, val, "focus.offset")?,
                };
                let anchor_text = bridge.host.node_text(anchor_native).unwrap_or_default();
                let focus_text = bridge.host.node_text(focus_native).unwrap_or_default();
                let anchor_byte = events::utf16_to_utf8_byte(&anchor_text, anchor_u16);
                let focus_byte = events::utf16_to_utf8_byte(&focus_text, focus_u16);
                bridge.host.set_document_selection(
                    container_native,
                    (anchor_native, anchor_byte),
                    (focus_native, focus_byte),
                );
                Ok::<(), rquickjs::Error>(())
            }),
        )?;
        let weak = Rc::downgrade(self);
        api.set("clearDocumentSelection", Func::from(move |ctx: Ctx<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            bridge.host.clear_document_selection();
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("selectDocumentAll", Func::from(move |ctx: Ctx<'js>, container: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let handle = container.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            bridge.host.select_document_all(native);
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("registerDismissLayer", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, callback: rquickjs::Function<'js>, options: Object<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = node.borrow().handle;
            let options = dismiss_options(&ctx, &bridge, options)?;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let id = bridge.dismissals.borrow_mut().reserve(&ctx)?;
            let callback_id = bridge.events.borrow_mut().register_dismiss(&ctx, callback)?;
            bridge.dismissals.borrow_mut().add(id, handle, native, options, callback_id, bridge.event_dispatcher.clone());
            let update = {
                let weak = Rc::downgrade(&bridge);
                Func::from(move |ctx: Ctx<'js>, options: Object<'js>| {
                    let bridge = owner(&weak, &ctx)?;
                    bridge.require_creation(&ctx)?;
                    let options = dismiss_options(&ctx, &bridge, options)?;
                    bridge.dismissals.borrow_mut().update(&ctx, id, options)
                })
            };
            let dispose = {
                let weak = Rc::downgrade(&bridge);
                Func::from(move || {
                    if let Some(bridge) = weak.upgrade()
                        && let Some(callback) = bridge.dismissals.borrow_mut().take(id)
                    {
                        bridge.events.borrow_mut().remove_callback(callback);
                    }
                    Ok::<(), rquickjs::Error>(())
                })
            };
            let lease = Object::new(ctx.clone())?;
            lease.set("update", update)?;
            lease.set("dispose", dispose)?;
            Ok::<Object<'js>, rquickjs::Error>(lease)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getWindowRect", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| -> rquickjs::Result<Value<'js>> {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let Some(bounds) = bridge.host.window_box(native) else {
                return Ok(Value::new_null(ctx.clone()));
            };
            let scale = f64::from(bridge.host.scale());
            if !scale.is_finite() || scale <= 0.0 {
                return Err(Exception::throw_range(&ctx, "native window scale must be finite and positive"));
            }
            let values = [
                ("x", f64::from(bounds.origin.x.0) / scale),
                ("y", f64::from(bounds.origin.y.0) / scale),
                ("width", f64::from(bounds.size.width.0) / scale),
                ("height", f64::from(bounds.size.height.0) / scale),
            ];
            if values.iter().any(|(_, value)| !value.is_finite()) {
                return Err(Exception::throw_range(&ctx, "native window bounds must be finite"));
            }
            let object = Object::new(ctx.clone())?;
            for (name, value) in values { object.set(name, value)?; }
            Ok(object.into_value())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getLayoutMetrics", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| -> rquickjs::Result<Value<'js>> {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let (native, kind, test_id, attached) = bridge
                .registry
                .borrow()
                .node_metadata(handle)
                .map_err(|e| host_error(&ctx, e))?;
            if !attached {
                return Ok(Value::new_null(ctx.clone()));
            }
            let Some(metrics) = bridge.host.layout_metrics(native) else {
                return Ok(Value::new_null(ctx.clone()));
            };
            let scale = f64::from(bridge.host.scale());
            if !scale.is_finite() || scale <= 0.0 {
                return Err(Exception::throw_range(&ctx, "native window scale must be finite and positive"));
            }
            let to_css = |px: zgui::geom::DevicePx| -> f64 { f64::from(px.0) / scale };
            let nums = [
                to_css(metrics.border_box.origin.x),
                to_css(metrics.border_box.origin.y),
                to_css(metrics.border_box.size.width),
                to_css(metrics.border_box.size.height),
                to_css(metrics.content_box.origin.x),
                to_css(metrics.content_box.origin.y),
                to_css(metrics.content_box.size.width),
                to_css(metrics.content_box.size.height),
                to_css(metrics.padding.top),
                to_css(metrics.padding.right),
                to_css(metrics.padding.bottom),
                to_css(metrics.padding.left),
                to_css(metrics.border.top),
                to_css(metrics.border.right),
                to_css(metrics.border.bottom),
                to_css(metrics.border.left),
                to_css(metrics.margin.top),
                to_css(metrics.margin.right),
                to_css(metrics.margin.bottom),
                to_css(metrics.margin.left),
                to_css(metrics.content_size.width),
                to_css(metrics.content_size.height),
            ];
            if nums.iter().any(|value| !value.is_finite()) {
                return Err(Exception::throw_range(&ctx, "native layout metrics must be finite"));
            }
            let make_rect = |x: f64, y: f64, width: f64, height: f64| -> rquickjs::Result<Object<'js>> {
                let obj = Object::new(ctx.clone())?;
                obj.set("x", x)?;
                obj.set("y", y)?;
                obj.set("width", width)?;
                obj.set("height", height)?;
                Ok(obj)
            };
            let make_edges = |top: f64, right: f64, bottom: f64, left: f64| -> rquickjs::Result<Object<'js>> {
                let obj = Object::new(ctx.clone())?;
                obj.set("top", top)?;
                obj.set("right", right)?;
                obj.set("bottom", bottom)?;
                obj.set("left", left)?;
                Ok(obj)
            };
            let content_size = Object::new(ctx.clone())?;
            content_size.set("width", nums[20])?;
            content_size.set("height", nums[21])?;
            let out = Object::new(ctx.clone())?;
            out.set("kind", kind)?;
            match test_id {
                Some(id) => out.set("testId", id)?,
                None => out.set("testId", Value::new_null(ctx.clone()))?,
            }
            out.set("borderBox", make_rect(nums[0], nums[1], nums[2], nums[3])?)?;
            out.set("contentBox", make_rect(nums[4], nums[5], nums[6], nums[7])?)?;
            out.set("padding", make_edges(nums[8], nums[9], nums[10], nums[11])?)?;
            out.set("border", make_edges(nums[12], nums[13], nums[14], nums[15])?)?;
            out.set("margin", make_edges(nums[16], nums[17], nums[18], nums[19])?)?;
            out.set("contentSize", content_size)?;
            out.set("scrollOverflowX", metrics.scroll_overflow_x)?;
            out.set("scrollOverflowY", metrics.scroll_overflow_y)?;
            out.set("textTruncated", metrics.text_truncated)?;
            out.set("visible", metrics.visible)?;
            out.set("display", metrics.display)?;
            out.set("position", metrics.position)?;
            Ok(out.into_value())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("getTextContent", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let (dom, native) = {
                let registry = bridge.registry.borrow();
                let native = registry.native(handle).map_err(|e| host_error(&ctx, e))?;
                (registry.dom_handle(), native)
            };
            Ok::<String, rquickjs::Error>(dom.text_content(native))
        }))?;
        let weak = Rc::downgrade(self);
        api.set("isAnimating", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            Ok::<bool, rquickjs::Error>(bridge.host.running_animations(native) != 0)
        }))?;
        let weak = Rc::downgrade(self);
        api.set("precedes", Func::from(move |ctx: Ctx<'js>, first: Class<'js, NativeNode>, second: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            let first = bridge.registry.borrow().native(first.borrow().handle).map_err(|e| host_error(&ctx, e))?;
            let second = bridge.registry.borrow().native(second.borrow().handle).map_err(|e| host_error(&ctx, e))?;
            Ok::<bool, rquickjs::Error>(bridge.host.precedes(first, second))
        }))?;
        let weak = Rc::downgrade(self);
        api.set("setTransformOverride", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, value: Value<'js>| {
            let bridge = owner(&weak, &ctx)?;
            let handle = node.borrow().handle;
            let (dom, native) = {
                let registry = bridge.registry.borrow();
                (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(&ctx, e))?)
            };
            let override_ = if value.is_null() || value.is_undefined() {
                None
            } else {
                let obj = value.into_object().ok_or_else(|| {
                    Exception::throw_type(&ctx, "setTransformOverride requires { x, y, scale } or null")
                })?;
                let x: f64 = obj.get("x").map_err(|_| Exception::throw_type(&ctx, "transform override x must be a number"))?;
                let y: f64 = obj.get("y").map_err(|_| Exception::throw_type(&ctx, "transform override y must be a number"))?;
                let scale: f64 = obj.get("scale").map_err(|_| Exception::throw_type(&ctx, "transform override scale must be a number"))?;
                let Some(override_) = zgui::vocab::TransformOverride::new(
                    x as f32,
                    y as f32,
                    scale as f32,
                ) else {
                    return Err(Exception::throw_range(
                        &ctx,
                        "transform override x, y must be finite f32 numbers and scale must be a finite positive f32 number",
                    ));
                };
                Some(override_)
            };
            dom.set_transform_override(native, override_);
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("clearRoot", Func::from(move |ctx: Ctx<'js>, root: Class<'js, NativeNode>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_turn(&ctx)?;
            let root = root.borrow().handle;
            let mut registry = bridge.registry.borrow_mut();
            if root != registry.root() { return Err(Exception::throw_type(&ctx, "clearRoot requires the mount root")); }
            let mut attachment_changed = false;
            while let Some(child) = registry.first_child(root).map_err(|e| host_error(&ctx, e))? {
                attachment_changed |= registry.remove_tracking_attachments(root, child).map_err(|e| host_error(&ctx, e))?;
            }
            drop(registry);
            if attachment_changed {
                bridge.sync_geometry_attachment(&ctx)?;
            }
            Ok::<(), rquickjs::Error>(())
        }))?;
        let weak = Rc::downgrade(self);
        api.set("observeGeometry", Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>, name: String, callback: rquickjs::Function<'js>, on_attachment: Opt<rquickjs::Function<'js>>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            let handle = node.borrow().handle;
            let native = bridge.registry.borrow().native(handle).map_err(|e| host_error(&ctx, e))?;
            let what = geometry::Geometry::kind(&ctx, &name)?;
            let id = bridge.geometry.borrow_mut().reserve(&ctx)?;
            let cancel = {
                let weak = Rc::downgrade(&bridge);
                rquickjs::Function::new(ctx.clone(), move || {
                    if let Some(bridge) = weak.upgrade()
                        && let Some(owner_token) = bridge.geometry.borrow_mut().cancel(id)
                    {
                        bridge.registry.borrow_mut().remove_attachment_watch(owner_token);
                    }
                })?
            };
            bridge.geometry.borrow_mut().add(&ctx, id, handle, native, what, callback, bridge.geometry_dispatcher.clone());
            if let Some(on_attachment) = on_attachment.0 {
                let attached = {
                    let mut registry = bridge.registry.borrow_mut();
                    let attached = registry.attached(handle.token());
                    registry.add_attachment_watch(handle.token());
                    attached
                };
                bridge.geometry.borrow_mut().track_attachment(&ctx, id, handle, attached, on_attachment.clone());
                if let Err(error) = on_attachment.call::<_, Value>((attached,)) {
                    if let Some(owner_token) = bridge.geometry.borrow_mut().cancel(id) {
                        bridge.registry.borrow_mut().remove_attachment_watch(owner_token);
                    }
                    return Err(error);
                }
            }
            bridge.wake();
            Ok::<rquickjs::Function<'js>, rquickjs::Error>(cancel)
        }))?;
        for (name, query) in [
            ("getParentNode", NodeRegistry::parent as fn(&NodeRegistry, Handle) -> Result<Option<Handle>, BridgeError>),
            ("getFirstChild", NodeRegistry::first_child),
            ("getNextSibling", NodeRegistry::next_sibling),
        ] {
            let weak = Rc::downgrade(self);
            api.set(name, Func::from(move |ctx: Ctx<'js>, node: Class<'js, NativeNode>| {
                let bridge = owner(&weak, &ctx)?;
                let handle = node.borrow().handle;
                let result = query(&bridge.registry.borrow(), handle).map_err(|e| host_error(&ctx, e))?;
                result.map(|handle| bridge.wrap(&ctx, handle)).transpose()
            }))?;
        }
        Ok(api)
    }
}

impl Drop for UiBridge {
    fn drop(&mut self) { self.dispose(); }
}

fn valid_host_scale(ctx: &Ctx<'_>, scale: f32) -> rquickjs::Result<f64> {
    let scale = f64::from(scale);
    if !scale.is_finite() || scale <= 0.0 {
        return Err(Exception::throw_range(ctx, "native window scale must be finite and positive"));
    }
    Ok(scale)
}

fn css_to_device(ctx: &Ctx<'_>, css_px: f64, scale: f64, name: &str) -> rquickjs::Result<f32> {
    if !css_px.is_finite() {
        return Err(Exception::throw_range(ctx, &format!("scroll {name} offset must be finite")));
    }
    let device = css_px * scale;
    if !device.is_finite() || device.abs() > f64::from(f32::MAX) {
        return Err(Exception::throw_range(ctx, &format!("scroll {name} offset exceeds device range")));
    }
    Ok(device as f32)
}

fn parse_scroll_behavior(ctx: &Ctx<'_>, value: Option<&str>) -> rquickjs::Result<zgui::view::ScrollBehavior> {
    match value.unwrap_or("instant") {
        "instant" => Ok(zgui::view::ScrollBehavior::Instant),
        "smooth" => Ok(zgui::view::ScrollBehavior::Smooth),
        other => Err(Exception::throw_type(ctx, &format!("unsupported scroll behavior: {other}"))),
    }
}

fn stylesheet_name(ctx: &Ctx<'_>, prefix: &str, key: &str) -> rquickjs::Result<String> {
    validate_stylesheet_name(ctx, key)?;
    Ok(format!("{prefix}{key}"))
}

/// Validates the logical name shared by region and shell stylesheet operations.
///
/// # Errors
///
/// Throws a JavaScript type error for a name outside the allowed ASCII alphabet or length.
pub fn validate_stylesheet_name(ctx: &Ctx<'_>, name: &str) -> rquickjs::Result<()> {
    let valid = !name.is_empty() && name.len() <= 128 && name.bytes().all(|byte|
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'));
    if !valid { return Err(Exception::throw_type(ctx, "stylesheet names use 1-128 ASCII bytes from [a-zA-Z0-9_.:-]")); }
    Ok(())
}

// Read a bounded unsigned JS array length directly instead of rquickjs::Array::len/iter,
// whose signed-integer assumption overflows or rejects valid arrays near u32 bounds.
fn bounded_array_len<'js>(ctx: &Ctx<'js>, array: &rquickjs::Array<'js>, limit: usize, error_msg: &str) -> rquickjs::Result<usize> {
    let length = array.as_object().get::<_, u32>("length")? as usize;
    if length > limit {
        return Err(Exception::throw_range(ctx, error_msg));
    }
    Ok(length)
}

fn scalar_relation_handle<'js>(ctx: &Ctx<'js>, name: &str, value: Value<'js>) -> rquickjs::Result<Option<Handle>> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    if value.is_array() {
        return Err(Exception::throw_type(
            ctx,
            &format!("{name} requires a native element node, null, or undefined"),
        ));
    }
    let handle = value
        .as_object()
        .and_then(|object| object.as_class::<NativeNode>())
        .map(|class| class.borrow().handle)
        .ok_or_else(|| {
            Exception::throw_type(
                ctx,
                &format!("{name} requires a native element node, null, or undefined"),
            )
        })?;
    Ok(Some(handle))
}

fn relation_handles<'js>(ctx: &Ctx<'js>, value: Value<'js>, limit: usize) -> rquickjs::Result<Vec<Handle>> {
    let node = |ctx: &Ctx<'js>, value: Value<'js>| -> rquickjs::Result<Handle> {
        value.as_object()
            .and_then(|object| object.as_class::<NativeNode>())
            .map(|class| class.borrow().handle)
            .ok_or_else(|| Exception::throw_type(ctx, "accessibility relations accept only native nodes or arrays of them"))
    };
    if value.is_null() || value.is_undefined() { return Ok(Vec::new()); }
    if value.is_array() {
        let array = value.as_array().expect("checked array");
        let length = bounded_array_len(ctx, array, limit, "accessibility relations exceed the session node limit")?;
        let mut handles = Vec::with_capacity(length);
        for index in 0..length { handles.push(node(ctx, array.get::<Value>(index)?)?); }
        return Ok(handles);
    }
    Ok(vec![node(ctx, value)?])
}

/// Compact integer table for high-frequency native properties, matching `PROP_IDS` in `@hewel/zgui/renderer`.
fn prop_name_from_id(id: u32) -> Option<&'static str> {
    Some(match id {
        0 => "class",
        1 => "__zguiClass",
        2 => "style",
        3 => "__zguiStyle",
        4 => "__zguiInvariantStyle",
        5 => "id",
        6 => "testId",
        7 => "title",
        8 => "tabIndex",
        9 => "disabled",
        10 => "inert",
        11 => "readOnly",
        12 => "value",
        13 => "defaultValue",
        14 => "placeholder",
        15 => "secure",
        16 => "role",
        17 => "ariaLabel",
        18 => "ariaDescription",
        19 => "ariaHidden",
        20 => "ariaModal",
        21 => "ariaBusy",
        22 => "ariaLive",
        23 => "ariaSort",
        24 => "ariaCurrent",
        25 => "ariaHasPopup",
        26 => "ariaLevel",
        27 => "ariaKeyShortcuts",
        28 => "checked",
        29 => "expanded",
        30 => "selected",
        31 => "open",
        32 => "invalid",
        33 => "required",
        34 => "orientation",
        35 => "src",
        36 => zgui::vocab::prop::drawing::PATHS,
        37 => zgui::vocab::prop::drawing::VIEW_BOX,
        38 => zgui::vocab::prop::drawing::DOCUMENT,
        39 => zgui::vocab::prop::drawing::CANVAS,
        40 => "onClick",
        41 => "onPointerDown",
        42 => "onPointerMove",
        43 => "onPointerUp",
        44 => "onPointerEnter",
        45 => "onPointerLeave",
        46 => "onKeyDown",
        47 => "onKeyUp",
        48 => "onFocus",
        49 => "onBlur",
        50 => "onInput",
        51 => "onChange",
        _ => return None,
    })
}

fn owner(weak: &Weak<UiBridge>, ctx: &Ctx<'_>) -> rquickjs::Result<Rc<UiBridge>> {
    weak.upgrade().ok_or_else(|| Exception::throw_reference(ctx, "native session no longer exists"))
}
fn dismiss_options<'js>(ctx: &Ctx<'js>, bridge: &UiBridge, value: Object<'js>) -> rquickjs::Result<dismiss::Options> {
    let layer: String = value.get("layer")?;
    let outside: bool = value.get("dismissOnOutsidePress")?;
    let escape: bool = value.get("dismissOnEscape")?;
    let exclude: Option<Class<'js, NativeNode>> = value.get("exclude")?;
    let leaving: bool = value.get("leaving")?;
    bridge.require_creation(ctx)?;
    let band = overlay_layer(ctx, &layer)?;
    let exclude = exclude.map(|node| {
        let handle = node.borrow().handle;
        bridge.registry.borrow().native(handle).map(|native| (handle, native)).map_err(|e| host_error(ctx, e))
    }).transpose()?;
    Ok(dismiss::Options { band, outside, escape, exclude, leaving })
}

fn overlay_layer(ctx: &Ctx<'_>, layer: &str) -> rquickjs::Result<zgui::view::OverlayLayer> {
    match layer {
        "content" => Ok(zgui::view::OverlayLayer::Content),
        "popover" => Ok(zgui::view::OverlayLayer::Popover),
        "modal" => Ok(zgui::view::OverlayLayer::Modal),
        "toast" => Ok(zgui::view::OverlayLayer::Toast),
        _ => Err(Exception::throw_type(ctx, "unsupported native overlay layer")),
    }
}

fn parse_selection_offset(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> rquickjs::Result<usize> {
    let Some(number) = value.as_number() else {
        return Err(Exception::throw_type(ctx, &format!("selection {name} offset must be a finite number")));
    };
    if !number.is_finite() {
        return Err(Exception::throw_range(ctx, &format!("selection {name} offset must be a finite number")));
    }
    if number <= 0.0 {
        return Ok(0);
    }
    Ok(number.trunc().min(usize::MAX as f64) as usize)
}

fn host_error(ctx: &Ctx<'_>, error: BridgeError) -> rquickjs::Error {
    Exception::throw_type(ctx, &error.to_string())
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use js_runtime::{JsRuntime, RuntimeLimits};
    use zgui::{
        geom::{DevicePx, Size},
        view::{DomHandle, ElementName, HostHandle, ObservedValue, stub::StubHost},
    };
    use zgui_dom::Document;
    use zgui_view_dom::DocumentDom;

    #[test]
    fn notification_turn_updates_two_regions_and_a_fault_revokes_both() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let group = Rc::new(BridgeGroup::new());
        group.run(engine.turn(), |js| js.evaluate_script("globalThis.__zgui = 'legacy'")).unwrap();

        let mut region = |id, api, root_key| {
            let document = Document::with_id(zgui_dom::DocumentId::new(id).expect("distinct fixture document"));
            let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(document))));
            let dom = DomHandle::from_rc(backend.clone());
            let root = dom.create_element(ElementName::new("column"));
            dom.insert(backend.root_node(), root, None);
            let bridge = UiBridge::new(
                NodeRegistry::new(dom, root, 1, 1, 100),
                HostHandle::new(StubHost::default()),
                HostPort::queued(),
            );
            group.add(&bridge);
            engine.with_context(|ctx| {
                ctx.globals().set(api, bridge.api(&ctx)?)?;
                ctx.globals().set(root_key, bridge.root(&ctx)?)
            }).unwrap();
            (bridge, backend, root)
        };
        let (left, left_backend, left_root) = region(0, "left", "leftRoot");
        let (right, _, _) = region(1, "right", "rightRoot");
        group.run(engine.turn(), |js| js.evaluate_script(r#"
            if (__zgui !== 'legacy') throw Error('region API changed the global');
            const a = left.createTextNode('a');
            const b = right.createTextNode('b');
            let rejected = false;
            try { right.insertNode(rightRoot, a, null); }
            catch (error) { rejected = error.message.includes('another native document'); }
            if (!rejected) throw Error('accepted a node from a different region');
            left.insertNode(leftRoot, a, null);
            right.insertNode(rightRoot, b, null);
            left.observeGeometry(leftRoot, 'borderSize', () => {
                left.removeNode(leftRoot, a);
                right.removeNode(rightRoot, b);
            });
            'mounted';
        "#)).unwrap();
        let text = engine.evaluate_script("left.getTextContent(leftRoot) + ':' + right.getTextContent(rightRoot)").expect("read both mounted trees");
        assert_eq!(text, "a:b", "each region mounted its own text");

        left_backend.deliver(left_root, ObservedValue::BorderSize(Size::new(DevicePx(20.0), DevicePx(20.0))));
        assert!(left.flush_notification(engine.turn(), |js, cb| {
            js.with_context(|ctx| cb.call(&ctx))
        }).expect("deliver the left region's observation"), "the left observation was queued");
        engine.evaluate_script(r#"
            for (const [bridge, root, removed] of [[left, leftRoot, a], [right, rightRoot, b]]) {
                if (bridge.getTextContent(root) !== '') throw Error('region retained removed text');
                let stale = false;
                try { bridge.getTextContent(removed); } catch (error) { stale = error.message.includes('stale'); }
                if (!stale) throw Error('removed handle survived the shared turn');
            }
            'detached';
        "#).expect("both registries finalized their detachments");

        let err = right.run_turn(engine.turn(), |_, js| js.evaluate_script(r#"
            left.createTextNode('unattached');
            right.insertNode(rightRoot, right.createTextNode('attached'), null);
            throw Error('region turn failed');
        "#)).unwrap_err();
        assert!(err.message.contains("region turn failed"), "the original failure survived: {err}");
        assert!(left.is_disposed() && right.is_disposed(), "a single failing turn retired both bridges");
        assert_eq!((left.live_count(), right.live_count()), (0, 0), "fault retained native nodes");
        assert_eq!((left.wrapper_count(), right.wrapper_count()), (0, 0), "fault retained JS wrappers");
        assert_eq!(left.callback_count(), 0, "fault retained geometry callbacks");
    }

    #[test]
    fn inert_property_sets_ui_state_independently_and_rejects_non_booleans() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("create JS engine");
        let document = Rc::new(RefCell::new(Document::new()));
        let backend = Rc::new(DocumentDom::new(document.clone()));
        let dom = DomHandle::from_rc(backend.clone());
        let root = dom.create_element(ElementName::new("column"));
        dom.insert(backend.root_node(), root, None);
        let bridge = UiBridge::new(
            NodeRegistry::new(dom, root, 1, 1, 32),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );
        engine.with_context(|ctx| {
            ctx.globals().set("__zgui", bridge.api(&ctx)?)?;
            ctx.globals().set("root", bridge.root(&ctx)?)
        }).expect("install bridge");

        assert_eq!(bridge.run_turn(engine.turn(), |_, js| js.evaluate_script(r#"
            const panel = __zgui.createElement("box"), child = __zgui.createElement("control");
            __zgui.insertNode(panel, child, null); __zgui.insertNode(root, panel, null);
            __zgui.setProperty(child, "ariaHidden", true); __zgui.setProperty(panel, "inert", true);
            globalThis.__panel = panel; globalThis.__child = child;
            let threw = false; try { __zgui.setProperty(panel, "inert", "yes"); } catch { threw = true; }
            String(threw)
        "#)).unwrap(), "true");

        let child_native = engine.with_context(|ctx| {
            let child: Class<NativeNode> = ctx.globals().get("__child")?;
            bridge.resolve_native_node(&ctx, &child)
        }).unwrap();
        assert!(bridge.is_native_node_effectively_inert(child_native));
        {
            let idx = backend.live_index_of(child_native).unwrap();
            let doc = document.borrow();
            let key = doc.store().key_of(idx);
            assert!(doc.store().is_effectively_inert(key));
            assert!(!doc.store().core(idx).ui_state().contains(zgui::vocab::UiState::DISABLED));
            assert!(doc.store().columns().semantics.get(key).and_then(|s| s.as_deref()).unwrap().flags.contains(zgui::vocab::SemanticFlags::HIDDEN));
        }

        bridge.run_turn(engine.turn(), |_, js| js.evaluate_script(
            r#"__zgui.setProperty(__panel, "inert", false); __zgui.setProperty(__panel, "inert", true); __zgui.setProperty(__panel, "inert", null); __zgui.setProperty(__panel, "inert", undefined); 'ok'"#
        )).unwrap();
        assert!(!bridge.is_native_node_effectively_inert(child_native));
        bridge.dispose();
    }

    #[test]
    fn bridge_turn_batches_writes_passively_and_preserves_untouched_surfaces() {
        let mut engine = JsRuntime::new(RuntimeLimits::default())
            .expect("create JS runtime");
        let doc_a = Rc::new(RefCell::new(Document::new()));
        let dom_a = Rc::new(DocumentDom::new(Rc::clone(&doc_a)));
        let root_a = dom_a.root_node();
        let bridge_a = UiBridge::new(
            NodeRegistry::new(DomHandle::from_rc(Rc::clone(&dom_a) as Rc<dyn zgui::view::Dom>), root_a, 1, 1, 32),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );

        let doc_b = Rc::new(RefCell::new(Document::new()));
        let dom_b = Rc::new(DocumentDom::new(Rc::clone(&doc_b)));
        let root_b = dom_b.root_node();
        let bridge_b = UiBridge::new(
            NodeRegistry::new(DomHandle::from_rc(Rc::clone(&dom_b) as Rc<dyn zgui::view::Dom>), root_b, 1, 1, 32),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );

        let group = Rc::new(BridgeGroup::new());
        group.add(&bridge_a);
        group.add(&bridge_b);
        engine
            .with_context(|ctx| {
                ctx.globals().set("__zgui", bridge_a.api(&ctx)?)?;
                ctx.globals().set("rootA", bridge_a.root(&ctx)?)
            })
            .expect("install bridge");
        doc_a.borrow().take_redraw_request();
        doc_b.borrow().take_redraw_request();

        // Read-only turn must request zero redraws on both surfaces.
        group
            .run(engine.turn(), |js| js.evaluate_script("'ok'"))
            .expect("read-only turn");
        assert!(!doc_a.borrow().redraw_requested(), "read-only turn must not request redraw on A");
        assert!(!doc_b.borrow().redraw_requested(), "read-only turn must not request redraw on B");

        // Mutating only surface A defers close_batch until turn completion and keeps B untouched.
        let saw_mid_turn_redraw = Cell::new(true);
        group
            .run(engine.turn(), |js| {
                let res = js.evaluate_script(
                    r#"
                    const box = __zgui.createElement("box");
                    __zgui.insertNode(rootA, box, null);
                    __zgui.setProperty(box, "class", "card");
                    'ok'
                    "#,
                );
                saw_mid_turn_redraw.set(doc_a.borrow().redraw_requested());
                res
            })
            .expect("mutating turn");
        assert!(
            !saw_mid_turn_redraw.get(),
            "edits inside a Bridge turn must stay batched until the turn completes"
        );
        assert!(
            doc_a.borrow().take_redraw_request(),
            "closing a mutating Bridge turn must emit one redraw request on A"
        );
        assert!(
            !doc_b.borrow().redraw_requested(),
            "untouched surface B in BridgeGroup must receive zero redraw requests"
        );

        group.dispose();
    }

    #[test]
    fn integer_ids_and_binary_canvas_fast_paths() {
        use std::rc::Rc;
        use js_runtime::{JsRuntime, RuntimeLimits};
        use zgui::view::{DocumentId, Dom as _, DomHandle, ElementName, HostHandle, stub::{StubDom, StubHost}};

        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("js runtime");
        let dom = Rc::new(StubDom::new(DocumentId::new(1).expect("doc id")));
        let root = dom.create_element(ElementName::new("box"));
        let bridge = UiBridge::new(
            NodeRegistry::new(DomHandle::from_rc(Rc::clone(&dom) as Rc<dyn zgui::view::Dom>), root, 1, 1, 64),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );
        engine
            .with_context(|ctx| {
                bridge.install(&ctx)?;
                ctx.globals().set("root", bridge.root(&ctx)?)
            })
            .expect("install");

        let out = bridge
            .run_turn(engine.turn(), |_turn, js| {
                js.evaluate_script(
                    r#"
                    const row = __zgui.createElementId(1);
                    __zgui.insertNode(root, row, null);
                    __zgui.setPropertyId(row, 0, "item-row");
                    __zgui.setPropertyId(row, 9, true);
                    const vec = __zgui.createElementId(11);
                    __zgui.insertNode(row, vec, null);
                    const scene = __zgui.createCanvasScene();
                    __zgui.setPropertyId(vec, 39, scene);
                    // Build a minimal ZCV1 binary buffer: 1 filled rect (10, 20, 30, 40) RGBA(255,0,128,255)
                    const buf = new Uint8Array(8 + 2 + 16 + 5);
                    const dv = new DataView(buf.buffer);
                    buf.set([0x5a, 0x43, 0x56, 0x31], 0);
                    dv.setUint32(4, 1, true);
                    buf[8] = 0; // rect
                    buf[9] = 1; // has_fill
                    dv.setFloat32(10, 10, true);
                    dv.setFloat32(14, 20, true);
                    dv.setFloat32(18, 30, true);
                    dv.setFloat32(22, 40, true);
                    buf[26] = 0; // solid brush
                    buf.set([255, 0, 128, 255], 27);
                    scene.update(buf, new Float32Array([1, 0, 0, 1, 5, 6]));
                    let badId = false;
                    try { __zgui.setPropertyId(row, 999, "x"); } catch { badId = true; }
                    let badMagic = false;
                    try { scene.update(new Uint8Array([0, 0, 0, 0, 0, 0, 0, 0])); } catch { badMagic = true; }
                    scene.dispose();
                    `${badId}:${badMagic}`
                    "#,
                )
            })
            .expect("script ok");
        assert_eq!(out, "true:true");
        let row_native = dom.children(root)[0];
        assert_eq!(dom.classes(row_native), vec!["item-row"]);
        bridge.dispose();
    }
}
