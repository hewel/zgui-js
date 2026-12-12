//! Generation-owned shell requests and monitor subscriptions. No platform work runs inside JS.
use std::{cell::{Cell, RefCell}, collections::BTreeMap, rc::{Rc, Weak}, sync::{Arc, atomic::{AtomicU64, Ordering}}};

use js_runtime::{
    JsResult, PendingException, new_closure, register_teardown_hook,
    v8::{self, Array, Function, Global, Local, Object, PinScope, Value},
    v8_helpers::{alloc_string, get_prop, parse_json_bytes, set_method, set_prop, set_readonly_prop,
        throw_range_error, throw_reference_error, throw_type_error},
};
use serde::{Deserialize, Serialize};
use ui_bridge::{UiBridge, try_decode_native_node};
use zgui::{geom::{Css, CssPx, Edges, Point, Rect, Size}, platform::{ExclusiveZone, InputRect, InputRegion, KeyboardInteractivity, Layer, LayerPlacement, MonitorInfo, MonitorTarget, SessionLockState, WakeReason, Waker}, runtime::{BlurRegistration, BlurSlot}, view::DocumentId};
use zgui::platform::BackgroundBlurMode;
use zgui_dom::NodeKey;

use crate::{assets::{ContractFailure, MAX_SAFE_ID}, extensions::bridge::base_shell_referrer, session::Session, work::service_error};

mod popup;
mod window;
pub(crate) use popup::PopupSpec;
use popup::{WantedPopup, duplicate_name};
pub(crate) use window::ShellWindowSpec;
use window::WantedWindow;

pub(crate) const MAX_LAYERS: usize = 32;
const MAX_LAYER_NAMESPACE_BYTES: usize = 256;
const MAX_SUBSCRIPTIONS: usize = 64;
const MAX_INPUT_RECTS: u32 = 256;
const MAX_BLUR_RECTS: u32 = 256;
const MAX_BLUR_NODES: u32 = 1024;
static NEXT_LOCK_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DesiredInput {
    fixed: InputRegion,
    binding: Option<(DocumentId, Vec<NodeKey>)>,
}

impl DesiredInput {
    pub(crate) fn install(&self, window: &mut zgui::runtime::Window) {
        let nodes = self.binding.as_ref()
            .filter(|(document, _)| *document == window.document_id())
            .map_or_else(Vec::new, |(_, nodes)| nodes.clone());
        window.set_shell_input(self.fixed.clone(), nodes);
    }
}

/// Owned normalized background blur intent stored on shell surface specs.
///
/// `None`, `Full`, and `Rects` remain valid before the target surface mounts; `Nodes` binds
/// strictly to the target mounted document instance (`DocumentId`) so named-layer recreation
/// reusing the same shell request ID never inherits stale node handles.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum DesiredBlur {
    #[default]
    None,
    Full,
    Rects(Vec<Rect<CssPx, Css>>),
    Nodes {
        document: DocumentId,
        nodes: Vec<NodeKey>,
        min_opacity: f64,
    },
}

impl DesiredBlur {
    /// Convert into a runtime [`BlurRegistration`] for the window owning `target_document`.
    #[must_use]
    pub(crate) fn to_registration(&self, target_document: DocumentId) -> BlurRegistration {
        match self {
            Self::None => BlurRegistration::None,
            Self::Full => BlurRegistration::Full,
            Self::Rects(rects) => BlurRegistration::Rects(rects.clone()),
            Self::Nodes { document, nodes, min_opacity } => {
                if *document == target_document {
                    BlurRegistration::Nodes {
                        nodes: nodes.clone(),
                        min_opacity: *min_opacity,
                    }
                } else {
                    BlurRegistration::None
                }
            }
        }
    }
}

#[derive(Clone)]
struct AttachedBlurTarget {
    document: DocumentId,
    bridge: Rc<UiBridge>,
    slot: Option<Rc<BlurSlot>>,
}

fn allocate_lock_id(next: &AtomicU64) -> Option<u64> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        (id <= MAX_SAFE_ID).then(|| id + 1)
    }).ok()
}

/// One named output, with physical desktop geometry, compositor logical extent, and advertised scale.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Monitor {
    pub id: String,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_height: Option<f64>,
    pub scale: f64,
    pub refresh_rate_milli_hz: Option<u32>,
}

impl Monitor {
    /// Compositor-reported logical width, falling back to `width / scale`.
    pub(crate) fn logical_width(&self) -> f64 {
        self.logical_width.unwrap_or_else(|| self.width / self.scale)
    }

    /// Compositor-reported logical height, falling back to `height / scale`.
    pub(crate) fn logical_height(&self) -> f64 {
        self.logical_height.unwrap_or_else(|| self.height / self.scale)
    }

    /// Populate explicit logical dimensions from `width / scale` and `height / scale` when absent.
    pub(crate) fn normalize_logical_size(&mut self) {
        if self.logical_width.is_none() {
            self.logical_width = Some(self.width / self.scale);
        }
        if self.logical_height.is_none() {
            self.logical_height = Some(self.height / self.scale);
        }
    }

    /// Only named outputs can be targeted by layer-shell.
    pub(crate) fn snapshot(monitors: &[MonitorInfo]) -> Vec<Self> {
        let mut result: Vec<_> = monitors.iter().filter_map(|monitor| {
            let name = monitor.name.as_ref()?.to_string();
            let logical = monitor.logical_size();
            Some(Self {
                id: name.clone(), name,
                x: f64::from(monitor.position.x.0), y: f64::from(monitor.position.y.0),
                width: f64::from(monitor.size.width.0), height: f64::from(monitor.size.height.0),
                logical_width: Some(f64::from(logical.width.0)),
                logical_height: Some(f64::from(logical.height.0)),
                scale: monitor.scale_factor, refresh_rate_milli_hz: monitor.refresh_rate_millihertz,
            })
        }).collect();
        result.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        result
    }
}

/// Desired native configuration. The output and namespace of a live role cannot change.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LayerSpec {
    pub name: String,
    pub placement: LayerPlacement,
    pub size: Size<CssPx, Css>,
    pub input: DesiredInput,
    pub blur: DesiredBlur,
}

struct WantedLayer {
    spec: LayerSpec,
    attach: Global<Function>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockSpec {
    pub name: String,
    pub monitor: String,
}

struct WantedLock {
    spec: LockSpec,
    attach: Global<Function>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockCommand { Request, Unlock }


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Authority { Denied, Allowed }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContractPolicy { Throw, Sticky }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle { Loading, Active, Stopping }

/// Fixed generation identity, authority, and initial compositor state.
#[derive(Debug)]
pub(crate) struct ShellConfig {
    pub(crate) generation: u64,
    pub(crate) authority: Authority,
    pub(crate) window_authority: Authority,
    pub(crate) lock_authority: Authority,
    pub(crate) overlay_active: bool,
    pub(crate) lock_state: SessionLockState,
    pub(crate) contract: ContractPolicy,
}

#[derive(Clone, Copy)]
enum BlurSubscriptionKind {
    Supported,
    Mode,
}

/// Holds only generation-local requests, never a native surface or registry.
pub(crate) struct Shell {
    generation: u64,
    authority: Authority,
    window_authority: Authority,
    contract: ContractPolicy,
    failure: RefCell<Option<ContractFailure>>,
    life: Cell<Lifecycle>,
    monitors: RefCell<Vec<Monitor>>,
    subscriptions: Subscribers<u32>,
    reduced_motion: Cell<bool>,
    motion_subscribers: Subscribers<u32>,
    background_blur_mode: Cell<BackgroundBlurMode>,
    blur_support_subscribers: Subscribers<u32>,
    blur_mode_subscribers: Subscribers<u32>,
    layers: RefCell<BTreeMap<u32, WantedLayer>>,
    popups: RefCell<BTreeMap<u32, WantedPopup>>,
    windows: RefCell<BTreeMap<u32, WantedWindow>>,
    blur_targets: RefCell<BTreeMap<u32, AttachedBlurTarget>>,
    next_id: Cell<u32>,
    lock_authority: Authority,
    overlay_active: bool,
    lock_fenced: Cell<bool>,
    lock_state: Cell<SessionLockState>,
    lock_command: Cell<Option<LockCommand>>,
    lock_subscriptions: Subscribers<u64>,
    lock_surfaces: RefCell<BTreeMap<u32, WantedLock>>,
    in_cleanup: Cell<bool>,
    cleanup_jobs: Cell<bool>,
    lock_dirty: Cell<bool>,
    dirty: Cell<bool>,
    anchor_dirty: Cell<bool>,
    waker: Arc<dyn Waker>,
}

type Subscribers<Id> = RefCell<BTreeMap<Id, Global<Function>>>;

fn scoped_callback<'s, Id: Ord>(
    s: &mut PinScope<'s, '_>,
    subscribers: &Subscribers<Id>,
    id: Id,
) -> Option<Local<'s, Function>> {
    subscribers.borrow().get(&id).map(|callback| Local::new(s, callback))
}

fn call<'s>(
    s: &mut PinScope<'s, '_>,
    callback: Local<'s, Function>,
    args: &[Local<'s, Value>],
) -> JsResult<()> {
    let receiver = v8::undefined(s).into();
    callback.call(s, receiver, args).ok_or(PendingException)?;
    Ok(())
}

fn notify_preference<'s, Id: Copy + Ord>(
    s: &mut PinScope<'s, '_>,
    subscribers: &Subscribers<Id>,
    value: Local<'s, Value>,
) -> JsResult<()> {
    let ids: Vec<_> = subscribers.borrow().keys().copied().collect();
    for id in ids {
        if let Some(callback) = scoped_callback(s, subscribers, id) {
            call(s, callback, &[value])?;
        }
    }
    Ok(())
}

fn host_method<'s>(
    s: &mut PinScope<'s, '_>,
    api: Local<'s, Object>,
    name: &str,
    f: impl for<'a, 'i> Fn(
        &mut PinScope<'a, 'i>,
        v8::FunctionCallbackArguments<'a>,
        v8::ReturnValue<'a, Value>,
    ) -> JsResult<()> + 'static,
) -> JsResult<()> {
    let callback = new_closure(s, move |s, args, rv| {
        let _ = f(s, args, rv);
    })?;
    set_method(s, api, name, callback)
}

fn function<'s>(
    s: &mut PinScope<'s, '_>,
    value: Local<'s, Value>,
    message: &str,
) -> JsResult<Local<'s, Function>> {
    Local::<Function>::try_from(value).map_err(|_| throw_type_error(s, message))
}

