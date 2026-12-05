//! Owner-thread native tree bridge. JavaScript sees branded objects, never native IDs.
//! A structural turn is one outermost JavaScript entry; pending removals expire at its end.
#![forbid(unsafe_code)]

mod api;
mod canvas;
mod dismiss;
pub mod dnd;
mod events;
mod focus;
mod geometry;
mod js;
mod properties;
pub mod registry;
mod scroll;

use js::{Array, Function, Global, L, Object, S, ToValue, Value, put};
use js_runtime::v8_helpers::{
    alloc_string, get_prop, throw_range_error, throw_reference_error, throw_type_error,
};
use js_runtime::{
    Brand, JsResult, PendingException, new_branded, read_brand, read_brand_with, try_read_brand,
    try_read_brand_with, v8,
};
use registry::{BridgeError, Handle, LargeChildrenWarning, NodeRegistry, Snapshot};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, VecDeque},
    fmt,
    marker::PhantomData,
    rc::{Rc, Weak},
    sync::Arc,
};
use zgui::platform::BackgroundBlurMode;

/// An opaque handle to a node in a specific session, generation and document.
#[derive(Debug)]
pub struct NativeNode {
    handle: Handle,
}

/// Decodes an authentic node wrapper. The owning bridge validates liveness separately.
pub fn decode_native_node(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<Rc<NativeNode>> {
    read_brand(s, value, Brand::NativeNode)
}

fn decode_native_node_handle(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<Handle> {
    read_brand_with::<NativeNode, Handle>(s, value, Brand::NativeNode, |node| node.handle)
}

fn try_decode_native_node_handle(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<Option<Handle>> {
    try_read_brand_with::<NativeNode, Handle>(s, value, Brand::NativeNode, |node| node.handle)
}

/// Decodes a `NativeNode` wrapper without throwing a JS exception for non-nodes.
/// Preserves V8 execution termination as `Err(PendingException)`.
pub fn try_decode_native_node(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<Option<Rc<NativeNode>>> {
    if s.is_execution_terminating() {
        return Err(PendingException);
    }
    Ok(try_read_brand(s, value, Brand::NativeNode))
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

/// Monotonic cumulative counts of bridge and DOM work across turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkCounts {
    pub bridge_calls: u64,
    pub nodes_created: u64,
    pub nodes_removed: u64,
    pub bridges_entered: u64,
    pub docs_mutated: u64,
}

impl WorkCounts {
    /// Returns the per-field saturating delta from an earlier snapshot `base`.
    #[must_use]
    pub const fn saturating_sub(self, base: Self) -> Self {
        Self {
            bridge_calls: self.bridge_calls.saturating_sub(base.bridge_calls),
            nodes_created: self.nodes_created.saturating_sub(base.nodes_created),
            nodes_removed: self.nodes_removed.saturating_sub(base.nodes_removed),
            bridges_entered: self.bridges_entered.saturating_sub(base.bridges_entered),
            docs_mutated: self.docs_mutated.saturating_sub(base.docs_mutated),
        }
    }

    /// Accumulates `other` into `self` using saturating addition.
    pub fn saturating_add_assign(&mut self, other: Self) {
        self.bridge_calls = self.bridge_calls.saturating_add(other.bridge_calls);
        self.nodes_created = self.nodes_created.saturating_add(other.nodes_created);
        self.nodes_removed = self.nodes_removed.saturating_add(other.nodes_removed);
        self.bridges_entered = self.bridges_entered.saturating_add(other.bridges_entered);
        self.docs_mutated = self.docs_mutated.saturating_add(other.docs_mutated);
    }
}

struct DeferredEvent {
    id: u64,
    snapshot: events::EventSnapshot,
}

enum QueuedNotification {
    Event(DeferredEvent),
    Geometry {
        id: u64,
        value: zgui::view::ObservedValue,
        scale: f32,
    },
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
    pub fn call<'js>(self, ctx: &mut S<'js, '_>) -> JsResult<()> {
        match self.payload {
            DispatchPayload::LiveEvent {
                id,
                snapshot,
                grant,
                apply,
            } => {
                let snapshot = snapshot.take().expect("live event snapshot consumed twice");
                self.bridge
                    .invoke_snapshot(ctx, id, snapshot, grant, Some(apply))
            }
            DispatchPayload::QueuedEvent(event) => {
                self.bridge
                    .invoke_snapshot(ctx, event.id, event.snapshot, None, None)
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
    pub fn root<'js>(&self, ctx: &mut S<'js, '_>) -> JsResult<Object<'js>> {
        self.bridge.root(ctx)
    }

    /// Drains one queued notification inside this active structural turn.
    /// Returns `Ok(false)` if the internal queue is empty or disposed.
    pub fn flush_notification<'js>(&self, ctx: &mut S<'js, '_>) -> JsResult<bool> {
        let item = self.bridge.pending.borrow_mut().pop_front();
        let Some(item) = item else {
            return Ok(false);
        };
        match item {
            QueuedNotification::Event(event) => {
                self.bridge
                    .invoke_snapshot(ctx, event.id, event.snapshot, None, None)?;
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
        self.bridge
            .user_gesture_depth
            .set(self.bridge.user_gesture_depth.get().saturating_sub(1));
        if let Some(group) = &self.group {
            group
                .user_gesture_depth
                .set(group.user_gesture_depth.get().saturating_sub(1));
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
    bridges_entered: Cell<u64>,
    docs_mutated: Cell<u64>,
    retired_work: Cell<WorkCounts>,
}

impl fmt::Debug for BridgeGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeGroup").finish_non_exhaustive()
    }
}

impl BridgeGroup {
    /// Creates an empty turn boundary, usable before the first mount region opens.
    pub fn new() -> Self {
        Self::default()
    }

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
        let warning = bridges
            .iter()
            .find_map(|bridge| bridge.registry.borrow_mut().large_children_warning())?;
        self.large_children_warnings.set(false);
        for bridge in &*bridges {
            bridge
                .registry
                .borrow_mut()
                .disable_large_children_warnings();
        }
        Some(warning)
    }

    /// Whether a user-initiated input event handler is currently executing in this group.
    pub fn in_user_gesture(&self) -> bool {
        self.user_gesture_depth.get() > 0
    }

    /// Consumes the innermost unmasked physical gesture grant, if any live gesture handler is
    /// currently on top of the active dispatch stack.
    #[must_use]
    pub fn take_active_gesture_grant(
        &self,
    ) -> Option<(zgui::view::DocumentId, zgui::platform::InputGrant)> {
        take_grant_from_stack(&self.grant_stack.borrow())
    }

    /// Returns monotonic cumulative work counts across all current and removed member bridges.
    #[must_use]
    pub fn work_counts(&self) -> WorkCounts {
        let mut total = self.retired_work.get();
        total.bridges_entered = total
            .bridges_entered
            .saturating_add(self.bridges_entered.get());
        total.docs_mutated = total.docs_mutated.saturating_add(self.docs_mutated.get());
        for bridge in self.bridges.borrow().iter() {
            total.saturating_add_assign(bridge.local_work_counts());
        }
        total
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
        assert!(
            !bridge.active.get() && !bridge.disposed.get(),
            "bridge must be live and idle"
        );
        assert!(
            bridge.group.borrow().upgrade().is_none(),
            "bridge already belongs to a group"
        );
        if self.large_children_warnings.get() && !lock_surface {
            bridge
                .registry
                .borrow_mut()
                .enable_large_children_warnings();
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
        if let Some(index) = bridges
            .iter()
            .position(|member| std::ptr::eq(member.as_ref(), bridge))
        {
            // Fold removed bridge counts once so `work_counts()` stays monotonic when
            // dynamic shell surfaces close mid-step.
            let mut retired = self.retired_work.get();
            retired.saturating_add_assign(bridge.local_work_counts());
            self.retired_work.set(retired);
            *bridge.group.borrow_mut() = Weak::new();
            bridge
                .registry
                .borrow_mut()
                .disable_large_children_warnings();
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
    pub fn run<J, T, E>(
        &self,
        mut js: J,
        action: impl FnOnce(&mut J) -> Result<T, E>,
    ) -> Result<T, E> {
        self.execute_turn(|| action(&mut js))
    }

    /// Prevents new tree resources from being allocated in any current member.
    pub fn begin_stop(&self) {
        for bridge in &*self.bridges.borrow() {
            bridge.begin_stop();
        }
    }

    /// Revokes all current regions and releases their persistent JavaScript roots.
    pub fn dispose(&self) {
        self.grant_stack.borrow_mut().clear();
        self.doms_dirty.set(true);
        if let Ok(mut doms) = self.cached_doms.try_borrow_mut() {
            doms.clear();
            self.cached_live_bridges.set(0);
        }
        for bridge in &*self.bridges.borrow() {
            bridge.dispose();
        }
    }

    fn execute_turn<T, E>(&self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let bridges = self.bridges.borrow();
        assert!(!self.active.replace(true), "nested bridge group entry");
        let mut guard = GroupActiveGuard {
            active: &self.active,
            entered: &[],
        };
        let mut live_bridges = 0usize;
        for (index, bridge) in bridges.iter().enumerate() {
            assert!(!bridge.active.replace(true), "nested bridge entry");
            guard.entered = &bridges[..=index];
            if !bridge.disposed.get() {
                bridge.registry.borrow_mut().begin_turn();
                live_bridges += 1;
            }
        }
        self.bridges_entered.set(
            self.bridges_entered
                .get()
                .saturating_add(live_bridges as u64),
        );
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
        let (result, mutated) = {
            let doms = self.cached_doms.borrow();
            batch_doms(&doms, || {
                let result = action();
                if result.is_err()
                    || bridges
                        .iter()
                        .any(|bridge| bridge.overflowed.get() || bridge.panicked.get())
                {
                    self.dispose();
                } else {
                    for bridge in bridges.iter().filter(|bridge| !bridge.disposed.get()) {
                        bridge.finish_turn();
                    }
                }
                result
            })
        };
        self.docs_mutated
            .set(self.docs_mutated.get().saturating_add(mutated));
        if self.doms_dirty.get() {
            self.cached_doms.borrow_mut().clear();
            self.cached_live_bridges.set(0);
        }
        result
    }
}

fn batch_doms<R>(doms: &[zgui::view::DomHandle], body: impl FnOnce() -> R) -> (R, u64) {
    if let Some((first, rest)) = doms.split_first() {
        let before = first.revision();
        let (result, mutated) = first.batch_writes(|| batch_doms(rest, body));
        (
            result,
            mutated.saturating_add(u64::from(first.revision() != before)),
        )
    } else {
        (body(), 0)
    }
}

impl Drop for BridgeGroup {
    fn drop(&mut self) {
        self.dispose();
    }
}

struct GroupActiveGuard<'a> {
    active: &'a Cell<bool>,
    entered: &'a [Rc<UiBridge>],
}

impl Drop for GroupActiveGuard<'_> {
    fn drop(&mut self) {
        for bridge in self.entered {
            bridge.active.set(false);
        }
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
    exposed: Vec<ExposedNode>,
    strict_style_error: Option<StyleDiagnostic>,
}

enum ExposedNode {
    Fresh(usize),
    Reuse(usize),
}

type Subscribers = RefCell<BTreeMap<u64, Global<v8::Function>>>;

/// Owner of one native mount region. V8 roots are released at disposal or isolate teardown.
pub struct UiBridge {
    self_weak: Weak<Self>,
    binding: OnceCell<api::IsolateBinding>,
    registry: RefCell<NodeRegistry>,
    host: zgui::view::HostHandle,
    port: HostPort,
    wrappers: RefCell<FxHashMap<u64, Global<v8::Object>>>,
    properties: RefCell<properties::Properties>,
    templates: RefCell<Vec<Rc<CompiledTemplate>>>,
    options: BridgeOptions,
    reduced_motion: Cell<bool>,
    reduced_motion_subscribers: Subscribers,
    next_reduced_motion_id: Cell<u64>,
    background_blur_mode: Cell<BackgroundBlurMode>,
    blur_support_subscribers: Subscribers,
    blur_mode_subscribers: Subscribers,
    next_background_blur_id: Cell<u64>,
    caps_lock: Cell<bool>,
    caps_lock_subscribers: Subscribers,
    next_caps_lock_id: Cell<u64>,
    style_diagnostics: RefCell<Vec<StyleDiagnostic>>,
    stylesheets: RefCell<Vec<(String, String)>>,
    stylesheet_install_deferred: Cell<bool>,
    events: RefCell<events::Events>,
    dnd: RefCell<dnd::DndListeners>,
    event_dispatcher: EventDispatcher,
    event_invoker: RefCell<Option<Global<v8::Function>>>,
    geometry: RefCell<geometry::Geometry>,
    geometry_dispatcher: GeometryDispatcher,
    focus_traps: RefCell<focus::FocusTraps>,
    dismissals: RefCell<dismiss::Dismissals>,
    scroll_locks: RefCell<scroll::ScrollLocks>,
    canvas_scenes: RefCell<canvas::CanvasScenes>,
    pending: RefCell<VecDeque<QueuedNotification>>,
    wakes: Cell<usize>,
    overflowed: Cell<bool>,
    panicked: Cell<bool>,
    group: RefCell<Weak<BridgeGroup>>,
    active: Cell<bool>,
    user_gesture_depth: Cell<u32>,
    grant_stack: RefCell<Vec<GrantStackEntry>>,
    stopping: Cell<bool>,
    disposed: Cell<bool>,
    bridge_calls: Cell<u64>,
    bridges_entered: Cell<u64>,
    docs_mutated: Cell<u64>,
}

impl UiBridge {
    /// Uses the host for this registry's native document and binds internal dispatchers
    /// to `port`. Editable values always go through its editing API, never reconciled text.
    pub fn new(registry: NodeRegistry, host: zgui::view::HostHandle, port: HostPort) -> Rc<Self> {
        Self::new_with_options(registry, host, port, BridgeOptions::default())
    }

    pub fn new_with_options(
        registry: NodeRegistry,
        host: zgui::view::HostHandle,
        port: HostPort,
        options: BridgeOptions,
    ) -> Rc<Self> {
        let dom = registry.dom_handle();
        let root_native = registry
            .native(registry.root())
            .expect("the session root is a live native node");
        let limit = registry.node_limit();
        let events = RefCell::new(events::Events::new(dom.clone()));
        let geometry = RefCell::new(geometry::Geometry::new(
            dom.clone(),
            root_native,
            host.clone(),
            limit.saturating_mul(4),
        ));
        let focus_traps = RefCell::new(focus::FocusTraps::new(limit));
        let dismissals = RefCell::new(dismiss::Dismissals::new(dom.clone(), root_native, limit));
        let canvas_scenes = RefCell::new(canvas::CanvasScenes::new(dom.clone()));
        let scroll_locks = RefCell::new(scroll::ScrollLocks::new(
            dom,
            root_native,
            host.clone(),
            limit,
        ));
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
                self_weak: weak.clone(),
                binding: OnceCell::new(),
                registry: RefCell::new(registry),
                host,
                port,
                wrappers: RefCell::default(),
                properties: RefCell::new(properties::Properties::default()),
                templates: RefCell::new(Vec::new()),
                options,
                reduced_motion: Cell::new(options.reduced_motion),
                reduced_motion_subscribers: Subscribers::default(),
                next_reduced_motion_id: Cell::new(1),
                background_blur_mode: Cell::new(options.background_blur_mode),
                blur_support_subscribers: Subscribers::default(),
                blur_mode_subscribers: Subscribers::default(),
                next_background_blur_id: Cell::new(1),
                caps_lock: Cell::new(false),
                caps_lock_subscribers: Subscribers::default(),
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
                panicked: Cell::new(false),
                group: RefCell::new(Weak::new()),
                active: Cell::new(false),
                user_gesture_depth: Cell::new(0),
                grant_stack: RefCell::new(Vec::new()),
                stopping: Cell::new(false),
                disposed: Cell::new(false),
                bridge_calls: Cell::new(0),
                bridges_entered: Cell::new(0),
                docs_mutated: Cell::new(0),
            }
        })
    }

    /// Drains styling diagnostics for the host's structured diagnostic stream.
    pub fn take_style_diagnostics(&self) -> Vec<StyleDiagnostic> {
        std::mem::take(&mut *self.style_diagnostics.borrow_mut())
    }

    /// Returns mount-generated stylesheet candidates for validation outside the JS entry.
    pub fn stylesheet_candidates(&self) -> Vec<(String, String)> {
        self.stylesheets
            .borrow()
            .iter()
            .map(|(name, css)| (name.clone(), css.clone()))
            .collect()
    }

    /// Installs all admitted mount-generated sheets and enables ordinary queued updates.
    pub fn arm_stylesheets(&self) {
        if !self.stylesheet_install_deferred.get() {
            return;
        }
        for (name, css) in self.stylesheet_candidates() {
            self.host.install_stylesheet(&name, &css);
        }
        self.stylesheet_install_deferred.set(false);
    }

    fn style_result<T>(
        &self,
        ctx: &mut S<'_, '_>,
        result: Result<T, StyleDiagnostic>,
    ) -> JsResult<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(diagnostic) => {
                let fail = self.options.strict_styles;
                let message = fail.then(|| format!("{}: {}", diagnostic.code, diagnostic.message));
                self.style_diagnostics.borrow_mut().push(diagnostic);
                if let Some(message) = message {
                    Err(throw_type_error(ctx, &message))
                } else {
                    Ok(None)
                }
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
        let turn = BridgeTurn {
            bridge: self,
            _marker: PhantomData,
        };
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
                self.execute_turn(|| {
                    enter(
                        &mut js,
                        BridgeCallback {
                            bridge: self,
                            payload,
                        },
                    )
                })?;
            }
            QueuedNotification::Geometry { id, value, scale } => {
                let mut slot = Some(value);
                let payload = DispatchPayload::Geometry {
                    id,
                    slot: &mut slot,
                    scale,
                };
                self.execute_turn(|| {
                    enter(
                        &mut js,
                        BridgeCallback {
                            bridge: self,
                            payload,
                        },
                    )
                })?;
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
        self.bridges_entered
            .set(self.bridges_entered.get().saturating_add(1));
        let before = dom.revision();
        let result = dom.batch_writes(|| {
            let result = action();
            drop(guard);
            if result.is_err()
                || self.disposed.get()
                || self.overflowed.get()
                || self.panicked.get()
            {
                self.dispose();
            } else {
                self.finish_turn();
            }
            result
        });
        if dom.revision() != before {
            self.docs_mutated
                .set(self.docs_mutated.get().saturating_add(1));
        }
        result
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
        self.release_nodes(&invalid);
    }

    fn discard_unpublished(&self, root: Handle) {
        let invalid = self.registry.borrow_mut().discard_unpublished(root);
        self.release_nodes(&invalid);
    }

    fn release_nodes(&self, invalid: &[Handle]) {
        if !invalid.is_empty() {
            for callback in self.dismissals.borrow_mut().remove_nodes(invalid) {
                self.events.borrow_mut().remove_callback(callback);
            }
            self.geometry.borrow_mut().remove_nodes(invalid);
            self.scroll_locks.borrow_mut().remove_nodes(invalid);
            self.canvas_scenes.borrow_mut().remove_nodes(invalid);
            let traps = self.focus_traps.borrow_mut().remove_nodes(invalid);
            for trap in traps {
                drop(trap);
            }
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

    pub(crate) fn record_bridge_call(&self) {
        self.bridge_calls
            .set(self.bridge_calls.get().saturating_add(1));
    }

    fn local_work_counts(&self) -> WorkCounts {
        let registry = self.registry.borrow();
        WorkCounts {
            bridge_calls: self.bridge_calls.get(),
            nodes_created: registry.nodes_created(),
            nodes_removed: registry.nodes_removed(),
            bridges_entered: self.bridges_entered.get(),
            docs_mutated: self.docs_mutated.get(),
        }
    }

    /// Returns monotonic cumulative work counts recorded on this bridge.
    #[must_use]
    pub fn work_counts(&self) -> WorkCounts {
        self.local_work_counts()
    }

    pub fn live_count(&self) -> usize {
        self.registry.borrow().live_count()
    }
    pub fn wrapper_count(&self) -> usize {
        self.wrappers.borrow().len()
    }
    pub fn is_disposed(&self) -> bool {
        self.disposed.get()
    }
    pub fn callback_count(&self) -> usize {
        self.events.borrow().len() + self.geometry.borrow().len() + self.dnd.borrow().len()
    }

    /// Resolves a branded `NativeNode` owned by this bridge into its native `NodeId`.
    pub fn resolve_native_node(
        &self,
        ctx: &mut S<'_, '_>,
        node: &NativeNode,
    ) -> JsResult<zgui::view::NodeId> {
        self.registry
            .borrow()
            .native(node.handle)
            .map_err(|e| throw_reference_error(ctx, &e.to_string()))
    }

    /// Resolves a node without entering JavaScript, reporting ownership/liveness failures.
    pub fn resolve_owned_native_node(
        &self,
        node: &NativeNode,
    ) -> Result<zgui::view::NodeId, String> {
        if self.disposed.get() {
            return Err(BridgeError::Disposed.to_string());
        }
        self.registry
            .borrow()
            .native(node.handle)
            .map_err(|e| e.to_string())
    }

    /// Returns whether `node`, any of its ancestors, or any of its descendants in this bridge
    /// carries `secure` or `Role::PasswordInput`.
    pub fn has_secure_in_chain_or_subtree(&self, node: &NativeNode) -> Result<bool, BridgeError> {
        if self.disposed.get() {
            return Err(BridgeError::Disposed);
        }
        let registry = self.registry.borrow();
        let properties = self.properties.borrow();
        registry.any_token_in_chain_or_subtree(node.handle, |token, _native| {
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
    pub fn dnd_callback<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        native: zgui::view::NodeId,
        kind: dnd::DndEventKind,
    ) -> Option<Function<'js>> {
        if !self.is_bound_to(ctx) {
            return None;
        }
        self.dnd.borrow().callback(ctx, native, kind)
    }
    pub fn focus_trap_count(&self) -> usize {
        self.focus_traps.borrow().len()
    }
    pub fn scroll_lock_count(&self) -> usize {
        self.scroll_locks.borrow().len()
    }
    /// Returns the number of retained canvas scenes still owned by this session.
    pub fn canvas_scene_count(&self) -> usize {
        self.canvas_scenes.borrow().len()
    }

    /// Copies the attached live tree without entering JavaScript. The returned
    /// snapshot owns its records and holds no registry borrow during subsequent
    /// native queries. See [`NodeRegistry::snapshot`] for ordering and limits.
    pub fn snapshot(&self, max_nodes: usize) -> Snapshot {
        self.registry.borrow().snapshot(max_nodes)
    }

    /// Diagnostic changes need a fresh validation frame even without native DOM changes.
    pub fn metadata_revision(&self) -> u64 {
        self.registry.borrow().metadata_revision()
    }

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
        let Some(dispatch) = self
            .port
            .dispatch
            .as_ref()
            .filter(|_| self.can_dispatch_synchronously())
        else {
            return false;
        };
        match dispatch(BridgeStep {
            bridge: self,
            payload,
        }) {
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
        let payload = DispatchPayload::Geometry {
            id,
            slot: &mut value_slot,
            scale,
        };
        if !self.try_dispatch_synchronously(payload)
            && let Some(value) = value_slot.take()
        {
            self.enqueue(QueuedNotification::Geometry { id, value, scale });
        }
    }

    fn invoke_geometry_inner<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        id: u64,
        value: zgui::view::ObservedValue,
        scale: f32,
    ) -> JsResult<()> {
        self.require_turn(ctx)?;
        self.bind_isolate(ctx)?;
        let prepared = self.geometry.borrow_mut().prepare(ctx, id, value, scale)?;
        let Some((callback, measurement)) = prepared else {
            return Ok(());
        };
        let object = measurement.into_js(ctx)?;
        let _grant_scope = GrantScopeGuard::enter(self, None);
        js::call(ctx, callback, &[object.into()]).map(|_| ())
    }

    fn sync_geometry_attachment<'js>(&self, ctx: &mut S<'js, '_>) -> JsResult<()> {
        if !self.geometry.borrow().has_attachments() {
            return Ok(());
        }
        let changes = self
            .geometry
            .borrow()
            .attachment_changes(&self.registry.borrow());
        for id in changes {
            // Earlier callbacks may cancel a lease or mutate the tree before this one runs.
            let change =
                self.geometry
                    .borrow_mut()
                    .prepare_attachment(ctx, id, &self.registry.borrow());
            if let Some((callback, attached)) = change {
                let _grant_scope = GrantScopeGuard::enter(self, None);
                let attached = attached.to_value(ctx)?;
                js::call(ctx, callback, &[attached])?;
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
        ctx: &mut S<'js, '_>,
        callback: Function<'js>,
        event: Object<'js>,
    ) -> JsResult<()> {
        let invoker = {
            let invoker = self.event_invoker.borrow();
            if let Some(invoker) = invoker.as_ref() {
                self.bind_isolate(ctx)?;
                Some(L::new(ctx, invoker))
            } else {
                None
            }
        };
        if let Some(invoker) = invoker {
            js::call(ctx, invoker, &[callback.into(), event.into()]).map(|_| ())
        } else {
            js::call(ctx, callback, &[event.into()]).map(|_| ())
        }
    }

    fn invoke_snapshot<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        id: u64,
        snapshot: events::EventSnapshot,
        grant: Option<zgui::view::GestureGrant>,
        apply: Option<&mut dyn FnMut(events::DispatchControl)>,
    ) -> JsResult<()> {
        self.require_turn(ctx)?;
        self.bind_isolate(ctx)?;
        let (callback, dismiss) = {
            let events = self.events.borrow();
            (events.callback(ctx, id), events.is_dismiss(id))
        };
        let Some(callback) = callback else {
            return Ok(());
        };
        if dismiss {
            if let Some(reason) = snapshot.dismiss_reason() {
                let _grant_scope = GrantScopeGuard::enter(self, None);
                let reason = alloc_string(ctx, reason.name())?;
                js::call(ctx, callback, &[reason.into()])?;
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
        let (Some(target), Some(current)) = (target, current) else {
            return Ok(());
        };
        let target = self.wrap(ctx, target)?;
        let current = self.wrap(ctx, current)?;
        let (object, control) = snapshot.to_js(ctx, target, current, &self.self_weak)?;
        let _gesture = snapshot
            .is_user_gesture()
            .then(|| self.enter_user_gesture());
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
            || self
                .group
                .borrow()
                .upgrade()
                .is_some_and(|group| group.in_user_gesture())
    }

    fn enter_user_gesture(&self) -> GestureGuard<'_> {
        let group = self.group.borrow().upgrade();
        self.user_gesture_depth
            .set(self.user_gesture_depth.get().saturating_add(1));
        if let Some(group) = &group {
            group
                .user_gesture_depth
                .set(group.user_gesture_depth.get().saturating_add(1));
        }
        GestureGuard {
            bridge: self,
            group,
        }
    }

    /// Retiring owners may remove resources, but cannot allocate or register new work.
    pub fn begin_stop(&self) {
        self.stopping.set(true);
    }

    fn clear_v8_handles(&self) {
        // No native calls until every V8 root owned by this bridge has been released.
        self.wrappers.borrow_mut().clear();
        self.event_invoker.borrow_mut().take();
        self.events.borrow_mut().clear_v8_handles();
        self.dnd.borrow_mut().clear();
        self.geometry.borrow_mut().clear_v8_handles();
        self.reduced_motion_subscribers.borrow_mut().clear();
        self.blur_support_subscribers.borrow_mut().clear();
        self.blur_mode_subscribers.borrow_mut().clear();
        self.caps_lock_subscribers.borrow_mut().clear();

        js::catch_cleanup(|| self.dismissals.borrow_mut().clear());
        js::catch_cleanup(|| self.events.borrow_mut().clear_listeners());
        js::catch_cleanup(|| self.geometry.borrow_mut().clear_leases());
    }

    pub fn dispose(&self) {
        let stylesheets: Vec<String> = self
            .stylesheets
            .borrow_mut()
            .drain(..)
            .map(|(name, _)| name)
            .collect();
        for name in stylesheets {
            self.host.remove_stylesheet(&name);
        }
        self.clear_v8_handles();
        self.scroll_locks.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        let traps = self.focus_traps.borrow_mut().take_all();
        for trap in traps {
            drop(trap);
        }
        if !self.disposed.replace(true) {
            self.registry.borrow_mut().dispose();
        }
        self.canvas_scenes.borrow_mut().clear();
        self.grant_stack.borrow_mut().clear();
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
    pub fn set_reduced_motion(&self, ctx: &mut S<'_, '_>, value: bool) -> JsResult<bool> {
        if self.reduced_motion.get() == value {
            return Ok(false);
        }
        self.bind_isolate(ctx)?;
        self.reduced_motion.set(value);
        Self::notify_subscribers(ctx, &self.reduced_motion_subscribers, value)?;
        Ok(true)
    }

    /// Notifies JS subscribers of changes to the stored background blur mode.
    ///
    /// # Errors
    ///
    /// Propagates any JavaScript exception thrown by a subscriber callback.
    pub fn dispatch_background_blur_mode(
        &self,
        ctx: &mut S<'_, '_>,
        previous: BackgroundBlurMode,
    ) -> JsResult<()> {
        let mode = self.background_blur_mode.get();
        if mode != previous {
            self.bind_isolate(ctx)?;
            Self::notify_subscribers(ctx, &self.blur_mode_subscribers, mode.as_str())?;
            if mode.is_supported() != previous.is_supported() {
                Self::notify_subscribers(ctx, &self.blur_support_subscribers, mode.is_supported())?;
            }
        }
        Ok(())
    }

    fn notify_subscribers<'js>(
        ctx: &mut S<'js, '_>,
        subscribers: &Subscribers,
        value: impl ToValue<'js>,
    ) -> JsResult<()> {
        if subscribers.borrow().is_empty() {
            return Ok(());
        }
        let ids: Vec<_> = subscribers.borrow().keys().copied().collect();
        let value = value.to_value(ctx)?;
        for id in ids {
            let callback = subscribers.borrow().get(&id).map(|f| L::new(ctx, f));
            if let Some(callback) = callback {
                js::call(ctx, callback, &[value])?;
            }
        }
        Ok(())
    }

    fn blur_subscribers(&self, kind: BlurSubscriptionKind) -> &Subscribers {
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
    pub fn set_caps_lock(&self, ctx: &mut S<'_, '_>, value: bool) -> JsResult<bool> {
        if self.caps_lock.get() == value {
            return Ok(false);
        }
        self.bind_isolate(ctx)?;
        self.caps_lock.set(value);
        Self::notify_subscribers(ctx, &self.caps_lock_subscribers, value)?;
        Ok(true)
    }

    /// Number of currently active Caps Lock subscribers on this bridge.
    #[must_use]
    pub fn caps_lock_subscriber_count(&self) -> usize {
        self.caps_lock_subscribers.borrow().len()
    }

    fn require_turn(&self, ctx: &mut S<'_, '_>) -> JsResult<()> {
        if self.disposed.get() {
            return Err(throw_reference_error(ctx, "native session is disposed"));
        }
        if !self.active.get() {
            return Err(throw_type_error(
                ctx,
                "native mutation outside a structural turn",
            ));
        }
        Ok(())
    }

    fn require_creation(&self, ctx: &mut S<'_, '_>) -> JsResult<()> {
        self.require_turn(ctx)?;
        if self.stopping.get() {
            return Err(throw_reference_error(ctx, "native session is stopping"));
        }
        Ok(())
    }

    fn wrap<'js>(&self, ctx: &mut S<'js, '_>, handle: Handle) -> JsResult<Object<'js>> {
        self.registry
            .borrow()
            .native(handle)
            .map_err(|error| host_error(ctx, error))?;
        if let Some(wrapper) = self.wrappers.borrow().get(&handle.token()) {
            return Ok(L::new(ctx, wrapper));
        }
        self.wrap_fresh(ctx, handle)
    }

    /// Fast wrapper path for freshly allocated handles that cannot have an existing JS wrapper.
    fn wrap_fresh<'js>(&self, ctx: &mut S<'js, '_>, handle: Handle) -> JsResult<Object<'js>> {
        let object = new_branded(ctx, Brand::NativeNode, NativeNode { handle })?;
        self.wrappers
            .borrow_mut()
            .insert(handle.token(), Global::new(ctx, object));
        Ok(object)
    }

    fn apply_named_property<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        handle: Handle,
        name: &str,
        value: Value<'js>,
    ) -> JsResult<()> {
        self.require_turn(ctx)?;
        if name == zgui::vocab::prop::drawing::CANVAS {
            return canvas::bind(self, ctx, handle, value);
        }
        if name.starts_with("on") {
            if !value.is_null() && !value.is_undefined() {
                self.require_creation(ctx)?;
            }
            let native = self
                .registry
                .borrow()
                .native(handle)
                .map_err(|e| host_error(ctx, e))?;
            if let Some(dnd_kind) = dnd::DndEventKind::parse(name) {
                return self
                    .dnd
                    .borrow_mut()
                    .set(ctx, handle, native, dnd_kind, value);
            }
            let event = events::event_property(ctx, name)?;
            return self.events.borrow_mut().set(
                ctx,
                handle,
                native,
                event,
                value,
                self.event_dispatcher.clone(),
            );
        }
        if let Some(relation) = properties::ScalarRelation::parse(name) {
            let target_handle = scalar_relation_handle(ctx, name, value)?;
            let (dom, native, target_native) = {
                let registry = self.registry.borrow();
                let source_native = registry.native(handle).map_err(|e| host_error(ctx, e))?;
                if registry.is_text(handle).map_err(|e| host_error(ctx, e))? {
                    return Err(throw_type_error(
                        ctx,
                        &format!("{name} cannot be set on a raw text node"),
                    ));
                }
                let target_native = match target_handle {
                    Some(target) => {
                        let native = registry.native(target).map_err(|e| host_error(ctx, e))?;
                        if registry.is_text(target).map_err(|e| host_error(ctx, e))? {
                            return Err(throw_type_error(
                                ctx,
                                &format!("{name} target cannot be a raw text node"),
                            ));
                        }
                        Some(zgui::vocab::NodeId(native.as_u64()))
                    }
                    None => None,
                };
                (registry.dom_handle(), source_native, target_native)
            };
            let mutation = properties::Mutation::ScalarRelation(relation, target_native);
            let result = self
                .properties
                .borrow_mut()
                .apply(&dom, native, handle.token(), mutation);
            self.style_result(ctx, result)?;
            return Ok(());
        }
        if let Some(relation) = properties::Relation::parse(name) {
            if matches!(relation, properties::Relation::PopupFor) && value.is_array() {
                return Err(throw_type_error(
                    ctx,
                    "ariaPopupFor requires a native node, null, or undefined",
                ));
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
                (
                    registry.dom_handle(),
                    registry.native(handle).map_err(|e| host_error(ctx, e))?,
                    properties::Mutation::Relation(relation, targets),
                )
            };
            let result = self
                .properties
                .borrow_mut()
                .apply(&dom, native, handle.token(), mutation);
            self.style_result(ctx, result)?;
            return Ok(());
        }
        let parsed = properties::Mutation::parse(ctx, name, value)?;
        self.require_turn(ctx)?;
        let Some(mutation) = self.style_result(ctx, parsed)? else {
            return Ok(());
        };
        if matches!(&mutation, properties::Mutation::Attribute("src", Some(_))) {
            self.require_creation(ctx)?;
        }
        if let properties::Mutation::TestId(value) = mutation {
            return self
                .registry
                .borrow_mut()
                .set_test_id(handle, value)
                .map_err(|error| host_error(ctx, error));
        }
        if let properties::Mutation::Attribute("data-zgui-source", value) = mutation {
            let (dom, native) = {
                let registry = self.registry.borrow();
                (
                    registry.dom_handle(),
                    registry
                        .native(handle)
                        .map_err(|error| host_error(ctx, error))?,
                )
            };
            dom.set_attribute(
                native,
                zgui::view::AttrName::new("data-zgui-source"),
                value.as_deref(),
            );
            self.registry
                .borrow_mut()
                .record_dev_source(handle.token(), value);
            return Ok(());
        }
        let (dom, native) = {
            let registry = self.registry.borrow();
            if mutation.requires_editable() {
                registry
                    .require_editable(handle)
                    .map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Attribute("src", _)) {
                registry
                    .require_image(handle)
                    .map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Attribute("secure", _)) {
                registry
                    .require_field(handle)
                    .map_err(|e| host_error(ctx, e))?;
            }
            if matches!(mutation, properties::Mutation::Drawing(_, _)) {
                registry
                    .require_vector(handle)
                    .map_err(|e| host_error(ctx, e))?;
            }
            (
                registry.dom_handle(),
                registry.native(handle).map_err(|e| host_error(ctx, e))?,
            )
        };
        let result = self
            .properties
            .borrow_mut()
            .apply(&dom, native, handle.token(), mutation);
        let value = self.style_result(ctx, result)?.flatten();
        // Native editing can notify listeners; release all registry/property
        // borrows before entering the host.
        if let Some(value) = value {
            self.host.set_value(native, &value);
        }
        Ok(())
    }

    pub fn root<'js>(&self, ctx: &mut S<'js, '_>) -> JsResult<Object<'js>> {
        self.bind_isolate(ctx)?;
        let handle = self.registry.borrow().root();
        self.wrap(ctx, handle)
    }

    /// Installs the private host contract globally for a single-region frontend.
    pub fn install<'js>(self: &Rc<Self>, ctx: &mut S<'js, '_>) -> JsResult<()> {
        let global = ctx.get_current_context().global(ctx);
        put!(ctx, global, "__zgui", self.api(ctx)?)
    }

    /// Mount layer or lock content against this document without changing the primary bridge.
    ///
    /// # Errors
    ///
    /// Returns an error outside a bridge turn, if mounting throws, or if no disposer is returned.
    pub fn mount_shell_region<'js>(
        self: &Rc<Self>,
        ctx: &mut S<'js, '_>,
        attach: Function<'js>,
    ) -> JsResult<Function<'js>> {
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
        ctx: &mut S<'js, '_>,
        attach: Function<'js>,
        api: Object<'js>,
    ) -> JsResult<Function<'js>> {
        self.require_turn(ctx)?;
        let root = self.root(ctx)?;
        let dispose = js::call(ctx, attach, &[root.into(), api.into()])?;
        Function::try_from(dispose)
            .map_err(|_| throw_type_error(ctx, "shell region attach must return a disposer"))
    }

    fn finish_constructed_element<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        handle: Handle,
        dom: &zgui::view::DomHandle,
        native: zgui::view::NodeId,
        props: Option<Object<'js>>,
    ) -> JsResult<Object<'js>> {
        let result = (|| {
            if let Some(props) = props {
                self.apply_static_props_object(ctx, handle, dom, native, props)?;
            }
            self.wrap_fresh(ctx, handle)
        })();
        if result.is_err() {
            self.discard_unpublished(handle);
        }
        result
    }

    fn apply_static_props_object<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        handle: Handle,
        dom: &zgui::view::DomHandle,
        native: zgui::view::NodeId,
        props: Object<'js>,
    ) -> JsResult<()> {
        let keys = js::own_enumerable_keys(ctx, props)?;
        self.require_creation(ctx)?;
        for i in 0..keys.length() {
            let key = js::index(ctx, keys, i)?;
            let value = props.get(ctx, key).ok_or(PendingException)?;
            self.require_creation(ctx)?;
            let key = js::string(ctx, key, "expected a property name")?;
            match key.as_str() {
                "children" => continue,
                "class" | "__zguiClass" => {
                    let class_value = js::optional(ctx, value, |ctx, value| {
                        js::string(ctx, value, "expected a string")
                    })?
                    .map(Arc::<str>::from);
                    let attr = if key == "class" {
                        "class"
                    } else {
                        "__zguiClass"
                    };
                    let result = self.properties.borrow_mut().apply(
                        dom,
                        native,
                        handle.token(),
                        properties::Mutation::Class(attr, class_value),
                    );
                    let _ = self.style_result(ctx, result)?;
                }
                "onClick" | "onPointerDown" | "onPointerMove" | "onPointerUp"
                | "onPointerEnter" | "onPointerLeave" | "onKeyDown" | "onKeyUp" | "onFocus"
                | "onBlur" | "onInput" | "onChange" => {
                    if !value.is_null() && !value.is_undefined() {
                        self.require_creation(ctx)?;
                    }
                    let event = events::event_property(ctx, &key)?;
                    self.events.borrow_mut().set(
                        ctx,
                        handle,
                        native,
                        event,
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

    fn compile_template<'js>(&self, ctx: &mut S<'js, '_>, spec: Object<'js>) -> JsResult<u32> {
        self.require_turn(ctx)?;
        if self.templates.borrow().len() >= MAX_COMPILED_TEMPLATES {
            return Err(throw_range_error(ctx, "native template limit reached"));
        }
        let raw_nodes = Array::try_from(get_prop(ctx, spec, "n")?)
            .map_err(|_| throw_type_error(ctx, "template spec requires node array n"))?;
        let node_len = raw_nodes.length() as usize;
        if node_len == 0 || node_len > MAX_TEMPLATE_NODES {
            return Err(throw_range_error(ctx, "template node count out of bounds"));
        }
        let raw_exposed = Array::try_from(get_prop(ctx, spec, "e")?)
            .map_err(|_| throw_type_error(ctx, "template spec requires exposed array e"))?;
        let exposed_len = raw_exposed.length() as usize;
        if exposed_len == 0 || exposed_len > node_len {
            return Err(throw_range_error(
                ctx,
                "template exposed count out of bounds",
            ));
        }

        let mut nodes: Vec<registry::TemplateNodeSpec> = Vec::with_capacity(node_len);
        let mut props: Vec<(usize, CompiledProp)> = Vec::new();
        let mut strict_style_error = None;
        for index in 0..node_len {
            let entry = js::index(ctx, raw_nodes, index as u32)?;
            let entry = js::object(ctx, entry, "template node must be an object")?;
            let tag_id = L::<v8::Int32>::try_from(get_prop(ctx, entry, "t")?)
                .map_err(|_| throw_type_error(ctx, "template node requires integer tag t"))?
                .value();
            let parent_raw = L::<v8::Int32>::try_from(get_prop(ctx, entry, "p")?)
                .map_err(|_| throw_type_error(ctx, "template node requires integer parent p"))?
                .value();
            let parent = if index == 0 {
                if parent_raw != -1 {
                    return Err(throw_range_error(ctx, "template root parent must be -1"));
                }
                None
            } else {
                if parent_raw < 0 || (parent_raw as usize) >= index {
                    return Err(throw_range_error(ctx, "template parent must precede child"));
                }
                let parent_idx = parent_raw as usize;
                match nodes[parent_idx].kind {
                    registry::TemplateNodeKind::Text(_) => {
                        return Err(host_error(ctx, BridgeError::TextParent));
                    }
                    registry::TemplateNodeKind::Element { kind, .. } => {
                        kind.check_can_contain_children()
                            .map_err(|e| host_error(ctx, e))?;
                    }
                }
                Some(parent_idx)
            };

            if tag_id == -1 {
                let text = get_prop(ctx, entry, "x")?;
                let text = js::string(ctx, text, "template text node requires string x")?;
                nodes.push(registry::TemplateNodeSpec {
                    kind: registry::TemplateNodeKind::Text(Arc::<str>::from(text)),
                    parent,
                });
            } else {
                let tag_u8 = u8::try_from(tag_id).map_err(|_| {
                    host_error(ctx, BridgeError::UnsupportedTag(format!("#{tag_id}")))
                })?;
                let (kind, tag) =
                    registry::Kind::from_tag_id(tag_u8).map_err(|e| host_error(ctx, e))?;
                nodes.push(registry::TemplateNodeSpec {
                    kind: registry::TemplateNodeKind::Element { kind, tag },
                    parent,
                });
                let raw_attrs = get_prop(ctx, entry, "a")?;
                if !raw_attrs.is_null_or_undefined() {
                    let attrs = Array::try_from(raw_attrs)
                        .map_err(|_| throw_type_error(ctx, "template props a must be an array"))?;
                    let attr_len = attrs.length();
                    if !attr_len.is_multiple_of(2)
                        || attr_len as usize > MAX_TEMPLATE_PROPS_PER_NODE * 2
                    {
                        return Err(throw_range_error(ctx, "template prop count out of bounds"));
                    }
                    let mut pos = 0;
                    while pos < attr_len {
                        let key = js::index(ctx, attrs, pos)?;
                        let key = js::string(ctx, key, "template prop name must be a string")?;
                        let val = js::index(ctx, attrs, pos + 1)?;
                        pos += 2;
                        if key == "children" {
                            continue;
                        }
                        if key == zgui::vocab::prop::drawing::CANVAS
                            || key.starts_with("on")
                            || properties::ScalarRelation::parse(&key).is_some()
                            || properties::Relation::parse(&key).is_some()
                        {
                            return Err(throw_type_error(
                                ctx,
                                &format!("unsupported static template property: {key}"),
                            ));
                        }
                        match properties::Mutation::parse(ctx, &key, val)? {
                            Ok(mutation) => {
                                if mutation.requires_editable()
                                    && !matches!(
                                        kind,
                                        registry::Kind::Field | registry::Kind::Editor
                                    )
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
                            Err(diagnostic) if self.options.strict_styles => {
                                strict_style_error.get_or_insert(diagnostic);
                            }
                            Err(diagnostic) => {
                                props.push((index, CompiledProp::InvalidStyle(diagnostic)));
                            }
                        }
                    }
                }
            }
        }

        let mut exposed = Vec::with_capacity(exposed_len);
        let mut wrapped = FxHashSet::default();
        for i in 0..exposed_len {
            let idx = L::<v8::Uint32>::try_from(js::index(ctx, raw_exposed, i as u32)?)
                .map_err(|_| throw_type_error(ctx, "template exposed index must be an integer"))?
                .value() as usize;
            if idx >= node_len {
                return Err(throw_range_error(
                    ctx,
                    "template exposed index out of bounds",
                ));
            }
            exposed.push(if exposed_len == 1 || wrapped.insert(idx) {
                ExposedNode::Fresh(idx)
            } else {
                ExposedNode::Reuse(idx)
            });
        }

        self.require_turn(ctx)?;
        let mut templates = self.templates.borrow_mut();
        if templates.len() >= MAX_COMPILED_TEMPLATES {
            return Err(throw_range_error(ctx, "native template limit reached"));
        }
        let id = templates.len() as u32;
        templates.push(Rc::new(CompiledTemplate {
            nodes,
            props,
            exposed,
            strict_style_error,
        }));
        Ok(id)
    }

    fn instantiate_template<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        template_id: u32,
    ) -> JsResult<Value<'js>> {
        self.require_creation(ctx)?;
        let template = self
            .templates
            .borrow()
            .get(template_id as usize)
            .cloned()
            .ok_or_else(|| throw_range_error(ctx, "unknown native template ID"))?;
        if let Some(diagnostic) = &template.strict_style_error {
            self.style_result::<()>(ctx, Err(diagnostic.clone()))?;
        }

        let mut created = Vec::with_capacity(template.nodes.len());
        let (dom, allocation) = {
            let mut registry = self.registry.borrow_mut();
            let allocation = registry.instantiate_template(&template.nodes, &mut created);
            (registry.dom_handle(), allocation)
        };
        let result = allocation
            .map_err(|e| host_error(ctx, e))
            .and_then(|()| self.finish_template(ctx, &template, &created, &dom));
        if result.is_err() {
            for ((handle, _), node) in created.into_iter().zip(&template.nodes) {
                if node.parent.is_none() {
                    self.discard_unpublished(handle);
                }
            }
        }
        result
    }

    fn finish_template<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        template: &CompiledTemplate,
        created: &[(Handle, zgui::view::NodeId)],
        dom: &zgui::view::DomHandle,
    ) -> JsResult<Value<'js>> {
        let mut pending_values: Vec<(zgui::view::NodeId, String)> = Vec::new();
        if !template.props.is_empty() {
            let mut properties = self.properties.borrow_mut();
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
                    CompiledProp::Mutation(properties::Mutation::Attribute(
                        "data-zgui-source",
                        value,
                    )) => {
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
                        let result =
                            properties.apply_compiled(dom, native, handle.token(), mutation);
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

        if let [ExposedNode::Fresh(index)] = template.exposed.as_slice() {
            return self.wrap_fresh(ctx, created[*index].0).map(Into::into);
        }
        let mut out = Vec::with_capacity(template.exposed.len());
        for entry in &template.exposed {
            let object = match *entry {
                ExposedNode::Fresh(index) => self.wrap_fresh(ctx, created[index].0)?,
                ExposedNode::Reuse(index) => self.wrap(ctx, created[index].0)?,
            };
            out.push(object.into());
        }
        Ok(v8::Array::new_with_elements(ctx, &out).into())
    }
}

impl Drop for UiBridge {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn valid_host_scale(ctx: &mut S<'_, '_>, scale: f32) -> JsResult<f64> {
    let scale = f64::from(scale);
    if !scale.is_finite() || scale <= 0.0 {
        return Err(throw_range_error(
            ctx,
            "native window scale must be finite and positive",
        ));
    }
    Ok(scale)
}

fn css_to_device(ctx: &mut S<'_, '_>, css_px: f64, scale: f64, name: &str) -> JsResult<f32> {
    if !css_px.is_finite() {
        return Err(throw_range_error(
            ctx,
            &format!("scroll {name} offset must be finite"),
        ));
    }
    let device = css_px * scale;
    if !device.is_finite() || device.abs() > f64::from(f32::MAX) {
        return Err(throw_range_error(
            ctx,
            &format!("scroll {name} offset exceeds device range"),
        ));
    }
    Ok(device as f32)
}

fn parse_scroll_behavior(
    ctx: &mut S<'_, '_>,
    value: Option<&str>,
) -> JsResult<zgui::view::ScrollBehavior> {
    match value.unwrap_or("instant") {
        "instant" => Ok(zgui::view::ScrollBehavior::Instant),
        "smooth" => Ok(zgui::view::ScrollBehavior::Smooth),
        other => Err(throw_type_error(
            ctx,
            &format!("unsupported scroll behavior: {other}"),
        )),
    }
}

fn stylesheet_name(ctx: &mut S<'_, '_>, prefix: &str, key: &str) -> JsResult<String> {
    validate_stylesheet_name(ctx, key)?;
    Ok(format!("{prefix}{key}"))
}

/// Validates the logical name shared by region and shell stylesheet operations.
///
/// # Errors
///
/// Throws a JavaScript type error for a name outside the allowed ASCII alphabet or length.
pub fn validate_stylesheet_name(ctx: &mut S<'_, '_>, name: &str) -> JsResult<()> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'));
    if !valid {
        return Err(throw_type_error(
            ctx,
            "stylesheet names use 1-128 ASCII bytes from [a-zA-Z0-9_.:-]",
        ));
    }
    Ok(())
}

fn scalar_relation_handle(
    ctx: &mut S<'_, '_>,
    name: &str,
    value: Value<'_>,
) -> JsResult<Option<Handle>> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    try_decode_native_node_handle(ctx, value)?
        .map(Some)
        .ok_or_else(|| {
            throw_type_error(
                ctx,
                &format!("{name} requires a native element node, null, or undefined"),
            )
        })
}

fn relation_handles<'js>(
    ctx: &mut S<'js, '_>,
    value: Value<'js>,
    limit: usize,
) -> JsResult<Vec<Handle>> {
    let node = |ctx: &mut S<'js, '_>, value: Value<'js>| -> JsResult<Handle> {
        try_decode_native_node_handle(ctx, value)?.ok_or_else(|| {
            throw_type_error(
                ctx,
                "accessibility relations accept only native nodes or arrays of them",
            )
        })
    };
    if value.is_null() || value.is_undefined() {
        return Ok(Vec::new());
    }
    if let Ok(array) = Array::try_from(value) {
        let length = js::bounded_array_len(
            ctx,
            array,
            limit,
            "accessibility relations exceed the session node limit",
        )?;
        let mut handles = Vec::with_capacity(length as usize);
        for index in 0..length {
            let value = js::index(ctx, array, index)?;
            handles.push(node(ctx, value)?);
        }
        return Ok(handles);
    }
    Ok(vec![node(ctx, value)?])
}

/// Compact integer table for high-frequency native properties, matching `PROP_IDS` in `@hewel/zgui/renderer`.
fn prop_name_from_id(id: u32) -> Option<&'static str> {
    Some(match id {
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
        _ => return None,
    })
}