fn throw_service<T>(s: &mut PinScope<'_, '_>, code: &str, message: &str) -> JsResult<T> {
    let error = service_error(s, code, message)?;
    s.throw_exception(error.into());
    Err(PendingException)
}

impl Shell {
    /// Fixes generation authority before preflight; creation opens only for mount.
    pub(crate) fn new(config: ShellConfig, waker: Arc<dyn Waker>) -> Rc<Self> {
        let ShellConfig { generation, authority, window_authority, lock_authority, overlay_active, lock_state, contract } = config;
        Rc::new(Self { generation, authority, window_authority, contract, failure: RefCell::new(None), life: Cell::new(Lifecycle::Loading),
            monitors: RefCell::new(Vec::new()), subscriptions: RefCell::new(BTreeMap::new()),
            reduced_motion: Cell::new(false), motion_subscribers: RefCell::new(BTreeMap::new()),
            background_blur_mode: Cell::new(BackgroundBlurMode::None),
            blur_support_subscribers: RefCell::new(BTreeMap::new()),
            blur_mode_subscribers: RefCell::new(BTreeMap::new()),
            layers: RefCell::new(BTreeMap::new()),
            popups: RefCell::new(BTreeMap::new()), windows: RefCell::new(BTreeMap::new()),
            blur_targets: RefCell::new(BTreeMap::new()),
            lock_authority, overlay_active, lock_fenced: Cell::new(false), lock_state: Cell::new(lock_state),
            lock_command: Cell::new(None), lock_subscriptions: RefCell::new(BTreeMap::new()),
            lock_dirty: Cell::new(false),
            lock_surfaces: RefCell::new(BTreeMap::new()), in_cleanup: Cell::new(false),
            cleanup_jobs: Cell::new(false),
            next_id: Cell::new(1), dirty: Cell::new(false), anchor_dirty: Cell::new(false), waker })
    }

    pub(crate) fn activate(&self) { self.life.set(Lifecycle::Active); }
    pub(crate) fn clear(&self) {
        self.layers.borrow_mut().clear();
        self.popups.borrow_mut().clear();
        self.windows.borrow_mut().clear();
        self.blur_targets.borrow_mut().clear();
        self.subscriptions.borrow_mut().clear();
        self.motion_subscribers.borrow_mut().clear();
        self.blur_support_subscribers.borrow_mut().clear();
        self.blur_mode_subscribers.borrow_mut().clear();
        self.lock_surfaces.borrow_mut().clear();
        self.lock_subscriptions.borrow_mut().clear();
        self.lock_command.take();
    }
    pub(crate) fn begin_stop(&self) { self.life.set(Lifecycle::Stopping); }
    pub(crate) fn failure(&self) -> Option<ContractFailure> { self.failure.borrow().clone() }
    pub(crate) fn callback_count(&self) -> usize {
        self.layers.borrow().len() + self.subscriptions.borrow().len()
            + self.motion_subscribers.borrow().len()
            + self.blur_support_subscribers.borrow().len()
            + self.blur_mode_subscribers.borrow().len()
            + 2 * self.popups.borrow().len() + 2 * self.windows.borrow().len()
            + self.lock_surfaces.borrow().len() + self.lock_subscriptions.borrow().len()
    }
    pub(crate) fn is_dirty(&self) -> bool { self.dirty.get() }
    pub(crate) fn locks_are_dirty(&self) -> bool { self.lock_dirty.get() }
    pub(crate) fn take_lock_dirty(&self) -> bool { self.lock_dirty.replace(false) }
    pub(crate) fn has_lock_command(&self) -> bool { self.lock_command.get().is_some() }

    /// Revoke this generation's lock commands and creation without blocking teardown.
    pub(crate) fn fence_lock_authority(&self) {
        self.lock_fenced.set(true);
        self.lock_command.take();
    }

    /// Retention is determined by the compositor, independent of generation authority.
    pub(crate) fn lock_is_retained(&self) -> bool { self.lock_state.get().is_retained() }

    pub(crate) fn take_lock_command(&self) -> Option<LockCommand> { self.lock_command.take() }

    pub(crate) fn with_cleanup<T>(&self, cleanup: impl FnOnce() -> T) -> T {
        let previous = self.in_cleanup.replace(true);
        let result = cleanup();
        self.in_cleanup.set(previous);
        result
    }

    /// Keep teardown restrictions in effect while disposer continuations can still run.
    pub(crate) fn mark_cleanup_jobs_pending(&self) { self.cleanup_jobs.set(true); }

    /// Release the teardown barrier once the engine's job queue is empty.
    pub(crate) fn clear_cleanup_jobs_pending(&self) { self.cleanup_jobs.set(false); }

    /// Block new registrations both inside the disposer and its pending jobs.
    pub(crate) fn cleanup_in_progress(&self) -> bool { self.in_cleanup.get() || self.cleanup_jobs.get() }

    pub(crate) fn update_lock_state(&self, state: SessionLockState) -> bool {
        if self.lock_state.replace(state) == state { return false; }
        self.lock_dirty.set(true);
        if state != SessionLockState::Locked && self.lock_command.get() == Some(LockCommand::Unlock) {
            self.lock_command.take();
        }
        !self.lock_fenced.get() && !self.lock_subscriptions.borrow().is_empty()
    }

    pub(crate) fn dispatch_lock_state(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        let state = alloc_string(s, self.lock_state.get().as_str())?;
        notify_preference(s, &self.lock_subscriptions, state.into())
    }

    pub(crate) fn lock_specs(&self) -> BTreeMap<u32, LockSpec> {
        self.lock_surfaces.borrow().iter().map(|(&id, wanted)| (id, wanted.spec.clone())).collect()
    }

    pub(crate) fn owns_lock(&self, id: u32) -> bool { self.lock_surfaces.borrow().contains_key(&id) }
    pub(crate) fn take_dirty(&self) -> bool { self.dirty.replace(false) }
    pub(crate) fn take_anchor_dirty(&self) -> bool { self.anchor_dirty.replace(false) }

    /// Snapshot the bounded set only when requests or outputs change.
    pub(crate) fn specs(&self) -> BTreeMap<u32, LayerSpec> {
        self.layers.borrow().iter().map(|(&id, layer)| (id, layer.spec.clone())).collect()
    }

    pub(crate) fn attach<'s>(
        &self,
        s: &mut PinScope<'s, '_>,
        id: u32,
    ) -> Option<Local<'s, Function>> {
        self.layers.borrow().get(&id).map(|layer| Local::new(s, &layer.attach))
            .or_else(|| self.popups.borrow().get(&id).map(|wanted| Local::new(s, &wanted.attach)))
            .or_else(|| self.windows.borrow().get(&id).map(|wanted| Local::new(s, &wanted.attach)))
            .or_else(|| self.lock_surfaces.borrow().get(&id).map(|wanted| Local::new(s, &wanted.attach)))
    }

    pub(crate) fn owns(&self, id: u32) -> bool { self.layers.borrow().contains_key(&id) }

    fn named_surface(&self, name: &str) -> Option<u32> {
        self.layers.borrow().iter().find_map(|(&id, layer)| (layer.spec.name == name).then_some(id))
            .or_else(|| self.popups.borrow().iter().find_map(|(&id, popup)| (popup.spec.name == name).then_some(id)))
            .or_else(|| self.windows.borrow().iter().find_map(|(&id, window)| (window.spec.name == name).then_some(id)))
    }

    #[must_use]
    fn name_is_taken(&self, name: &str) -> bool {
        self.named_surface(name).is_some()
            || self.lock_surfaces.borrow().values().any(|wanted| wanted.spec.name == name)
    }

    pub(crate) fn updated_input(&self, id: u32, current: &DesiredInput) -> Option<DesiredInput> {
        let layers = self.layers.borrow();
        if let Some(layer) = layers.get(&id) {
            return (layer.spec.input != *current).then(|| layer.spec.input.clone());
        }
        drop(layers);
        let popups = self.popups.borrow();
        let input = &popups.get(&id)?.spec.input;
        (input != current).then(|| input.clone())
    }

    /// Bind a mounted non-lock shell surface's bridge and live window blur slot, seeding any
    /// pre-mount non-node blur intent immediately before the surface's first composition.
    pub(crate) fn attach_blur_target(
        &self,
        id: u32,
        document: DocumentId,
        bridge: Rc<UiBridge>,
        slot: Option<Rc<BlurSlot>>,
    ) {
        let initial = self.current_blur(id);
        if let Some(slot) = &slot {
            slot.set(initial.to_registration(document));
        }
        self.blur_targets.borrow_mut().insert(id, AttachedBlurTarget { document, bridge, slot });
    }

    /// Detach the mounted blur target for `id` when its native document closes or recreates.
    pub(crate) fn detach_blur_target(&self, id: u32) {
        self.blur_targets.borrow_mut().remove(&id);
    }

    fn blur_target(&self, id: u32) -> Option<AttachedBlurTarget> {
        self.blur_targets.borrow().get(&id).cloned()
    }

    fn current_blur(&self, id: u32) -> DesiredBlur {
        if let Some(layer) = self.layers.borrow().get(&id) {
            return layer.spec.blur.clone();
        }
        if let Some(popup) = self.popups.borrow().get(&id) {
            return popup.spec.blur.clone();
        }
        if let Some(window) = self.windows.borrow().get(&id) {
            return window.spec.blur.clone();
        }
        DesiredBlur::None
    }

    /// Store the new inventory before dispatch; subscriptions added in dispatch start current.
    pub(crate) fn set_monitors(&self, monitors: &[Monitor]) -> bool {
        let mut current = self.monitors.borrow_mut();
        if current.as_slice() == monitors { return false; }
        current.clear();
        current.extend_from_slice(monitors);
        self.dirty.set(true);
        self.lock_dirty.set(true);
        !self.subscriptions.borrow().is_empty()
    }

    pub(crate) fn seed_reduced_motion(&self, reduced: bool) {
        self.reduced_motion.set(reduced);
    }

    pub(crate) fn dispatch_reduced_motion(&self, s: &mut PinScope<'_, '_>, reduced: bool) -> JsResult<()> {
        let value = v8::Boolean::new(s, reduced);
        notify_preference(s, &self.motion_subscribers, value.into())
    }

    pub(crate) fn seed_background_blur_mode(&self, mode: BackgroundBlurMode) {
        self.background_blur_mode.set(mode);
    }

    pub(crate) fn dispatch_background_blur_mode(&self, s: &mut PinScope<'_, '_>, previous: BackgroundBlurMode) -> JsResult<()> {
        let mode = self.background_blur_mode.get();
        if mode != previous {
            let value = alloc_string(s, mode.as_str())?;
            notify_preference(s, &self.blur_mode_subscribers, value.into())?;
            if mode.is_supported() != previous.is_supported() {
                let value = v8::Boolean::new(s, mode.is_supported());
                notify_preference(s, &self.blur_support_subscribers, value.into())?;
            }
        }
        Ok(())
    }

    fn blur_subscribers(&self, kind: BlurSubscriptionKind) -> &Subscribers<u32> {
        match kind {
            BlurSubscriptionKind::Supported => &self.blur_support_subscribers,
            BlurSubscriptionKind::Mode => &self.blur_mode_subscribers,
        }
    }

    pub(crate) fn dispatch_monitors(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        let ids: Vec<_> = self.subscriptions.borrow().keys().copied().collect();
        for id in ids {
            if let Some(callback) = scoped_callback(s, &self.subscriptions, id) {
                let initial = self.monitor_array(s)?;
                call(s, callback, &[initial])?;
            }
        }
        Ok(())
    }

    fn monitor_array<'s>(&self, s: &mut PinScope<'s, '_>) -> JsResult<Local<'s, Value>> {
        let json = serde_json::to_vec(&*self.monitors.borrow()).expect("monitor snapshots serialize");
        parse_json_bytes(s, &json)
    }

    fn require_authority(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.authority == Authority::Allowed { return Ok(()); }
        self.capability_error(s, "shell surfaces require capabilities.shellSurfaces")
    }

    fn require_window_authority(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.window_authority == Authority::Allowed { return Ok(()); }
        self.capability_error(s, "window surfaces require a primary window or capabilities.shellSurfaces")
    }

    fn require_lock_authority(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.lock_authority == Authority::Allowed { return Ok(()); }
        self.capability_error(s, "session lock requires capabilities.sessionLock and backend support")
    }

    fn require_lock_caller(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if base_shell_referrer(s, self.overlay_active).is_some() { return Ok(()); }
        self.capability_error(s, "session lock APIs are restricted to the base shell")
    }

    fn capability_error(&self, s: &mut PinScope<'_, '_>, message: &str) -> JsResult<()> {
        if self.contract == ContractPolicy::Sticky {
            self.failure.borrow_mut().get_or_insert_with(|| ContractFailure { code: "E_CAPABILITY", message: message.into() });
        }
        throw_service(s, "E_CAPABILITY", message)
    }

    fn require_active(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.life.get() == Lifecycle::Active { Ok(()) }
        else { Err(throw_type_error(s, "shell work is unavailable during preflight or disposal")) }
    }

    fn require_creation(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        self.require_active(s)?;
        if self.cleanup_in_progress() { return Err(throw_type_error(s, "shell work is unavailable during disposal")); }
        Ok(())
    }

    fn require_lock_command(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        self.require_lock_caller(s)?;
        self.require_lock_authority(s)?;
        if self.lock_fenced.get() { return self.capability_error(s, "session lock authority has been revoked"); }
        self.require_creation(s)
    }

    fn id(&self, s: &mut PinScope<'_, '_>) -> JsResult<u32> {
        let id = self.next_id.get();
        self.next_id.set(id.checked_add(1).ok_or_else(|| throw_range_error(s, "shell identifiers exhausted"))?);
        Ok(id)
    }

    fn changed(&self) {
        if !self.dirty.replace(true) { self.waker.wake(WakeReason::AppWork); }
    }

    fn anchor_changed(&self) {
        if !self.anchor_dirty.replace(true) { self.waker.wake(WakeReason::AppWork); }
    }

    /// Install the session-level bridge independently of all native documents.
    pub(crate) fn install<'s>(self: &Rc<Self>, s: &mut PinScope<'s, '_>) -> JsResult<Local<'s, Object>> {
        let weak = Rc::downgrade(self);
        register_teardown_hook(s, move || {
            if let Some(shell) = weak.upgrade() {
                shell.clear();
            }
        })?;
        let api = Object::new(s);
        let generation = self.generation as f64;
        let get_generation = new_closure(s, move |s, _, mut rv| rv.set(v8::Number::new(s, generation).into()))?;
        // This entry was defined as non-enumerable, non-writable, and non-configurable.
        let key = alloc_string(s, "getSessionGeneration")?;
        if !api.define_own_property(s, key.into(), get_generation.into(),
            v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_DELETE | v8::PropertyAttribute::DONT_ENUM,
        ).ok_or(PendingException)? {
            return Err(throw_type_error(s, "cannot define getSessionGeneration"));
        }
        let weak = Rc::downgrade(self);
        host_method(s, api, "subscribeMonitors", move |s, args, mut rv| {
            let callback = function(s, args.get(0), "monitor subscriber must be a function")?;
            let shell = owner(&weak, s)?;
            shell.require_creation(s)?;
            if shell.subscriptions.borrow().len() >= MAX_SUBSCRIPTIONS {
                return Err(throw_range_error(s, "monitor subscription limit reached"));
            }
            let id = shell.id(s)?;
            let initial = shell.monitor_array(s)?;
            let weak = weak.clone();
            let unsubscribe = new_closure(s, move |_, _, _| {
                if let Some(shell) = weak.upgrade() { shell.subscriptions.borrow_mut().remove(&id); }
            })?;
            let callback_root = Global::new(s, callback);
            shell.subscriptions.borrow_mut().insert(id, callback_root);
            if let Err(error) = call(s, callback, &[initial]) {
                shell.subscriptions.borrow_mut().remove(&id);
                return Err(error);
            }
            rv.set(unsubscribe.into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "getReducedMotion", move |s, _, mut rv| {
            let reduced = owner(&weak, s)?.reduced_motion.get();
            rv.set(v8::Boolean::new(s, reduced).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "subscribeReducedMotion", move |s, args, mut rv| {
            let callback = function(s, args.get(0), "reduced-motion subscriber must be a function")?;
            let shell = owner(&weak, s)?;
            shell.require_creation(s)?;
            if shell.motion_subscribers.borrow().len() >= MAX_SUBSCRIPTIONS {
                return Err(throw_range_error(s, "reduced-motion subscription limit reached"));
            }
            let id = shell.id(s)?;
            let weak = weak.clone();
            let unsubscribe = new_closure(s, move |_, _, _| {
                if let Some(shell) = weak.upgrade() {
                    shell.motion_subscribers.borrow_mut().remove(&id);
                }
            })?;
            shell.motion_subscribers.borrow_mut().insert(id, Global::new(s, callback));
            rv.set(unsubscribe.into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "getBackgroundBlurSupported", move |s, _, mut rv| {
            let supported = owner(&weak, s)?.background_blur_mode.get().is_supported();
            rv.set(v8::Boolean::new(s, supported).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "getBackgroundBlurMode", move |s, _, mut rv| {
            let mode = owner(&weak, s)?.background_blur_mode.get().as_str();
            rv.set(alloc_string(s, mode)?.into());
            Ok(())
        })?;
        for (name, kind) in [
            ("subscribeBackgroundBlurSupported", BlurSubscriptionKind::Supported),
            ("subscribeBackgroundBlurMode", BlurSubscriptionKind::Mode),
        ] {
            let weak = Rc::downgrade(self);
            host_method(s, api, name, move |s, args, mut rv| {
                let callback = function(s, args.get(0), "background-blur subscriber must be a function")?;
                let shell = owner(&weak, s)?;
                shell.require_creation(s)?;
                let subs = shell.blur_subscribers(kind);
                if subs.borrow().len() >= MAX_SUBSCRIPTIONS {
                    return Err(throw_range_error(s, "background-blur subscription limit reached"));
                }
                let id = shell.id(s)?;
                let weak = weak.clone();
                let unsubscribe = new_closure(s, move |_, _, _| {
                    if let Some(shell) = weak.upgrade() {
                        shell.blur_subscribers(kind).borrow_mut().remove(&id);
                    }
                })?;
                subs.borrow_mut().insert(id, Global::new(s, callback));
                rv.set(unsubscribe.into());
                Ok(())
            })?;
        }
        let weak = Rc::downgrade(self);
        host_method(s, api, "openLayer", move |s, args, mut rv| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            shell.require_creation(s)?;
            let name = string(s, args.get(0), "shell surface name")?;
            if name == "main" || !valid_name(&name) { return Err(throw_type_error(s, "invalid or reserved shell surface name")); }
            let (placement, size) = placement(s, args.get(1))?;
            let attach = function(s, args.get(2), "shell surface content must be a function")?;
            if shell.layers.borrow().len() + shell.popups.borrow().len() + shell.windows.borrow().len() >= MAX_LAYERS {
                return Err(throw_range_error(s, "shell surface limit reached"));
            }
            if shell.name_is_taken(&name) { return Err(duplicate_name(s)); }
            let id = shell.id(s)?;
            shell.layers.borrow_mut().insert(id, WantedLayer { spec: LayerSpec { name, placement, size, input: DesiredInput::default(), blur: DesiredBlur::None }, attach: Global::new(s, attach) });
            shell.changed();
            rv.set(v8::Integer::new_from_unsigned(s, id).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "updateLayer", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            shell.require_active(s)?;
            let id = layer_id(s, args.get(0))?;
            let (placement, size) = placement(s, args.get(1))?;
            let mut layers = shell.layers.borrow_mut();
            let Some(layer) = layers.get_mut(&id) else {
                drop(layers);
                return Err(throw_reference_error(s, "shell surface is no longer owned"));
            };
            if layer.spec.placement.monitor != placement.monitor {
                drop(layers);
                return Err(throw_type_error(s, "changing an output requires a new shell surface"));
            }
            if layer.spec.placement.namespace != placement.namespace {
                drop(layers);
                return Err(throw_type_error(s, "changing a layer namespace requires a new shell surface"));
            }
            if layer.spec.placement != placement || layer.spec.size != size {
                layer.spec.placement = placement;
                layer.spec.size = size;
                drop(layers);
                shell.changed();
            }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "closeLayer", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            if shell.life.get() != Lifecycle::Stopping { shell.require_active(s)?; }
            let id = layer_id(s, args.get(0))?;
            if shell.layers.borrow_mut().remove(&id).is_some() { shell.changed(); }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "setInputRegion", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            if shell.life.get() == Lifecycle::Stopping { return Ok(()); }
            shell.require_active(s)?;
            let id = layer_id(s, args.get(0))?;
            let target = shell.blur_target(id);
            let input = desired_input(s, args.get(1), target.as_ref())?;
            if let Some((document, _)) = &input.binding
                && !shell.blur_target(id).is_some_and(|live| live.document == *document && !live.bridge.is_disposed())
            {
                return Err(throw_reference_error(s, "shell surface mount instance is no longer active"));
            }
            let mut layers = shell.layers.borrow_mut();
            if let Some(layer) = layers.get_mut(&id) {
                if layer.spec.input != input { layer.spec.input = input; shell.changed(); }
                return Ok(());
            }
            drop(layers);
            let mut popups = shell.popups.borrow_mut();
            let Some(popup) = popups.get_mut(&id) else { return Ok(()); };
            if popup.spec.input != input { popup.spec.input = input; shell.changed(); }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "setBlurRegion", move |s, args, _| {
            let shell = owner(&weak, s)?;
            if shell.authority == Authority::Denied && shell.window_authority == Authority::Denied {
                shell.require_authority(s)?;
            }
            if shell.life.get() == Lifecycle::Stopping { return Ok(()); }
            shell.require_active(s)?;
            let id = layer_id(s, args.get(0))?;
            if shell.owns_lock(id) {
                return Err(throw_type_error(s, "session lock surfaces do not support blurRegion"));
            }
            enum BlurOwner { Layer, Popup, Window }
            let target = if shell.owns(id) {
                shell.require_authority(s)?;
                BlurOwner::Layer
            } else if shell.owns_popup(id) {
                shell.require_authority(s)?;
                BlurOwner::Popup
            } else if shell.owns_window(id) {
                shell.require_window_authority(s)?;
                BlurOwner::Window
            } else {
                return Err(throw_reference_error(s, "shell surface is no longer owned"));
            };
            // JS getters can close the surface or replace its mounted document.
            let initial_target = shell.blur_target(id);
            let blur = blur_region(s, args.get(1), initial_target.as_ref())?;
            if shell.life.get() == Lifecycle::Stopping {
                return Ok(());
            }
            shell.require_active(s)?;
            let current_target = shell.blur_target(id);
            if let DesiredBlur::Nodes { document, .. } = &blur {
                let same_instance = current_target
                    .as_ref()
                    .is_some_and(|live| live.document == *document && !live.bridge.is_disposed());
                if !same_instance {
                    return Err(throw_reference_error(s, "shell surface mount instance is no longer active"));
                }
            }
            let updated = match target {
                BlurOwner::Layer => {
                    let mut layers = shell.layers.borrow_mut();
                    let layer = layers.get_mut(&id).ok_or_else(|| throw_reference_error(s, "shell surface is no longer owned"))?;
                    let changed = layer.spec.blur != blur;
                    if changed { layer.spec.blur = blur.clone(); }
                    changed
                }
                BlurOwner::Popup => {
                    let mut popups = shell.popups.borrow_mut();
                    let popup = popups.get_mut(&id).ok_or_else(|| throw_reference_error(s, "shell surface is no longer owned"))?;
                    let changed = popup.spec.blur != blur;
                    if changed { popup.spec.blur = blur.clone(); }
                    changed
                }
                BlurOwner::Window => {
                    let mut windows = shell.windows.borrow_mut();
                    let window = windows.get_mut(&id).ok_or_else(|| throw_reference_error(s, "shell surface is no longer owned"))?;
                    let changed = window.spec.blur != blur;
                    if changed { window.spec.blur = blur.clone(); }
                    changed
                }
            };
            if let Some(live) = current_target
                && let Some(slot) = live.slot
            {
                slot.set(blur.to_registration(live.document));
            } else if updated {
                shell.changed();
            }
            Ok(())
        })?;
        self.install_popup(s, api)?;
        self.install_window(s, api)?;
        self.install_lock(s, api)?;
        let global = s.get_current_context().global(s);
        set_prop(s, global, "__zguiShell", api.into())?;
        Ok(api)
    }

    /// Exposes generation-wide stylesheet operations without looking up a mount region.
    pub(crate) fn install_stylesheet_api<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        api: Local<'s, Object>,
        session: &Rc<Session>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        let session = Rc::downgrade(session);
        let install = session.clone();
        host_method(s, api, "installStylesheet", move |s, args, _| {
            let name = string(s, args.get(0), "stylesheet name")?;
            let css = string(s, args.get(1), "stylesheet CSS")?;
            let shell = owner(&weak, s)?;
            shell.require_creation(s)?;
            let key = shell.stylesheet_key(s, &name)?;
            let session = install.upgrade().ok_or_else(|| throw_reference_error(s, "shell session is disposed"))?;
            if let Err(diagnostic) = session.install_shell_stylesheet(key, css) {
                let message = format!("stylesheet {name} rejected: {diagnostic}");
                return throw_service(s, "E_STYLE_PROFILE", &message);
            }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "removeStylesheet", move |s, args, _| {
            let name = string(s, args.get(0), "stylesheet name")?;
            let shell = owner(&weak, s)?;
            if shell.life.get() != Lifecycle::Stopping { shell.require_active(s)?; }
            let key = shell.stylesheet_key(s, &name)?;
            // During Session::drop, retirement itself still clears the tracked sheets.
            if let Some(session) = session.upgrade() { session.remove_shell_stylesheet(&key); }
            Ok(())
        })
    }

    fn stylesheet_key(&self, s: &mut PinScope<'_, '_>, name: &str) -> JsResult<String> {
        ui_bridge::validate_stylesheet_name(s, name)?;
        // A staged successor can share the primary window with its predecessor.
        Ok(format!("shell:{}:{name}", self.generation))
    }

    fn install_lock<'s>(self: &Rc<Self>, s: &mut PinScope<'s, '_>, api: Local<'s, Object>) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        host_method(s, api, "requestSessionLock", move |s, args, mut rv| {
            let shell = owner(&weak, s)?;
            shell.require_lock_command(s)?;
            let callback = function(s, args.get(0), "session lock observer must be a function")?;
            if shell.lock_subscriptions.borrow().len() >= MAX_SUBSCRIPTIONS {
                return Err(throw_range_error(s, "session lock subscription limit reached"));
            }
            let id = allocate_lock_id(&NEXT_LOCK_ID)
                .ok_or_else(|| throw_range_error(s, "session lock request identifiers exhausted"))?;
            let handle = Object::new(s);
            let id_value = v8::Number::new(s, id as f64);
            set_readonly_prop(s, handle, "id", id_value.into())?;
            let unlock = weak.clone();
            host_method(s, handle, "unlock", move |s, _, _| {
                let session = owner(&unlock, s)?;
                session.require_lock_command(s)?;
                if !session.lock_subscriptions.borrow().contains_key(&id) {
                    return Err(throw_reference_error(s, "session lock handle was unsubscribed"));
                }
                if session.lock_state.get() != SessionLockState::Locked {
                    return Err(throw_type_error(s, "session is not locked"));
                }
                session.lock_command.set(Some(LockCommand::Unlock));
                session.waker.wake(WakeReason::AppWork);
                Ok(())
            })?;
            let unsubscribe = weak.clone();
            let unsubscribe = new_closure(s, move |_, _, _| {
                if let Some(shell) = unsubscribe.upgrade() { shell.lock_subscriptions.borrow_mut().remove(&id); }
            })?;
            set_method(s, handle, "unsubscribe", unsubscribe)?;
            let state = alloc_string(s, shell.lock_state.get().as_str())?;
            shell.lock_subscriptions.borrow_mut().insert(id, Global::new(s, callback));
            if let Err(error) = call(s, callback, &[state.into()]) {
                shell.lock_subscriptions.borrow_mut().remove(&id);
                return Err(error);
            }
            if shell.lock_command.get().is_none() { shell.lock_command.set(Some(LockCommand::Request)); }
            shell.waker.wake(WakeReason::AppWork);
            rv.set(handle.into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "openLock", move |s, args, mut rv| {
            let shell = owner(&weak, s)?;
            shell.require_lock_command(s)?;
            let name = string(s, args.get(0), "lock surface name")?;
            if name == "main" || !valid_name(&name) { return Err(throw_type_error(s, "invalid or reserved shell surface name")); }
            let monitor = string(s, args.get(1), "output name")?;
            if monitor.is_empty() || monitor.len() > 256 { return Err(throw_type_error(s, "invalid output name")); }
            let attach = function(s, args.get(2), "lock surface content must be a function")?;
            if shell.name_is_taken(&name) { return Err(duplicate_name(s)); }
            let mut surfaces = shell.lock_surfaces.borrow_mut();
            if surfaces.len() >= MAX_LAYERS { return Err(throw_range_error(s, "lock surface limit reached")); }
            if surfaces.values().any(|wanted| wanted.spec.monitor == monitor) {
                return Err(throw_type_error(s, "output already owns a lock surface"));
            }
            let id = shell.id(s)?;
            surfaces.insert(id, WantedLock { spec: LockSpec { name, monitor }, attach: Global::new(s, attach) });
            if !shell.lock_dirty.replace(true) { shell.waker.wake(WakeReason::AppWork); }
            rv.set(v8::Integer::new_from_unsigned(s, id).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "closeLock", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_lock_caller(s)?;
            shell.require_lock_authority(s)?;
            if shell.life.get() != Lifecycle::Stopping { shell.require_active(s)?; }
            let id = layer_id(s, args.get(0))?;
            if shell.lock_surfaces.borrow_mut().remove(&id).is_some() && !shell.lock_dirty.replace(true) {
                shell.waker.wake(WakeReason::AppWork);
            }
            Ok(())
        })
    }
}

fn owner(weak: &Weak<Shell>, s: &mut PinScope<'_, '_>) -> JsResult<Rc<Shell>> {
    weak.upgrade().ok_or_else(|| throw_reference_error(s, "shell session is disposed"))
}


/// A bounded identifier usable as a single capture path component.
///
/// Permits ASCII uppercase letters so shell apps can compose surface names directly from real
/// Wayland output names such as `"DP-1"` or `"HDMI-A-2"`.
pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= 128 && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn layer_id(s: &mut PinScope<'_, '_>, value: Local<'_, Value>) -> JsResult<u32> {
    let id = number(s, value, "shell surface ID")?;
    if id.fract() != 0.0 || !(1.0..=f64::from(u32::MAX)).contains(&id) {
        return Err(throw_range_error(s, "invalid shell surface ID"));
    }
    Ok(id as u32)
}

fn placement<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>) -> JsResult<(LayerPlacement, Size<CssPx, Css>)> {
    let value = object(s, value, "layer placement requires an object")?;
    let output = get_prop(s, value, "output")?;
    let monitor = if output.is_undefined() { None } else {
        let name = string(s, output, "output")?;
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return Err(throw_type_error(s, "invalid layer output ID"));
        }
        Some(name)
    };
    let raw_namespace = get_prop(s, value, "namespace")?;
    let namespace = if raw_namespace.is_undefined() { None } else {
        let ns = string(s, raw_namespace, "namespace")?;
        if ns.is_empty() || ns.len() > MAX_LAYER_NAMESPACE_BYTES || ns.chars().any(char::is_control) {
            return Err(throw_type_error(s, "invalid layer namespace"));
        }
        Some(ns)
    };
    let layer = match optional_string(s, value, "layer", "top")?.as_str() {
        "background" => Layer::Background, "bottom" => Layer::Bottom, "top" => Layer::Top, "overlay" => Layer::Overlay,
        _ => return Err(throw_type_error(s, "invalid shell layer")),
    };
    let keyboard = match optional_string(s, value, "keyboard", "none")?.as_str() {
        "none" => KeyboardInteractivity::None, "on-demand" => KeyboardInteractivity::OnDemand, "exclusive" => KeyboardInteractivity::Exclusive,
        _ => return Err(throw_type_error(s, "invalid layer keyboard interactivity")),
    };
    let mut anchors = Edges::new(false, false, false, false);
    let edges = get_prop(s, value, "anchor")?;
    if !edges.is_undefined() {
        let edges = array(s, edges, "layer anchor requires an array")?;
        for index in 0..array_length(s, edges, 4, "layer anchor limit exceeded")? {
            let edge = edges.get_index(s, index).ok_or(PendingException)?;
            let anchored = match string(s, edge, "anchor edge")?.as_str() {
                "top" => &mut anchors.top, "right" => &mut anchors.right, "bottom" => &mut anchors.bottom, "left" => &mut anchors.left,
                _ => return Err(throw_type_error(s, "unknown layer anchor edge")),
            };
            if std::mem::replace(anchored, true) { return Err(throw_type_error(s, "duplicate layer anchor edge")); }
        }
    }
    let stretch_x = anchors.left && anchors.right;
    let stretch_y = anchors.top && anchors.bottom;
    let min_width = if stretch_x { 0.0 } else { 1.0 };
    let min_height = if stretch_y { 0.0 } else { 1.0 };
    let width = distance(s, value, "width", min_width, min_width)?;
    let height = distance(s, value, "height", min_height, min_height)?;
    let zone = get_prop(s, value, "exclusiveZone")?;
    let zone = if zone.is_undefined() { 0.0 } else { number(s, zone, "exclusiveZone")? };
    let exclusive_zone = if zone == -1.0 {
        ExclusiveZone::Ignore
    } else if zone == 0.0 {
        ExclusiveZone::Avoid
    } else if (0.0..=f64::from(i32::MAX)).contains(&zone) {
        ExclusiveZone::Reserve(CssPx(zone as f32))
    } else {
        return Err(throw_range_error(s, "exclusiveZone must be -1 or a nonnegative Wayland distance"));
    };
    let margin = get_prop(s, value, "margin")?;
    let margin = if margin.is_undefined() { Edges::new(CssPx(0.0), CssPx(0.0), CssPx(0.0), CssPx(0.0)) } else {
        let margin = object(s, margin, "layer margin requires an object")?;
        Edges::new(distance(s, margin, "top", 0.0, -16384.0)?, distance(s, margin, "right", 0.0, -16384.0)?,
            distance(s, margin, "bottom", 0.0, -16384.0)?, distance(s, margin, "left", 0.0, -16384.0)?)
    };
    let mut placement = LayerPlacement::new(layer)
        .with_anchors(anchors)
        .with_margin(margin)
        .with_exclusive_zone(exclusive_zone)
        .with_keyboard(keyboard);
    if let Some(name) = monitor {
        placement = placement.with_monitor(MonitorTarget::Name(name));
    }
    if let Some(ns) = namespace {
        placement = placement.with_namespace(ns);
    }
    Ok((placement, Size::new(width, height)))
}

fn distance<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Object>, key: &str, default: f64, min: f64) -> JsResult<CssPx> {
    let value = get_prop(s, value, key)?;
    let n = if value.is_undefined() { default } else { number(s, value, key)? };
    if !(min..=16384.0).contains(&n) || n.fract() != 0.0 {
        return Err(throw_range_error(s, &format!("invalid layer {key}: expected an integer in {min}..=16384")));
    }
    Ok(CssPx(n as f32))
}

fn desired_input<'s>(
    s: &mut PinScope<'s, '_>,
    value: Local<'s, Value>,
    target: Option<&AttachedBlurTarget>,
) -> JsResult<DesiredInput> {
    if value.is_array() || value.is_string() {
        return Ok(DesiredInput { fixed: input_region(s, value)?, binding: None });
    }
    let value = object(s, value, "input region requires a mode, rectangles, or nodes")?;
    let raw_rects = get_prop(s, value, "rects")?;
    let raw_nodes = get_prop(s, value, "nodes")?;
    let rects = array(s, raw_rects, "input region rects must be an array")?;
    let nodes = array(s, raw_nodes, "input region nodes must be an array")?;
    let limit = "input region entry limit exceeded";
    let rect_count = array_length(s, rects, MAX_INPUT_RECTS, limit)?;
    let node_count = array_length(s, nodes, MAX_INPUT_RECTS - rect_count, limit)?;
    let target = target.ok_or_else(|| throw_reference_error(s, "input region nodes require a mounted owning surface"))?;
    let fixed = input_rects(s, rects, rect_count)?;
    let nodes = snapshot_array(s, nodes, node_count)?.into_iter()
        .map(|item| resolve_region_node(s, item, target))
        .collect::<JsResult<Vec<_>>>()?;
    Ok(DesiredInput { fixed, binding: Some((target.document, nodes)) })
}

fn resolve_region_node<'s>(
    s: &mut PinScope<'s, '_>,
    item: Local<'s, Value>,
    target: &AttachedBlurTarget,
) -> JsResult<NodeKey> {
    let node = try_decode_native_node(s, item)?
        .ok_or_else(|| throw_type_error(s, "surface region entries must be genuine native nodes"))?;
    let native = target.bridge.resolve_owned_native_node(&node)
        .map_err(|message| throw_reference_error(s, &message))?;
    if native.document() != target.document {
        return Err(throw_reference_error(s, "surface region node must belong to the owning surface"));
    }
    zgui_view_dom::id::to_document(native)
        .ok_or_else(|| throw_reference_error(s, "surface region node handle is stale"))
}

fn input_region<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>) -> JsResult<InputRegion> {
    if value.is_string() {
        return match string(s, value, "input region")?.as_str() {
            "full" => Ok(InputRegion::Full), "empty" => Ok(InputRegion::Empty),
            _ => Err(throw_type_error(s, "input region must be full, empty, or an array of rectangles")),
        };
    }
    let array = array(s, value, "input region requires an array of rectangles")?;
    let len = array_length(s, array, MAX_INPUT_RECTS, "input region rectangle limit exceeded")?;
    input_rects(s, array, len)
}

fn input_rects<'s>(s: &mut PinScope<'s, '_>, array: Local<'s, Array>, len: u32) -> JsResult<InputRegion> {
    let mut rects = Vec::with_capacity(len as usize);
    for index in 0..len {
        let value = array.get_index(s, index).ok_or(PendingException)?;
        let rect = object(s, value, "input rectangle must be an object")?;
        let x = number_prop(s, rect, "x", "rectangle x")?;
        let y = number_prop(s, rect, "y", "rectangle y")?;
        let width = number_prop(s, rect, "width", "rectangle width")?;
        let height = number_prop(s, rect, "height", "rectangle height")?;
        if width < 0.0 || height < 0.0 { return Err(throw_range_error(s, "input rectangle dimensions must be nonnegative")); }
        if width == 0.0 || height == 0.0 { continue; }
        let left = x.floor();
        let top = y.floor();
        let right = (x + width).ceil();
        let bottom = (y + height).ceil();
        let (left, top, right, bottom) = (region_int(s, left)?, region_int(s, top)?, region_int(s, right)?, region_int(s, bottom)?);
        let width = right.checked_sub(left).ok_or_else(|| throw_range_error(s, "input rectangle width exceeds protocol range"))?;
        let height = bottom.checked_sub(top).ok_or_else(|| throw_range_error(s, "input rectangle height exceeds protocol range"))?;
        if width > 0 && height > 0 { rects.push(InputRect { x: left, y: top, width, height }); }
    }
    Ok(if rects.is_empty() { InputRegion::Empty } else { InputRegion::Rects(rects) })
}

fn region_int(s: &mut PinScope<'_, '_>, value: f64) -> JsResult<i32> {
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
        return Err(throw_range_error(s, "input rectangle exceeds protocol coordinate range"));
    }
    Ok(value as i32)
}

fn blur_region<'s>(
    s: &mut PinScope<'s, '_>,
    value: Local<'s, Value>,
    target: Option<&AttachedBlurTarget>,
) -> JsResult<DesiredBlur> {
    if value.is_string() {
        return match string(s, value, "blur region")?.as_str() {
            "none" => Ok(DesiredBlur::None),
            "full" => Ok(DesiredBlur::Full),
            _ => Err(throw_type_error(
                s,
                "blur region must be \"none\", \"full\", an array of rectangles/nodes, or { nodes, minOpacity? }",
            )),
        };
    }
    if let Ok(array) = Local::<Array>::try_from(value) {
        let len = array_length(s, array, MAX_BLUR_NODES, "blur region entry limit exceeded")?;
        if len == 0 {
            return Ok(DesiredBlur::None);
        }
        // Read each entry once before validation; getters may mutate the array.
        let items = snapshot_array(s, array, len)?;
        if try_decode_native_node(s, items[0])?.is_some() {
            return parse_blur_nodes(s, items, 0.5, target);
        }
        if len > MAX_BLUR_RECTS {
            return Err(throw_range_error(s, "blur region rectangle limit exceeded"));
        }
        return parse_blur_rects(s, items);
    }
    let message = "blur region requires \"none\", \"full\", an array, or { nodes, minOpacity? }";
    if try_decode_native_node(s, value)?.is_some() {
        return Err(throw_type_error(s, message));
    }
    let obj = object(s, value, message)?;
    let nodes_value = get_prop(s, obj, "nodes")?;
    let min_opacity_value = get_prop(s, obj, "minOpacity")?;
    let min_opacity = parse_min_opacity(s, min_opacity_value)?;
    let nodes_array = array(s, nodes_value, "blur region nodes must be an array")?;
    let len = array_length(s, nodes_array, MAX_BLUR_NODES, "blur region node limit exceeded")?;
    if len == 0 {
        return Ok(DesiredBlur::None);
    }
    let items = snapshot_array(s, nodes_array, len)?;
    parse_blur_nodes(s, items, min_opacity, target)
}