fn owner(weak: &Weak<UiBridge>, ctx: &mut S<'_, '_>) -> JsResult<Rc<UiBridge>> {
    weak.upgrade()
        .ok_or_else(|| throw_reference_error(ctx, "native session no longer exists"))
}

fn overlay_layer(ctx: &mut S<'_, '_>, layer: &str) -> JsResult<zgui::view::OverlayLayer> {
    match layer {
        "content" => Ok(zgui::view::OverlayLayer::Content),
        "popover" => Ok(zgui::view::OverlayLayer::Popover),
        "modal" => Ok(zgui::view::OverlayLayer::Modal),
        "toast" => Ok(zgui::view::OverlayLayer::Toast),
        _ => Err(throw_type_error(ctx, "unsupported native overlay layer")),
    }
}

fn parse_selection_offset(ctx: &mut S<'_, '_>, value: Value<'_>, name: &str) -> JsResult<usize> {
    let Some(number) = js::as_number(value) else {
        return Err(throw_type_error(
            ctx,
            &format!("selection {name} offset must be a finite number"),
        ));
    };
    if !number.is_finite() {
        return Err(throw_range_error(
            ctx,
            &format!("selection {name} offset must be a finite number"),
        ));
    }
    if number <= 0.0 {
        return Ok(0);
    }
    Ok(number.trunc().min(usize::MAX as f64) as usize)
}