fn snapshot_array<'s>(s: &mut PinScope<'s, '_>, array: Local<'s, Array>, len: u32) -> JsResult<Vec<Local<'s, Value>>> {
    (0..len).map(|index| array.get_index(s, index).ok_or(PendingException)).collect()
}

fn parse_min_opacity(s: &mut PinScope<'_, '_>, value: Local<'_, Value>) -> JsResult<f64> {
    if value.is_undefined() {
        return Ok(0.5);
    }
    let n = number(s, value, "blur region minOpacity")?;
    if !(0.0..=1.0).contains(&n) {
        return Err(throw_range_error(s, "blur region minOpacity must be within [0, 1]"));
    }
    Ok(n)
}

fn parse_blur_nodes<'s>(
    s: &mut PinScope<'s, '_>,
    items: Vec<Local<'s, Value>>,
    min_opacity: f64,
    target: Option<&AttachedBlurTarget>,
) -> JsResult<DesiredBlur> {
    let mut branded = Vec::with_capacity(items.len());
    for item in items {
        let node = try_decode_native_node(s, item)?.ok_or_else(|| {
            throw_type_error(s, "blur region node entries must be genuine native nodes")
        })?;
        branded.push(node);
    }
    let Some(target) = target else {
        return Err(throw_reference_error(s, "blur region node targets require a mounted owning surface"));
    };
    let mut nodes = Vec::with_capacity(branded.len());
    for node in branded {
        let native_id = target.bridge.resolve_owned_native_node(&node)
            .map_err(|msg| throw_reference_error(s, &msg))?;
        if native_id.document() != target.document {
            return Err(throw_reference_error(s, "blur region node must belong to the owning surface"));
        }
        let key = zgui_view_dom::id::to_document(native_id).ok_or_else(|| {
            throw_reference_error(s, "blur region node handle is stale")
        })?;
        nodes.push(key);
    }
    Ok(DesiredBlur::Nodes { document: target.document, nodes, min_opacity })
}

fn parse_blur_rects<'s>(
    s: &mut PinScope<'s, '_>,
    items: Vec<Local<'s, Value>>,
) -> JsResult<DesiredBlur> {
    let mut rects = Vec::with_capacity(items.len());
    for item in items {
        if try_decode_native_node(s, item)?.is_some() {
            return Err(throw_type_error(s, "blur region array cannot mix rectangles and native nodes"));
        }
        let rect = object(s, item, "blur region entry must be a rectangle object")?;
        let x = number_prop(s, rect, "x", "blur rectangle x")?;
        let y = number_prop(s, rect, "y", "blur rectangle y")?;
        let width = number_prop(s, rect, "width", "blur rectangle width")?;
        let height = number_prop(s, rect, "height", "blur rectangle height")?;
        if width < 0.0 || height < 0.0 {
            return Err(throw_range_error(s, "blur rectangle dimensions must be nonnegative"));
        }
        let right_sum = x + width;
        let bottom_sum = y + height;
        if !right_sum.is_finite() || !bottom_sum.is_finite() {
            return Err(throw_range_error(s, "blur rectangle edges must be finite"));
        }
        let range = f64::from(i32::MIN)..=f64::from(i32::MAX);
        let left = x.floor();
        let top = y.floor();
        let right = right_sum.ceil();
        let bottom = bottom_sum.ceil();
        if !range.contains(&left)
            || !range.contains(&top)
            || !range.contains(&right)
            || !range.contains(&bottom)
        {
            return Err(throw_range_error(s, "blur rectangle exceeds protocol coordinate range"));
        }
        let (li, ti, ri, bi) = (left as i32, top as i32, right as i32, bottom as i32);
        if ri.checked_sub(li).is_none() || bi.checked_sub(ti).is_none() {
            return Err(throw_range_error(s, "blur rectangle extent exceeds protocol range"));
        }
        if width == 0.0 || height == 0.0 {
            continue;
        }
        let (xf, yf, wf, hf) = (x as f32, y as f32, width as f32, height as f32);
        if !xf.is_finite()
            || !yf.is_finite()
            || !wf.is_finite()
            || !hf.is_finite()
            || !(xf + wf).is_finite()
            || !(yf + hf).is_finite()
        {
            return Err(throw_range_error(s, "blur rectangle exceeds finite CSS pixel range"));
        }
        rects.push(Rect::new(
            Point::new(CssPx(xf), CssPx(yf)),
            Size::new(CssPx(wf), CssPx(hf)),
        ));
    }
    Ok(if rects.is_empty() {
        DesiredBlur::None
    } else {
        DesiredBlur::Rects(rects)
    })
}