fn host_error(ctx: &mut S<'_, '_>, error: BridgeError) -> PendingException {
    throw_type_error(ctx, &error.to_string())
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

    fn test_bridge(session: u64) -> (Rc<UiBridge>, zgui::view::NodeId) {
        let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
        let root = backend.root_node();
        let bridge = UiBridge::new(
            NodeRegistry::new(DomHandle::from_rc(backend), root, session, 1, 64),
            HostHandle::new(StubHost::default()),
            HostPort::queued(),
        );
        (bridge, root)
    }

    #[test]
    fn runtime_can_drop_before_a_bridge_with_only_a_root_wrapper() {
        let (bridge, native) = test_bridge(1);
        {
            let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
            engine
                .with_context(|ctx| {
                    let root = bridge.root(ctx)?;
                    let node = decode_native_node(ctx, root.into())?;
                    assert_eq!(bridge.resolve_native_node(ctx, &node)?, native);
                    Ok(())
                })
                .unwrap();
            assert_eq!(bridge.wrapper_count(), 1);
        }
        assert_eq!(bridge.wrapper_count(), 0);
        bridge.dispose();
    }

    #[test]
    fn api_and_install_release_all_v8_roots_before_isolate_disposal() {
        for (installed, cleanup_panics) in [(false, false), (true, false), (true, true)] {
            let document = Rc::new(RefCell::new(Document::new()));
            let backend = Rc::new(DocumentDom::new(document.clone()));
            let root = backend.root_node();
            let bridge = UiBridge::new(
                NodeRegistry::new(DomHandle::from_rc(backend.clone()), root, 1, 1, 64),
                HostHandle::new(StubHost::default()),
                HostPort::queued(),
            );
            let (peer, _) = test_bridge(2);
            let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
            engine
                .with_context(|ctx| {
                    peer.root(ctx)?;
                    let global = ctx.get_current_context().global(ctx);
                    if installed {
                        bridge.install(ctx)?;
                    } else {
                        put!(ctx, global, "__zgui", bridge.api(ctx)?)?;
                    }
                    put!(ctx, global, "apiAgain", bridge.api(ctx)?)?;
                    put!(ctx, global, "root", bridge.root(ctx)?)
                })
                .unwrap();
            bridge
                .run_turn(engine.turn(), |_, js| {
                    js.evaluate_script(
                        r#"
                const node = apiAgain.createElement('box');
                __zgui.insertNode(root, node, null);
                if (apiAgain.getFirstChild(root) !== node) throw Error('wrapper identity');
                __zgui.setEventInvoker((fn, event) => fn(event));
                apiAgain.setProperty(node, 'onClick', () => {});
                apiAgain.setProperty(node, 'onDrop', () => {});
                apiAgain.observeGeometry(node, 'borderBox', () => {}, () => {});
                apiAgain.observeGeometry(node, 'borderSize', () => {});
                apiAgain.subscribeReducedMotion(() => {});
                apiAgain.subscribeCapsLock(() => {});
                apiAgain.subscribeBackgroundBlurMode(() => {});
                apiAgain.subscribeBackgroundBlurSupported(() => {});
                'mounted'
            "#,
                    )
                })
                .unwrap();
            assert_eq!(bridge.callback_count(), 4);
            assert_eq!(bridge.background_blur_subscriber_count(), 2);
            // Listener removal and observation lease release both borrow the document.
            let held = cleanup_panics.then(|| document.borrow_mut());
            drop(engine);
            drop(held);
            assert_eq!(backend.handler_count(), usize::from(cleanup_panics));
            assert!(backend.observed_nodes().is_empty());
            assert_eq!(peer.wrapper_count(), 0);
            assert_eq!(bridge.wrapper_count(), 0);
            assert_eq!(bridge.callback_count(), 0);
            assert_eq!(bridge.background_blur_subscriber_count(), 0);
            assert_eq!(bridge.caps_lock_subscriber_count(), 0);
            assert!(bridge.reduced_motion_subscribers.borrow().is_empty());
            assert!(bridge.event_invoker.borrow().is_none());
            bridge.dispose();
        }
    }

    #[test]
    fn grouped_callback_panic_retires_peers_even_when_host_handles_the_diagnostic() {
        let document = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
        document.set_attribute_hook(Rc::new(|_, name, _| {
            assert_ne!(name.as_str(), "data-zgui-source", "native attribute panic");
        }));
        let root = document.root_node();
        let bridge = UiBridge::new(
            NodeRegistry::new(DomHandle::from_rc(document), root, 1, 1, 64),
            HostHandle::new(StubHost::default()),
            HostPort::queued(),
        );
        let (peer, _) = test_bridge(1);
        let group = Rc::new(BridgeGroup::new());
        group.add(&bridge);
        group.add(&peer);
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine.with_context(|s| bridge.install(s)).unwrap();
        let result = group
            .run(engine.turn(), |js| {
                let result = js.evaluate_script(
                    r#"
                    const node = __zgui.createElement('image');
                    try { __zgui.setProperty(node, 'data-zgui-source', 'x'); } catch (_) {}
                    'not reached'
                    "#,
                );
                Ok::<_, js_runtime::Diagnostic>(result)
            })
            .unwrap();
        assert_eq!(
            result.unwrap_err().kind,
            js_runtime::DiagnosticKind::Interrupted
        );
        assert!(bridge.is_disposed());
        assert!(peer.is_disposed());
        assert_eq!(bridge.live_count(), 0);
    }

    #[test]
    fn native_decoder_rejects_forgery_and_wrong_brand_and_resolves_only_owned_live_nodes() {
        let (bridge, root_native) = test_bridge(1);
        let (foreign, _) = test_bridge(2);
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                bridge.install(ctx)?;
                put!(ctx, global, "root", bridge.root(ctx)?)
            })
            .unwrap();
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script(
                    r#"
            globalThis.child = __zgui.createElement('box');
            __zgui.insertNode(root, child, null);
            globalThis.forged = Object.assign(Object.create(Object.getPrototypeOf(root)), root);
            globalThis.scene = __zgui.createCanvasScene();
            'mounted'
        "#,
                )
            })
            .unwrap();
        let (root, child) = engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                let root = get_prop(ctx, global, "root")?;
                let root = try_decode_native_node(ctx, root)?.expect("authentic root wrapper");
                let child = get_prop(ctx, global, "child")?;
                let child = decode_native_node(ctx, child)?;
                assert_eq!(
                    bridge.resolve_owned_native_node(&root).unwrap(),
                    root_native
                );
                assert_ne!(bridge.resolve_native_node(ctx, &child)?, root_native);
                {
                    v8::tc_scope!(let tc, ctx);
                    let object = v8::Object::new(tc);
                    let number = v8::Integer::new(tc, 42);
                    for value in [object.into(), number.into()] {
                        assert!(try_decode_native_node(tc, value)?.is_none());
                        assert!(!tc.has_caught());
                    }
                }
                {
                    v8::tc_scope!(let tc, ctx);
                    assert!(foreign.resolve_native_node(tc, &root).is_err());
                    assert_exception(tc.exception(), tc, "ReferenceError");
                }
                for key in ["forged", "scene"] {
                    let value = get_prop(ctx, global, key)?;
                    v8::tc_scope!(let tc, ctx);
                    assert!(decode_native_node(tc, value).is_err());
                    assert_exception(tc.exception(), tc, "TypeError");
                }
                Ok((root, child))
            })
            .unwrap();
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script("__zgui.removeNode(root, child); 'removed'")
            })
            .unwrap();
        engine
            .with_context(|ctx| {
                {
                    v8::tc_scope!(let tc, ctx);
                    assert!(bridge.resolve_native_node(tc, &child).is_err());
                    assert_exception(tc.exception(), tc, "ReferenceError");
                }
                bridge.dispose();
                v8::tc_scope!(let tc, ctx);
                assert!(bridge.resolve_native_node(tc, &root).is_err());
                assert_exception(tc.exception(), tc, "ReferenceError");
                Ok(())
            })
            .unwrap();
    }

    fn assert_exception(value: Option<Value<'_>>, s: &mut S<'_, '_>, name: &str) {
        let object = Object::try_from(value.expect("JavaScript exception")).expect("Error object");
        assert_eq!(object.get_constructor_name().to_rust_string_lossy(s), name);
    }

    #[test]
    fn retained_static_api_never_routes_to_a_replacement_bridge() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let (bridge, _) = test_bridge(1);
        engine.with_context(|s| bridge.install(s)).unwrap();
        engine
            .evaluate_script("globalThis.oldApi = __zgui; 'retained'")
            .unwrap();
        drop(bridge);
        let (replacement, _) = test_bridge(2);
        engine.with_context(|s| replacement.install(s)).unwrap();
        engine.evaluate_script(r#"
            try { oldApi.getCapsLock(); throw Error('retired API still dispatches'); }
            catch (e) {
                if (!(e instanceof ReferenceError) || e.message !== 'bridge has been disposed') throw e;
            }
            if (__zgui.getCapsLock() !== false) throw Error('replacement API is unavailable');
            'ok'
        "#).unwrap();
    }

    #[test]
    fn notification_turn_updates_two_regions_and_a_fault_revokes_both() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let group = Rc::new(BridgeGroup::new());
        group
            .run(engine.turn(), |js| {
                js.evaluate_script("globalThis.__zgui = 'legacy'")
            })
            .unwrap();

        let mut region = |id, api, root_key| {
            let document = Document::with_id(
                zgui_dom::DocumentId::new(id).expect("distinct fixture document"),
            );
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
            engine
                .with_context(|ctx| {
                    let global = ctx.get_current_context().global(ctx);
                    put!(ctx, global, api, bridge.api(ctx)?)?;
                    put!(ctx, global, root_key, bridge.root(ctx)?)
                })
                .unwrap();
            (bridge, backend, root)
        };
        let (left, left_backend, left_root) = region(0, "left", "leftRoot");
        let (right, _, _) = region(1, "right", "rightRoot");
        group
            .run(engine.turn(), |js| {
                js.evaluate_script(
                    r#"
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
        "#,
                )
            })
            .unwrap();
        let text = engine
            .evaluate_script(
                "left.getTextContent(leftRoot) + ':' + right.getTextContent(rightRoot)",
            )
            .expect("read both mounted trees");
        assert_eq!(text, "a:b", "each region mounted its own text");

        left_backend.deliver(
            left_root,
            ObservedValue::BorderSize(Size::new(DevicePx(20.0), DevicePx(20.0))),
        );
        assert!(
            left.flush_notification(engine.turn(), |js, cb| {
                js.with_context(|ctx| cb.call(ctx))
            })
            .expect("deliver the left region's observation"),
            "the left observation was queued"
        );
        engine.evaluate_script(r#"
            for (const [bridge, root, removed] of [[left, leftRoot, a], [right, rightRoot, b]]) {
                if (bridge.getTextContent(root) !== '') throw Error('region retained removed text');
                let stale = false;
                try { bridge.getTextContent(removed); } catch (error) { stale = error.message.includes('stale'); }
                if (!stale) throw Error('removed handle survived the shared turn');
            }
            'detached';
        "#).expect("both registries finalized their detachments");

        let err = right
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script(
                    r#"
            left.createTextNode('unattached');
            right.insertNode(rightRoot, right.createTextNode('attached'), null);
            throw Error('region turn failed');
        "#,
                )
            })
            .unwrap_err();
        assert!(
            err.message.contains("region turn failed"),
            "the original failure survived: {err}"
        );
        assert!(
            left.is_disposed() && right.is_disposed(),
            "a single failing turn retired both bridges"
        );
        assert_eq!(
            (left.live_count(), right.live_count()),
            (0, 0),
            "fault retained native nodes"
        );
        assert_eq!(
            (left.wrapper_count(), right.wrapper_count()),
            (0, 0),
            "fault retained JS wrappers"
        );
        assert_eq!(
            left.callback_count(),
            0,
            "fault retained geometry callbacks"
        );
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
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                bridge.install(ctx)?;
                put!(ctx, global, "root", bridge.root(ctx)?)
            })
            .expect("install bridge");

        assert_eq!(bridge.run_turn(engine.turn(), |_, js| js.evaluate_script(r#"
            const panel = __zgui.createElement("box"), child = __zgui.createElement("control");
            __zgui.insertNode(panel, child, null); __zgui.insertNode(root, panel, null);
            __zgui.setProperty(child, "ariaHidden", true); __zgui.setProperty(panel, "inert", true);
            globalThis.__panel = panel; globalThis.__child = child;
            let threw = false; try { __zgui.setProperty(panel, "inert", "yes"); } catch { threw = true; }
            String(threw)
        "#)).unwrap(), "true");

        let child_native = engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                let child = get_prop(ctx, global, "__child")?;
                let child = decode_native_node(ctx, child)?;
                bridge.resolve_native_node(ctx, &child)
            })
            .unwrap();
        assert!(bridge.is_native_node_effectively_inert(child_native));
        {
            let idx = backend.live_index_of(child_native).unwrap();
            let doc = document.borrow();
            let key = doc.store().key_of(idx);
            assert!(doc.store().is_effectively_inert(key));
            assert!(
                !doc.store()
                    .core(idx)
                    .ui_state()
                    .contains(zgui::vocab::UiState::DISABLED)
            );
            assert!(
                doc.store()
                    .columns()
                    .semantics
                    .get(key)
                    .and_then(|s| s.as_deref())
                    .unwrap()
                    .flags
                    .contains(zgui::vocab::SemanticFlags::HIDDEN)
            );
        }

        bridge.run_turn(engine.turn(), |_, js| js.evaluate_script(
            r#"__zgui.setProperty(__panel, "inert", false); __zgui.setProperty(__panel, "inert", true); __zgui.setProperty(__panel, "inert", null); __zgui.setProperty(__panel, "inert", undefined); 'ok'"#
        )).unwrap();
        assert!(!bridge.is_native_node_effectively_inert(child_native));
        bridge.dispose();
    }

    #[test]
    fn bridge_turn_batches_writes_passively_and_preserves_untouched_surfaces() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("create JS runtime");
        let doc_a = Rc::new(RefCell::new(Document::new()));
        let dom_a = Rc::new(DocumentDom::new(Rc::clone(&doc_a)));
        let root_a = dom_a.root_node();
        let bridge_a = UiBridge::new(
            NodeRegistry::new(
                DomHandle::from_rc(Rc::clone(&dom_a) as Rc<dyn zgui::view::Dom>),
                root_a,
                1,
                1,
                32,
            ),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );

        let doc_b = Rc::new(RefCell::new(Document::new()));
        let dom_b = Rc::new(DocumentDom::new(Rc::clone(&doc_b)));
        let root_b = dom_b.root_node();
        let bridge_b = UiBridge::new(
            NodeRegistry::new(
                DomHandle::from_rc(Rc::clone(&dom_b) as Rc<dyn zgui::view::Dom>),
                root_b,
                1,
                1,
                32,
            ),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );

        let group = Rc::new(BridgeGroup::new());
        group.add(&bridge_a);
        group.add(&bridge_b);
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                bridge_a.install(ctx)?;
                put!(ctx, global, "rootA", bridge_a.root(ctx)?)
            })
            .expect("install bridge");
        doc_a.borrow().take_redraw_request();
        doc_b.borrow().take_redraw_request();

        // Read-only turn must request zero redraws on both surfaces.
        group
            .run(engine.turn(), |js| js.evaluate_script("'ok'"))
            .expect("read-only turn");
        assert!(
            !doc_a.borrow().redraw_requested(),
            "read-only turn must not request redraw on A"
        );
        assert!(
            !doc_b.borrow().redraw_requested(),
            "read-only turn must not request redraw on B"
        );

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
        use js_runtime::{JsRuntime, RuntimeLimits};
        use std::rc::Rc;
        use zgui::view::{
            DocumentId, Dom as _, DomHandle, ElementName, HostHandle,
            stub::{StubDom, StubHost},
        };

        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("js runtime");
        let dom = Rc::new(StubDom::new(DocumentId::new(1).expect("doc id")));
        let root = dom.create_element(ElementName::new("box"));
        let bridge = UiBridge::new(
            NodeRegistry::new(
                DomHandle::from_rc(Rc::clone(&dom) as Rc<dyn zgui::view::Dom>),
                root,
                1,
                1,
                64,
            ),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        );
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                bridge.install(ctx)?;
                put!(ctx, global, "root", bridge.root(ctx)?)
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

    fn stub_bridge(doc_id: u16, session: u64) -> Rc<UiBridge> {
        let dom = Rc::new(zgui::view::stub::StubDom::new(
            zgui::view::DocumentId::new(doc_id).expect("doc id"),
        ));
        let root = zgui::view::Dom::create_element(dom.as_ref(), ElementName::new("box"));
        UiBridge::new(
            NodeRegistry::new(
                DomHandle::from_rc(dom as Rc<dyn zgui::view::Dom>),
                root,
                session,
                1,
                64,
            ),
            HostHandle::from_rc(Rc::new(StubHost::default())),
            HostPort::queued(),
        )
    }

    #[test]
    fn work_counts_group_turn_tracks_mutated_docs_and_read_only_turns() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("js runtime");
        let left = stub_bridge(1, 1);
        let right = stub_bridge(2, 1);
        let group = Rc::new(BridgeGroup::new());
        group.add(&left);
        group.add(&right);
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                put!(ctx, global, "left", left.api(ctx)?)?;
                put!(ctx, global, "leftRoot", left.root(ctx)?)?;
                put!(ctx, global, "right", right.api(ctx)?)?;
                put!(ctx, global, "rightRoot", right.root(ctx)?)
            })
            .expect("install regions");

        // Read-only turn across 2 bridges records bridges_entered and bridge_calls, 0 docs_mutated.
        group
            .run(engine.turn(), |js| {
                js.evaluate_script(
                    r#"
                    if (left.getCapsLock() !== false) throw Error('caps');
                    if (right.getFirstChild(rightRoot) !== undefined) throw Error('child');
                    'ok'
                    "#,
                )
            })
            .expect("read-only turn");
        let after_read = group.work_counts();
        assert_eq!(
            after_read,
            WorkCounts {
                bridge_calls: 2,
                nodes_created: 0,
                nodes_removed: 0,
                bridges_entered: 2,
                docs_mutated: 0,
            }
        );
        assert_eq!(left.work_counts().bridge_calls, 1);
        assert_eq!(right.work_counts().bridge_calls, 1);

        // Mutating only left while reading right records bridges_entered == 2, docs_mutated == 1.
        group
            .run(engine.turn(), |js| {
                js.evaluate_script(
                    r#"
                    const box = left.createElement('box');
                    const label = left.createTextNode('hi');
                    left.insertNode(box, label, null);
                    left.insertNode(leftRoot, box, null);
                    left.setProperty(box, 'class', 'card');
                    if (right.getTextContent(rightRoot) !== '') throw Error('right text');
                    globalThis.__leftBox = box;
                    'ok'
                    "#,
                )
            })
            .expect("single-surface mutating turn");
        let after_mutate = group.work_counts();
        assert_eq!(
            after_mutate.saturating_sub(after_read),
            WorkCounts {
                bridge_calls: 6,
                nodes_created: 2,
                nodes_removed: 0,
                bridges_entered: 2,
                docs_mutated: 1,
            }
        );

        // Deferred class flush happens in finish_turn inside batch_doms and must bump docs_mutated.
        group
            .run(engine.turn(), |js| {
                js.evaluate_script("left.setProperty(__leftBox, 'class', 'card active'); 'ok'")
            })
            .expect("deferred class flush turn");
        let after_class = group.work_counts();
        assert_eq!(
            after_class.saturating_sub(after_mutate),
            WorkCounts {
                bridge_calls: 1,
                nodes_created: 0,
                nodes_removed: 0,
                bridges_entered: 2,
                docs_mutated: 1,
            }
        );

        // Removing the 2-node subtree reclaims both nodes on turn finalization.
        group
            .run(engine.turn(), |js| {
                js.evaluate_script("left.removeNode(leftRoot, __leftBox); 'ok'")
            })
            .expect("subtree removal turn");
        let after_remove = group.work_counts();
        assert_eq!(
            after_remove.saturating_sub(after_class),
            WorkCounts {
                bridge_calls: 1,
                nodes_created: 0,
                nodes_removed: 2,
                bridges_entered: 2,
                docs_mutated: 1,
            }
        );

        group.dispose();
        assert_eq!(group.work_counts(), after_remove);
    }

    #[test]
    fn work_counts_same_turn_reinsertion_subtree_removal_and_non_macro_closures() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("js runtime");
        let bridge = stub_bridge(10, 1);
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                bridge.install(ctx)?;
                put!(ctx, global, "root", bridge.root(ctx)?)
            })
            .expect("install bridge");

        // Standalone read-only turn: bridges_entered == 1, docs_mutated == 0.
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script("__zgui.getReducedMotion(); 'ok'")
            })
            .expect("read-only turn");
        let after_read = bridge.work_counts();
        assert_eq!(
            after_read,
            WorkCounts {
                bridge_calls: 1,
                nodes_created: 0,
                nodes_removed: 0,
                bridges_entered: 1,
                docs_mutated: 0,
            }
        );

        // Same-turn detach + re-insert of a 3-node subtree must record nodes_removed == 0.
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script(
                    r#"
                    const parent = __zgui.createElement('box');
                    const child = __zgui.createElement('box');
                    const leaf = __zgui.createTextNode('leaf');
                    __zgui.insertNode(child, leaf, null);
                    __zgui.insertNode(parent, child, null);
                    __zgui.insertNode(root, parent, null);
                    __zgui.removeNode(root, parent);
                    __zgui.insertNode(root, parent, null);
                    globalThis.__subtree = parent;
                    'ok'
                    "#,
                )
            })
            .expect("reinsert turn");
        let after_reinsert = bridge.work_counts();
        assert_eq!(
            after_reinsert.saturating_sub(after_read),
            WorkCounts {
                bridge_calls: 8,
                nodes_created: 3,
                nodes_removed: 0,
                bridges_entered: 1,
                docs_mutated: 1,
            }
        );

        // Detaching the 3-node subtree and finishing the turn reclaims all 3 nodes.
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script("__zgui.removeNode(root, __subtree); 'ok'")
            })
            .expect("remove subtree turn");
        let after_remove = bridge.work_counts();
        assert_eq!(
            after_remove.saturating_sub(after_reinsert),
            WorkCounts {
                bridge_calls: 1,
                nodes_created: 0,
                nodes_removed: 3,
                bridges_entered: 1,
                docs_mutated: 1,
            }
        );
        assert_eq!(after_remove.nodes_created, after_remove.nodes_removed);

        // Non-macro closures (subscribe, cancellation, dismiss update, canvas update/dispose)
        // and optional removeStylesheet all record bridge_calls accurately.
        bridge
            .run_turn(engine.turn(), |_, js| {
                js.evaluate_script(
                    r#"
                    const unsub = __zgui.subscribeCapsLock(() => {});
                    unsub();
                    const releaseLock = __zgui.lockScroll(root);
                    releaseLock();
                    const dismiss = __zgui.registerDismissLayer(root, () => {}, {
                        layer: 'popover',
                        dismissOnOutsidePress: true,
                        dismissOnEscape: true,
                        leaving: false,
                    });
                    dismiss.update({
                        layer: 'modal',
                        dismissOnOutsidePress: false,
                        dismissOnEscape: true,
                        leaving: false,
                    });
                    dismiss.dispose();
                    const scene = __zgui.createCanvasScene();
                    scene.update(null, new Float32Array([1, 0, 0, 1, 0, 0]));
                    scene.dispose();
                    scene.dispose();
                    __zgui.removeStylesheet('missing');
                    'ok'
                    "#,
                )
            })
            .expect("non-macro closure turn");
        let after_closures = bridge.work_counts();
        assert_eq!(
            after_closures.saturating_sub(after_remove),
            WorkCounts {
                bridge_calls: 11,
                nodes_created: 0,
                nodes_removed: 0,
                bridges_entered: 1,
                docs_mutated: 1,
            }
        );

        bridge.dispose();
        assert_eq!(bridge.work_counts(), after_closures);
    }

    #[test]
    fn work_counts_group_remove_folds_retired_bridge_once_and_dispose_preserves_counts() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).expect("js runtime");
        let a = stub_bridge(20, 1);
        let b = stub_bridge(21, 1);
        let group = Rc::new(BridgeGroup::new());
        group.add(&a);
        group.add(&b);
        engine
            .with_context(|ctx| {
                let global = ctx.get_current_context().global(ctx);
                put!(ctx, global, "a", a.api(ctx)?)?;
                put!(ctx, global, "rootA", a.root(ctx)?)?;
                put!(ctx, global, "b", b.api(ctx)?)?;
                put!(ctx, global, "rootB", b.root(ctx)?)
            })
            .expect("install regions");

        group
            .run(engine.turn(), |js| {
                js.evaluate_script(
                    r#"
                    const aBox = a.createElement('box');
                    const aText = a.createTextNode('keep');
                    a.insertNode(aBox, aText, null);
                    a.insertNode(rootA, aBox, null);
                    globalThis.__aBox = aBox;

                    const b1 = b.createElement('box');
                    const b2 = b.createElement('box');
                    const b3 = b.createElement('box');
                    b.insertNode(rootB, b1, null);
                    b.insertNode(rootB, b2, null);
                    b.insertNode(rootB, b3, null);
                    b.removeNode(rootB, b3);
                    'ok'
                    "#,
                )
            })
            .expect("populate both surfaces");

        let before_remove = group.work_counts();
        assert_eq!(
            before_remove,
            WorkCounts {
                bridge_calls: 11,
                nodes_created: 5,
                nodes_removed: 1,
                bridges_entered: 2,
                docs_mutated: 2,
            }
        );

        // Removing b folds its counts into retired_work once; a second remove must not double-count.
        group.remove(&b);
        assert_eq!(group.work_counts(), before_remove);
        group.remove(&b);
        assert_eq!(group.work_counts(), before_remove);

        // Disposing the removed bridge must not inflate nodes_removed on either b or group.
        b.dispose();
        assert_eq!(b.work_counts().nodes_created, 3);
        assert_eq!(b.work_counts().nodes_removed, 1);
        assert_eq!(group.work_counts(), before_remove);

        // A follow-up turn enters only the remaining member while keeping retired totals intact.
        group
            .run(engine.turn(), |js| {
                js.evaluate_script("a.setProperty(__aBox, 'class', 'active'); 'ok'")
            })
            .expect("follow-up turn on remaining surface");
        let after_followup = group.work_counts();
        assert_eq!(
            after_followup.saturating_sub(before_remove),
            WorkCounts {
                bridge_calls: 1,
                nodes_created: 0,
                nodes_removed: 0,
                bridges_entered: 1,
                docs_mutated: 1,
            }
        );
        assert_eq!(
            after_followup,
            WorkCounts {
                bridge_calls: 12,
                nodes_created: 5,
                nodes_removed: 1,
                bridges_entered: 3,
                docs_mutated: 3,
            }
        );

        group.dispose();
        assert_eq!(a.work_counts().nodes_removed, 0);
        assert_eq!(group.work_counts(), after_followup);
    }
}