fn array_length(s: &mut PinScope<'_, '_>, array: Local<'_, Array>, max: u32, error: &str) -> JsResult<u32> {
    let len = array.length();
    if len > max { return Err(throw_range_error(s, error)); }
    Ok(len)
}

fn array<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>, message: &str) -> JsResult<Local<'s, Array>> {
    Local::<Array>::try_from(value).map_err(|_| throw_type_error(s, message))
}

fn object<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>, message: &str) -> JsResult<Local<'s, Object>> {
    Local::<Object>::try_from(value).map_err(|_| throw_type_error(s, message))
}

fn number(s: &mut PinScope<'_, '_>, value: Local<'_, Value>, key: &str) -> JsResult<f64> {
    Local::<v8::Number>::try_from(value).ok().map(|value| value.value())
        .filter(|value| value.is_finite())
        .ok_or_else(|| throw_type_error(s, &format!("{key} must be a finite number")))
}

fn number_prop<'s>(s: &mut PinScope<'s, '_>, obj: Local<'s, Object>, key: &str, label: &str) -> JsResult<f64> {
    let value = get_prop(s, obj, key)?;
    number(s, value, label)
}

fn string(s: &mut PinScope<'_, '_>, value: Local<'_, Value>, key: &str) -> JsResult<String> {
    let value = Local::<v8::String>::try_from(value)
        .map_err(|_| throw_type_error(s, &format!("{key} must be a string")))?;
    Ok(value.to_rust_string_lossy(s))
}

fn optional_string<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Object>, key: &str, default: &str) -> JsResult<String> {
    let value = get_prop(s, value, key)?;
    if value.is_undefined() { Ok(default.into()) } else { string(s, value, key) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_shell(generation: u64, auth: Authority, win: Authority, lock: Authority, lock_state: SessionLockState, contract: ContractPolicy) -> Rc<Shell> {
        let waker = zgui::platform::PlatformCx::waker(&zgui_platform_headless::Headless::new());
        let shell = Shell::new(ShellConfig { generation, authority: auth, window_authority: win, lock_authority: lock, overlay_active: false, lock_state, contract }, waker);
        shell.activate();
        shell
    }

    fn with_shell<R>(shell: &Rc<Shell>, f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<R>) -> R {
        let mut rt = js_runtime::JsRuntime::new(js_runtime::RuntimeLimits::default()).unwrap();
        let result = rt.with_context(|s| {
            shell.install(s)?;
            f(s)
        });
        drop(rt);
        assert_eq!(shell.callback_count(), 0, "isolate teardown left shell callbacks rooted");
        result.unwrap_or_else(|diagnostic| panic!("{diagnostic}"))
    }

    fn eval<'s>(s: &mut PinScope<'s, '_>, source: impl AsRef<str>) -> JsResult<Local<'s, Value>> {
        let source = alloc_string(s, source.as_ref())?;
        let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
        script.run(s).ok_or(PendingException)
    }

    fn eval_id(s: &mut PinScope<'_, '_>, source: &str) -> JsResult<u32> {
        let id = eval(s, source)?;
        layer_id(s, id)
    }

    fn eval_string(s: &mut PinScope<'_, '_>, source: impl AsRef<str>) -> JsResult<String> {
        let value = eval(s, source)?;
        string(s, value, "script result")
    }

    fn expect_exception(s: &mut PinScope<'_, '_>, code: &str, name: &str) -> JsResult<()> {
        let result = eval_string(s, format!("try {{ {code}; 'ok' }} catch (e) {{ e.code ?? e.name }}"))?;
        assert_eq!(result, name, "{code}");
        Ok(())
    }

    #[test]
    fn overlay_session_lock_calls_require_base_shell_provenance() {
        let waker = zgui::platform::PlatformCx::waker(&zgui_platform_headless::Headless::new());
        let shell = Shell::new(ShellConfig {
            generation: 1, authority: Authority::Allowed, window_authority: Authority::Allowed,
            lock_authority: Authority::Allowed, overlay_active: true,
            lock_state: SessionLockState::Locked, contract: ContractPolicy::Sticky,
        }, waker);
        shell.activate();
        let mut rt = js_runtime::JsRuntime::new(js_runtime::RuntimeLimits::default()).unwrap();
        rt.with_context(|s| shell.install(s).map(|_| ())).unwrap();
        rt.load_module("app.mjs", r#"
            globalThis.lockHandle = __zguiShell.requestSessionLock(state => {
                if (state !== "locked") throw Error("missing initial lock state");
            });
            globalThis.lockSurface = __zguiShell.openLock("base", "DP-1", () => {});
        "#).unwrap();
        assert_eq!(shell.take_lock_command(), Some(LockCommand::Request));

        rt.load_module("zgui-ext://acme/widget/dist/widget.mjs", r#"
            for (const [api, method, args] of [
                [__zguiShell, "requestSessionLock", [() => {}]],
                [__zguiShell, "openLock", ["extension", "DP-2", () => {}]],
                [__zguiShell, "closeLock", [lockSurface]],
                [lockHandle, "unlock", []],
            ]) {
                const call = () => api[method](...args);
                let nested = new Function("api", "method", "args", "return () => api[method](...args)")(api, method, args);
                for (let depth = 1; depth < 10; depth++) {
                    nested = new Function("next", "return () => next()")(nested);
                }
                for (const invoke of [call, nested]) {
                    try { invoke(); } catch (error) {
                        if (error.code !== "E_CAPABILITY") throw error;
                        continue;
                    }
                    throw Error(`extension ${method} was allowed`);
                }
            }
        "#).unwrap();
        assert_eq!(shell.failure().map(|f| f.code), Some("E_CAPABILITY"));
        assert_eq!(shell.take_lock_command(), None);
        assert_eq!(shell.callback_count(), 2, "denied calls changed lock subscriptions or surfaces");
        assert_eq!(shell.lock_specs().into_values().map(|spec| spec.name).collect::<Vec<_>>(), ["base"]);

        rt.load_module("cleanup.mjs", "__zguiShell.closeLock(lockSurface); lockHandle.unlock();").unwrap();
        assert!(shell.lock_specs().is_empty());
        assert_eq!(shell.take_lock_command(), Some(LockCommand::Unlock));
    }

    #[test]
    fn authority_gates_popups_windows_and_blur_with_sticky_errors() {
        let denied = make_shell(1, Authority::Denied, Authority::Denied, Authority::Allowed, SessionLockState::Locked, ContractPolicy::Sticky);
        with_shell(&denied, |s| {
            let lock_id = eval_id(s, "__zguiShell.openLock('lock-dp1', 'DP-1', () => {})")?;
            for call in [
                "openPopup('menu', {}, () => {}, () => {})".to_owned(),
                "updatePopup(1, {})".to_owned(),
                "closePopup(1)".to_owned(),
                "openWindow('settings', {}, () => {}, () => {})".to_owned(),
                "updateWindow(1, {})".to_owned(),
                "closeWindow(1)".to_owned(),
                format!("setBlurRegion({lock_id}, 'full')"),
            ] {
                let code = eval_string(s, format!("try {{ __zguiShell.{call}; 'ok' }} catch (e) {{ e.code ?? e.name }}"))?;
                assert_eq!(code, "E_CAPABILITY", "{call}");
            }
            assert_eq!(denied.failure().map(|f| f.code), Some("E_CAPABILITY"));
            assert_eq!(denied.callback_count(), 1); // only openLock
            Ok(())
        });

        // Window-only authority allows owned windows, rejects lock & unknown/closed IDs.
        let win_only = make_shell(2, Authority::Denied, Authority::Allowed, Authority::Allowed, SessionLockState::Locked, ContractPolicy::Throw);
        with_shell(&win_only, |s| {
            eval(s, r#"
                const w = __zguiShell.openWindow('aux', { title: 'Aux', width: 320, height: 240, transparent: true }, () => {}, () => {});
                const l = __zguiShell.openLock('lock-dp1', 'DP-1', () => {});
                __zguiShell.setBlurRegion(w, 'full');
                const expectErr = (fn, name) => { try { fn(); throw Error('ok'); } catch (e) { if (e.name !== name) throw e; } };
                expectErr(() => __zguiShell.setBlurRegion(l, 'full'), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(999, 'full'), 'ReferenceError');
                __zguiShell.closeWindow(w);
                expectErr(() => __zguiShell.setBlurRegion(w, 'none'), 'ReferenceError');
            "#).map(|_| ())
        });
    }

    #[test]
    fn lock_authority_ids_cleanup_and_fencing_boundaries() {
        let next = AtomicU64::new(9_007_199_254_740_991);
        assert_eq!(allocate_lock_id(&next), Some(9_007_199_254_740_991));
        assert_eq!(allocate_lock_id(&next), None);
        assert_eq!(allocate_lock_id(&next), None);

        // Lock IDs are read-only, strictly monotonic across generations, and consume on observer throw.
        let mut prev = 0.0;
        for generation in 1..=2 {
            let sh = make_shell(generation, Authority::Denied, Authority::Denied, Authority::Allowed, SessionLockState::Locked, ContractPolicy::Throw);
            let (first, second) = with_shell(&sh, |s| {
                let ids = eval(s, r#"
                    const first = __zguiShell.requestSessionLock(() => {});
                    try { __zguiShell.requestSessionLock(() => { throw Error('boom'); }); throw Error('missed'); } catch (e) { if (e.message !== 'boom') throw e; }
                    const second = __zguiShell.requestSessionLock(() => {});
                    const id = first.id;
                    if (!Number.isSafeInteger(id) || Reflect.set(first, 'id', 0) || first.id !== id) throw Error('readonly');
                    first.unsubscribe(); second.unsubscribe(); [id, second.id]
                "#)?;
                let ids = array(s, ids, "lock ID pair must be an array")?;
                let first = ids.get_index(s, 0).ok_or(PendingException)?;
                let second = ids.get_index(s, 1).ok_or(PendingException)?;
                Ok((number(s, first, "first ID")?, number(s, second, "second ID")?))
            });
            assert!(prev < first && second - first >= 2.0);
            prev = second;
        }

        // Cleanup barrier & fencing block new lock commands while permitting surface/observer teardown.
        let sh = make_shell(3, Authority::Denied, Authority::Denied, Authority::Allowed, SessionLockState::Locked, ContractPolicy::Throw);
        with_shell(&sh, |s| {
            let state = eval_string(s, "let state; globalThis.lock = __zguiShell.requestSessionLock(v => { state = v; }); state")?;
            assert_eq!(state, "locked");
            assert_eq!(sh.take_lock_command(), Some(LockCommand::Request));
            sh.with_cleanup(|| {
                for code in ["lock.unlock()", "__zguiShell.requestSessionLock(() => {})"] {
                    expect_exception(s, code, "TypeError")?;
                }
                Ok::<(), PendingException>(())
            })?;
            sh.mark_cleanup_jobs_pending();
            expect_exception(s, "lock.unlock()", "TypeError")?;
            assert_eq!(sh.take_lock_command(), None);
            sh.clear_cleanup_jobs_pending();
            eval(s, "lock.unlock()")?;
            assert_eq!(sh.take_lock_command(), Some(LockCommand::Unlock));

            let id = eval_id(s, "lock.unlock(); __zguiShell.openLock('locker', 'DP-1', () => {})")?;
            sh.fence_lock_authority();
            assert_eq!(sh.take_lock_command(), None);
            assert!(!sh.update_lock_state(SessionLockState::Finished) && !sh.update_lock_state(SessionLockState::Locked));
            for code in ["lock.unlock()", "__zguiShell.requestSessionLock(() => {})", "__zguiShell.openLock('locker', 'DP-1', () => {})"] {
                expect_exception(s, code, "E_CAPABILITY")?;
            }
            eval(s, format!("__zguiShell.closeLock({id}); lock.unsubscribe();"))?;
            assert!(!sh.owns_lock(id));
            sh.clear();
            Ok(())
        });
    }

    #[test]
    fn surface_placement_names_monitors_cycles_and_option_validation_are_atomic() {
        // Name validation & monitor fractional logical size snapshot.
        for ok in ["bar-DP-1", "panel-HDMI-A-2", "DP-1", "lock_1.0"] { assert!(valid_name(ok), "{ok}"); }
        for bad in ["", "-leading", ".hidden", "../escape", "bar/DP-1", "has space"] { assert!(!valid_name(bad), "{bad}"); }
        {
            use zgui::geom::{DevicePx, Point};
            let snap = Monitor::snapshot(&[
                MonitorInfo::new(Point::new(DevicePx(0.0), DevicePx(0.0)), Size::new(DevicePx(3840.0), DevicePx(2160.0)), 2.0)
                    .with_logical_size(Size::new(CssPx(2194.0), CssPx(1234.0))).with_name("DP-1"),
                MonitorInfo::new(Point::new(DevicePx(3840.0), DevicePx(0.0)), Size::new(DevicePx(1920.0), DevicePx(1080.0)), 2.0)
                    .with_name("HDMI-A-2"),
            ]);
            assert_eq!((snap[0].logical_width, snap[1].logical_width), (Some(2194.0), Some(960.0)));
        }

        let sh = make_shell(1, Authority::Allowed, Authority::Allowed, Authority::Denied, SessionLockState::Unlocked, ContractPolicy::Throw);
        with_shell(&sh, |s| {
            // Exclusive zone sentinels & rejections.
            for (src, exp) in [("({exclusiveZone:-1})", ExclusiveZone::Ignore), ("({exclusiveZone:0})", ExclusiveZone::Avoid), ("({exclusiveZone:24})", ExclusiveZone::Reserve(CssPx(24.0)))] {
                let options = eval(s, src)?;
                assert_eq!(placement(s, options)?.0.exclusive_zone, exp);
            }
            for (bad, error) in [("-2", "RangeError"), ("-0.5", "RangeError"), ("Infinity", "TypeError"), ("NaN", "TypeError")] {
                expect_exception(s, &format!("__zguiShell.openLayer('bad-zone', {{ exclusiveZone: {bad} }}, () => {{}})"), error)?;
            }

            // Unified table validation for popups (cycles, auto-height, geometryInsets), windows, blur rects, and immutable layer namespaces.
            eval(s, r#"
                const s = __zguiShell;
                const expectErr = (fn, pred = () => true, label = '') => {
                    try { fn(); } catch (e) { if (pred(e)) return; throw Error(`${label}: ${e}`); }
                    throw Error('accepted ' + label);
                };
                const popOpts = (parent, extra = {}) => ({
                    parent, width: 320, height: 180, anchorRect: { x: 0, y: 0, width: 20, height: 20 },
                    anchor: 'bottom-left', gravity: 'bottom-right', offset: { x: 0, y: 0 },
                    slide: true, flip: true, resize: false, reactive: false, grab: false, ...extra,
                });

                // 1. Layer immutable namespace & blur persistence across updates.
                const defLayer = s.openLayer('default-layer', { width: 120, height: 32 }, () => {});
                const barId = s.openLayer('bar', { output: 'DP-1', namespace: 'z-shell-bar', layer: 'top', width: 120, height: 36 }, () => {});
                s.setBlurRegion(barId, [{ x: 10.5, y: 4, width: 100, height: 32 }, { x: 0, y: 0, width: 0, height: 20 }]);
                s.updateLayer(barId, { output: 'DP-1', namespace: 'z-shell-bar', layer: 'overlay', width: 120, height: 44 });
                for (const badNs of ['', null, 123, 'bad\0ns', 'bad\nns', 'a'.repeat(257), '界'.repeat(86)]) {
                    expectErr(() => s.openLayer('bad-ns', { namespace: badNs, width: 40, height: 40 }, () => {}), e => e instanceof TypeError, 'badNs');
                }
                for (const [id, opts] of [[defLayer, { namespace: 'new', width: 120, height: 32 }], [barId, { output: 'DP-1', width: 120, height: 44 }], [barId, { output: 'DP-1', namespace: 'other', width: 120, height: 44 }]]) {
                    expectErr(() => s.updateLayer(id, opts), e => e instanceof TypeError && e.message.includes('new shell surface'), 'ns-change');
                }

                // 2. Popup cycles, auto-height bounds, geometryInsets & expanded extent overflow.
                s.openPopup('p1', popOpts('p2'), () => {}, () => {});
                expectErr(() => s.openPopup('p2', popOpts('p1'), () => {}, () => {}), e => e.message.includes('cycle'), 'mutual-cycle');
                const p2 = s.openPopup('p2', popOpts('bar', { height: 'auto', minHeight: 48, maxHeight: 420, geometryInsets: { top: 16, right: 28, bottom: 32, left: 12 } }), () => {}, () => {});
                expectErr(() => s.updatePopup(p2, popOpts('p1')), e => e.message.includes('cycle'), 'update-cycle');
                for (const badPop of [
                    popOpts('bar', { height: 'bogus' }), popOpts('bar', { height: 'auto', minHeight: 500, maxHeight: 400 }),
                    popOpts('bar', { geometryInsets: { top: -1, right: 0, bottom: 0, left: 0 } }),
                    popOpts('bar', { geometryInsets: { top: 0.5, right: 0, bottom: 0, left: 0 } }),
                    popOpts('bar', { width: 16300, geometryInsets: { top: 0, right: 50, bottom: 0, left: 50 } }),
                    popOpts('bar', { height: 'auto', minHeight: 40, maxHeight: 16300, geometryInsets: { top: 50, right: 0, bottom: 50, left: 0 } }),
                ]) {
                    expectErr(() => s.updatePopup(p2, badPop), () => true, 'badPop');
                }

                // 3. Window validation & immutable appId/transparent.
                const winOpts = (extra = {}) => ({ title: 'Settings', appId: 'z-shell-settings', width: 820, height: 600, minWidth: 640, minHeight: 480, maxWidth: 1440, maxHeight: 1080, resizable: true, decorations: 'no-title-bar', transparent: false, ...extra });
                const wid = s.openWindow('settings', winOpts(), () => () => {}, () => {});
                s.updateWindow(wid, winOpts({ title: 'Updated', width: 900, decorations: 'none' }));
                for (const fn of [
                    () => s.openWindow('main', winOpts(), () => {}, () => {}),
                    () => s.openWindow('settings', winOpts(), () => {}, () => {}),
                    () => s.openWindow('bad-range', winOpts({ minWidth: 900, maxWidth: 800 }), () => {}, () => {}),
                    () => s.updateWindow(wid, winOpts({ appId: 'changed' })),
                    () => s.updateWindow(wid, winOpts({ transparent: true })),
                ]) { expectErr(fn, () => true, 'badWin'); }

                // 4. Blur region atomic bounds & single-length snapshot.
                const tooMany = Array.from({ length: 257 }, (_, i) => ({ x: i, y: 0, width: 1, height: 1 }));
                for (const bad of ['empty', 42, tooMany, [{ x: NaN, y: 0, width: 10, height: 10 }], [{ x: 0, y: 0, width: -1, height: 10 }], [{ x: 2147483640, y: 0, width: 100, height: 10 }]]) {
                    expectErr(() => s.setBlurRegion(barId, bad), () => true, 'badBlur');
                }
                const sneaky = [{ x: 1, y: 2, width: 3, height: 4 }];
                Object.defineProperty(sneaky, '0', { get() { if (sneaky.length < 20) sneaky.push({ x: 9, y: 9, width: 9, height: 9 }); return { x: 1, y: 2, width: 3, height: 4 }; } });
                s.setBlurRegion(wid, sneaky);
                const closing = s.openWindow('closing', winOpts(), () => {}, () => {});
                expectErr(() => s.updateWindow(closing, { ...winOpts(), get title() { s.closeWindow(closing); return 'closed'; } }),
                    e => e instanceof ReferenceError, 'closed-in-getter');
            "#)?;

            let bar = sh.specs().into_values().find(|s| s.name == "bar").unwrap();
            assert_eq!((bar.placement.namespace.as_deref(), bar.placement.layer), (Some("z-shell-bar"), Layer::Overlay));
            assert_eq!(bar.blur, DesiredBlur::Rects(vec![Rect::new(Point::new(CssPx(10.5), CssPx(4.0)), Size::new(CssPx(100.0), CssPx(32.0)))]));
            let p2 = sh.popup_specs().into_iter().find(|(_, p)| p.name == "p2").unwrap().1;
            assert!(p2.is_auto_height() && p2.geometry_insets() == Edges::new(CssPx(16.0), CssPx(28.0), CssPx(32.0), CssPx(12.0)));
            let win = sh.window_specs().into_values().next().unwrap();
            assert_eq!((win.title.as_str(), win.decorations), ("Updated", zgui::platform::Decorations::None));
            assert_eq!(win.blur, DesiredBlur::Rects(vec![Rect::new(Point::new(CssPx(1.0), CssPx(2.0)), Size::new(CssPx(3.0), CssPx(4.0)))]));
            Ok(())
        });
    }

    #[test]
    fn blur_region_nodes_enforce_document_ownership_limits_and_stale_document_guard() {
        let headless = zgui_platform_headless::Headless::new();
        let waker = zgui::platform::PlatformCx::waker(&headless);
        let sh = Shell::new(ShellConfig {
            generation: 1, authority: Authority::Allowed, window_authority: Authority::Allowed,
            lock_authority: Authority::Denied, lock_state: SessionLockState::Unlocked, contract: ContractPolicy::Throw,
            overlay_active: false,
        }, waker.clone());
        sh.activate();

        let make_region = |doc_id: u16| {
            let doc = zgui_dom::Document::with_id(zgui_dom::DocumentId::new(doc_id).unwrap());
            let backend = Rc::new(zgui_view_dom::DocumentDom::new(Rc::new(RefCell::new(doc))));
            let dom = zgui::view::DomHandle::from_rc(backend.clone());
            let root = dom.create_element(zgui::view::ElementName::new("box"));
            dom.insert(backend.root_node(), root, None);
            let bridge = UiBridge::new(
                ui_bridge::registry::NodeRegistry::new(dom, root, 1, 1, 100_000),
                zgui::view::HostHandle::from_rc(Rc::new(zgui::view::stub::StubHost::default())),
                ui_bridge::HostPort::queued(),
            );
            let rw = Arc::new(zgui::runtime::RuntimeWaker::new(waker.clone(), Arc::new(zgui::runtime::FrameGate::new())));
            (backend.document_id(), bridge, Rc::new(BlurSlot::new(rw)))
        };
        let (doc_a, bridge_a, slot_a) = make_region(10);
        let (doc_b, bridge_b, slot_b) = make_region(11);

        with_shell(&sh, |s| {
            let global = s.get_current_context().global(s);
            let node_a = bridge_a.root(s)?;
            let node_b = bridge_b.root(s)?;
            set_prop(s, global, "nodeA", node_a.into())?;
            set_prop(s, global, "nodeB", node_b.into())?;
            let layer_a = eval_id(s, "__zguiShell.openLayer('bar-a', { width: 200, height: 40 }, () => {})")?;
            let layer_b = eval_id(s, "__zguiShell.openLayer('bar-b', { width: 200, height: 40 }, () => {})")?;
            let id_a = v8::Integer::new_from_unsigned(s, layer_a);
            let id_b = v8::Integer::new_from_unsigned(s, layer_b);
            set_prop(s, global, "layerA", id_a.into())?;
            set_prop(s, global, "layerB", id_b.into())?;

            // Pre-mount node mode rejects with ReferenceError; after attach it populates live BlurSlot.
            expect_exception(s, "__zguiShell.setBlurRegion(layerA, [nodeA])", "ReferenceError")?;
            sh.attach_blur_target(layer_a, doc_a, bridge_a.clone(), Some(Rc::clone(&slot_a)));
            sh.attach_blur_target(layer_b, doc_b, bridge_b.clone(), Some(Rc::clone(&slot_b)));
            eval(s, "__zguiShell.setBlurRegion(layerA, { nodes: [nodeA], minOpacity: 0.35 });")?;
            let (reg_before, ver_before) = slot_a.snapshot();
            assert!(matches!(&reg_before, BlurRegistration::Nodes { nodes, min_opacity } if nodes.len() == 1 && (*min_opacity - 0.35).abs() < 1e-12));

            // Atomic rejections (mixed array, foreign node, bad minOpacity, > 1024 nodes) leave BlurSlot unchanged.
            eval(s, r#"
                const expectErr = (fn, name) => { try { fn(); throw Error('ok'); } catch (e) { if (e.name !== name) throw Error(`${e.name} != ${name}`); } };
                const rect = { x: 0, y: 0, width: 10, height: 10 };
                expectErr(() => __zguiShell.setBlurRegion(layerA, nodeA), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, [rect, nodeA]), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, [nodeA, rect]), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, { nodes: [{}] }), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, [nodeA, nodeB]), 'ReferenceError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, { nodes: [], minOpacity: NaN }), 'TypeError');
                expectErr(() => __zguiShell.setBlurRegion(layerA, { nodes: [], minOpacity: 1.01 }), 'RangeError');
                __zguiShell.setBlurRegion(layerB, { nodes: Array.from({ length: 300 }, () => nodeB), minOpacity: 0.2 });
                expectErr(() => __zguiShell.setBlurRegion(layerA, { nodes: Array.from({ length: 1025 }, () => nodeA) }), 'RangeError');
            "#)?;
            assert_eq!(slot_a.snapshot(), (reg_before.clone(), ver_before));

            // Stale DocumentId guard: recreated mount instance with new DocumentId gets BlurRegistration::None.
            let spec_a = sh.specs().remove(&layer_a).unwrap();
            assert_eq!(spec_a.blur.to_registration(DocumentId::new(99).unwrap()), BlurRegistration::None);
            assert_eq!(spec_a.blur.to_registration(doc_a), reg_before);
            bridge_a.dispose();
            bridge_b.dispose();
            Ok(())
        });
    }
}
