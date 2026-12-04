//! Session-scoped Drag-and-Drop coordinator for hit-tested internal reorder DnD
//! and capability-gated external file drops.
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};

use js_runtime::{
    JsResult, PendingException, new_closure, register_teardown_hook,
    v8::{self, Array, Function, Global, Local, Object, PinScope, Value},
    v8_helpers::{alloc_string, get_prop, read_uint8_array, set_method, set_prop,
        throw_range_error, throw_reference_error, throw_type_error},
};
use ui_bridge::dnd::DndEventKind;
use zgui::{
    geom::{Css, CssPx, Point},
    platform::{DragAction, DragActions, DragEvent, OutboundDragPayload, SurfaceId},
    runtime::Window,
    view::NodeId,
    vocab::{Key, KeyEvent, KeyState, NamedKey, PointerAction},
};

use crate::{
    session::{Result as SessionResult, Session},
    work::{DroppedEntries, service_error},
};

const MAX_OUTBOUND_DRAG_ITEMS: usize = 16;
const MAX_OUTBOUND_DRAG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragEffect {
    Copy,
    Move,
    None,
}

impl DragEffect {
    fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Move => "move",
            Self::None => "none",
        }
    }

    fn parse(raw: Option<&str>, default: Self) -> Self {
        match raw {
            Some("copy") => Self::Copy,
            Some("move") => Self::Move,
            Some("none") => Self::None,
            _ => default,
        }
    }
}

impl From<DragAction> for DragEffect {
    fn from(action: DragAction) -> Self {
        match action {
            DragAction::Copy => Self::Copy,
            DragAction::Move => Self::Move,
            _ => Self::None,
        }
    }
}

impl From<DragEffect> for DragAction {
    fn from(effect: DragEffect) -> Self {
        match effect {
            DragEffect::Copy => Self::Copy,
            DragEffect::Move => Self::Move,
            DragEffect::None => Self::None,
        }
    }
}

struct InternalDrag {
    id: u64,
    surface: SurfaceId,
    source_node: NodeId,
    types: Vec<String>,
    payload: Global<Value>,
    on_end: Option<Global<Function>>,
    hovered: Vec<NodeId>,
    accepted: Option<(NodeId, DragEffect)>,
}

struct ExternalDrag {
    id: u64,
    surface: SurfaceId,
    types: Vec<String>,
    file_count: usize,
    hovered: Vec<NodeId>,
    enter_effects: Vec<(NodeId, DragEffect)>,
    accepted: Option<(NodeId, DragEffect)>,
}

struct OutboundDrag {
    id: u64,
    surface: SurfaceId,
    source_node: NodeId,
    on_end: Option<Global<Function>>,
}

#[derive(Default)]
struct DragRoots {
    internal: RefCell<Option<InternalDrag>>,
    outbound: RefCell<Option<OutboundDrag>>,
}

impl DragRoots {
    fn clear(&self) {
        self.internal.borrow_mut().take();
        self.outbound.borrow_mut().take();
    }
}

#[derive(Default)]
pub(crate) struct DndState {
    next_id: Cell<u64>,
    roots: Rc<DragRoots>,
    external: RefCell<Option<ExternalDrag>>,
}

impl DndState {
    pub(crate) fn new() -> Self {
        Self {
            next_id: Cell::new(1),
            ..Self::default()
        }
    }

    fn alloc_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id.saturating_add(1));
        id
    }

    /// Number of active drag operations owned by JS (used for teardown leak detection).
    pub(crate) fn active_count(&self) -> usize {
        usize::from(self.roots.internal.borrow().is_some()) + usize::from(self.roots.outbound.borrow().is_some())
    }

    pub(crate) fn has_active_internal(&self) -> bool {
        self.roots.internal.borrow().is_some()
    }

    /// Releases all drag state, including JS roots, before dropping the isolate.
    pub(crate) fn clear(&self) {
        self.roots.clear();
        self.external.borrow_mut().take();
    }
}

/// Derives safe MIME type strings from dropped paths without exposing raw paths or filenames.
fn infer_external_mime_types(work: &crate::work::Work, paths: &[std::path::PathBuf]) -> Vec<String> {
    let mut types = Vec::new();
    if !paths.is_empty() {
        types.push("text/uri-list".to_owned());
    }
    for path in paths {
        let mime = if work.dropped_path_is_directory(path) {
            "inode/directory"
        } else {
            mime_for_path(path)
        };
        if !types.iter().any(|existing| existing == mime) {
            types.push(mime.to_owned());
        }
    }
    types
}

fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("txt" | "log") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs" | "ts" | "tsx") => "text/javascript",
        _ => "application/octet-stream",
    }
}

fn types_to_js<'s>(s: &mut PinScope<'s, '_>, types: &[String]) -> JsResult<Local<'s, Array>> {
    let elements = types.iter().map(|item| alloc_string(s, item).map(Into::into))
        .collect::<JsResult<Vec<Local<'s, Value>>>>()?;
    Ok(Array::new_with_elements(s, &elements))
}

fn string_prop<'s>(s: &mut PinScope<'s, '_>, obj: Local<'s, Object>, key: &str, text: &str) -> JsResult<()> {
    let value = alloc_string(s, text)?;
    set_prop(s, obj, key, value.into())
}

fn number_prop<'s>(s: &mut PinScope<'s, '_>, obj: Local<'s, Object>, key: &str, value: f64) -> JsResult<()> {
    let value = v8::Number::new(s, value);
    set_prop(s, obj, key, value.into())
}

fn call_on_end<'s>(
    s: &mut PinScope<'s, '_>,
    callback: Global<Function>,
    result_key: &str,
    result: bool,
    effect: DragEffect,
    reason: &str,
) -> JsResult<()> {
    let local = Local::new(s, &callback);
    drop(callback);
    let res = Object::new(s);
    let value = v8::Boolean::new(s, result);
    set_prop(s, res, result_key, value.into())?;
    string_prop(s, res, "effect", effect.as_str())?;
    string_prop(s, res, "reason", reason)?;
    let receiver = v8::undefined(s).into();
    local.call(s, receiver, &[res.into()]).ok_or(PendingException)?;
    Ok(())
}

fn throw_drag_error<T>(s: &mut PinScope<'_, '_>, code: &str, message: &str) -> JsResult<T> {
    let err = service_error(s, code, message)?;
    s.throw_exception(err.into());
    Err(PendingException)
}

fn array<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>, message: &str) -> JsResult<Local<'s, Array>> {
    Local::<Array>::try_from(value).map_err(|_| throw_type_error(s, message))
}

fn drag_end_callback<'s>(s: &mut PinScope<'s, '_>, options: Local<'s, Object>) -> JsResult<Option<Local<'s, Function>>> {
    let value = get_prop(s, options, "onEnd")?;
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    Local::<Function>::try_from(value).map(Some)
        .map_err(|_| throw_type_error(s, "drag onEnd must be a function"))
}

#[derive(Clone, Copy)]
enum DragKind {
    Internal,
    Outbound,
    System,
}

#[derive(Clone, Copy)]
struct BoxGeometry {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl BoxGeometry {
    fn from_window(window: Option<&Window>, node: NodeId) -> Self {
        match window.and_then(|w| w.node_box_css(node)) {
            Some((x, y, width, height)) => Self { x, y, width, height },
            None => Self {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drag_event_fields<'s>(
    s: &mut PinScope<'s, '_>,
    drag_id: u64,
    source: &'static str,
    types: &[String],
    effect: Option<DragEffect>,
    file_count: usize,
    position: Point<CssPx, Css>,
    geom: BoxGeometry,
) -> JsResult<Local<'s, Object>> {
    let ev = Object::new(s);
    number_prop(s, ev, "dragId", drag_id as f64)?;
    string_prop(s, ev, "source", source)?;
    let types = types_to_js(s, types)?;
    set_prop(s, ev, "types", types.into())?;
    if let Some(effect) = effect {
        string_prop(s, ev, "effect", effect.as_str())?;
    }
    number_prop(s, ev, "fileCount", file_count as f64)?;
    number_prop(s, ev, "clientX", f64::from(position.x.0))?;
    number_prop(s, ev, "clientY", f64::from(position.y.0))?;
    number_prop(s, ev, "localX", f64::from(position.x.0 - geom.x))?;
    number_prop(s, ev, "localY", f64::from(position.y.0 - geom.y))?;
    number_prop(s, ev, "targetWidth", f64::from(geom.width))?;
    number_prop(s, ev, "targetHeight", f64::from(geom.height))?;
    Ok(ev)
}

#[allow(clippy::too_many_arguments)]
fn build_drag_event<'s>(
    s: &mut PinScope<'s, '_>,
    drag_id: u64,
    source: &'static str,
    types: &[String],
    file_count: usize,
    position: Point<CssPx, Css>,
    geom: BoxGeometry,
    default_effect: DragEffect,
    accepted: Rc<Cell<Option<DragEffect>>>,
    stopped: Rc<Cell<bool>>,
) -> JsResult<Local<'s, Object>> {
    let ev = drag_event_fields(s, drag_id, source, types, None, file_count, position, geom)?;
    let accept = new_closure(s, move |s, args, _| {
        let effect = if args.length() == 0 {
            default_effect
        } else if let Ok(value) = Local::<v8::String>::try_from(args.get(0)) {
            DragEffect::parse(Some(&value.to_rust_string_lossy(s)), default_effect)
        } else {
            throw_type_error(s, "drag effect must be a string");
            return;
        };
        accepted.set(Some(effect));
    })?;
    set_method(s, ev, "accept", accept)?;
    let stop = new_closure(s, move |_, _, _| stopped.set(true))?;
    set_method(s, ev, "stopPropagation", stop)?;
    Ok(ev)
}

impl Session {
    /// Installs `globalThis.__zguiDnd` for internal and platform drag initiation.
    pub(crate) fn install_dnd(self: &Rc<Self>, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        let roots = Rc::downgrade(&self.dnd.roots);
        register_teardown_hook(s, move || {
            if let Some(roots) = roots.upgrade() {
                roots.clear();
            }
        })?;
        let dnd_obj = Object::new(s);
        for (name, kind) in [
            ("startInternalDrag", DragKind::Internal),
            ("startOutboundDrag", DragKind::Outbound),
            ("startOutboundSystemDrag", DragKind::System),
        ] {
            let weak = Rc::downgrade(self);
            let start = new_closure(s, move |s, args, mut rv| {
                let result = (|| {
                    let node = ui_bridge::decode_native_node(s, args.get(0))?;
                    let options = Local::<Object>::try_from(args.get(1))
                        .map_err(|_| throw_type_error(s, "drag options must be an object"))?;
                    let session = weak.upgrade()
                        .ok_or_else(|| throw_reference_error(s, "session is disposed"))?;
                    match kind {
                        DragKind::Internal => session.start_internal_drag(s, &node, options),
                        DragKind::Outbound => session.start_outbound_drag(s, &node, options, false),
                        DragKind::System => session.start_outbound_drag(s, &node, options, true),
                    }
                })();
                if let Ok(handle) = result {
                    rv.set(handle.into());
                }
            })?;
            set_method(s, dnd_obj, name, start)?;
        }
        let global = s.get_current_context().global(s);
        set_prop(s, global, "__zguiDnd", dnd_obj.into())
    }

    /// Cancels any active platform outbound drag during forced session retirement.
    pub(crate) fn cancel_outbound_drag_on_platform(&self) {
        if let Some(drag) = self.dnd.roots.outbound.borrow_mut().take()
            && let Some(surface) = self.platform_surface(drag.surface)
        {
            surface.cancel_outbound_drag();
        }
    }

    fn require_drag_start(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.shutdown_started.get() {
            return Err(throw_type_error(s, "drag cannot start during session shutdown"));
        }
        if self.dnd.active_count() != 0 {
            return throw_drag_error(s, "E_DRAG_ACTIVE", "another drag operation is already active");
        }
        Ok(())
    }

    fn start_outbound_drag<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        source_node: &ui_bridge::NativeNode,
        options: Local<'s, Object>,
        system_paths: bool,
    ) -> JsResult<Local<'s, Object>> {
        self.require_drag_start(s)?;
        let (surface_id, native_node) = self.resolve_node_and_surface(s, source_node)?;
        if self.bridge_for_surface(surface_id)
            .is_some_and(|bridge| bridge.is_native_node_effectively_inert(native_node))
        {
            return Err(throw_type_error(s, "cannot start outbound drag from an inert node"));
        }
        let effects = get_prop(s, options, "allowedEffects")?;
        let allowed_actions = if effects.is_null_or_undefined() {
            DragActions::Copy
        } else {
            let effects = array(s, effects, "allowedEffects must be an array")?;
            let len = effects.length();
            if !(1..=2).contains(&len) {
                return Err(throw_range_error(s, "allowedEffects must contain 1 or 2 entries"));
            }
            let (mut copy, mut move_) = (false, false);
            for index in 0..len {
                let value = effects.get_index(s, index).ok_or(PendingException)?;
                let value = Local::<v8::String>::try_from(value).map_err(|_| {
                    throw_type_error(s, "allowedEffects must contain only copy or move")
                })?;
                match value.to_rust_string_lossy(s).as_str() {
                    "copy" => copy = true,
                    "move" => move_ = true,
                    _ => return Err(throw_type_error(s, "allowedEffects must contain only copy or move")),
                }
            }
            match (copy, move_) {
                (true, false) => DragActions::Copy,
                (false, true) => DragActions::Move,
                (true, true) => DragActions::CopyMove,
                (false, false) => unreachable!("validated a nonempty action set"),
            }
        };
        let items = if system_paths {
            let mode = if allowed_actions.contains(DragAction::Move) {
                host_services::fs::FileMode::ReadWrite
            } else {
                host_services::fs::FileMode::Read
            };
            let value = get_prop(s, options, "entries")?;
            let entries = array(s, value, "outbound system drag entries must be an array")?;
            let uris = self.work.system_drag_uris(s, entries, mode)?;
            vec![("text/uri-list".into(), uris)]
        } else {
            let value = get_prop(s, options, "items")?;
            let items_arr = array(s, value, "outbound drag items must be an array")?;
            read_outbound_items(s, items_arr)?
        };
        let on_end = drag_end_callback(s, options)?;
        // Option getters can synchronously start another drag.
        self.require_drag_start(s)?;
        let Some(native_surface) = self.platform_surface(surface_id) else {
            return throw_drag_error(s, "E_DRAG_NO_LIVE_PRESS",
                "originating platform surface is unavailable for outbound drag");
        };
        let handle = self.drag_handle(s, self.dnd.next_id.get(), DragKind::Outbound)?;
        if native_surface
            .begin_outbound_drag(OutboundDragPayload::new(items).with_allowed_actions(allowed_actions))
            .is_err()
        {
            return throw_drag_error(s, "E_DRAG_NO_LIVE_PRESS",
                "outbound drag requires an active live press on the originating surface");
        }
        let drag_id = self.dnd.alloc_id();
        let _ = self.bridges.take_active_gesture_grant();
        let on_end = on_end.map(|f| Global::new(s, f));
        *self.dnd.roots.outbound.borrow_mut() = Some(OutboundDrag {
            id: drag_id,
            surface: surface_id,
            source_node: native_node,
            on_end,
        });
        Ok(handle)
    }

    fn cancel_outbound_drag_in_ctx(
        &self,
        s: &mut PinScope<'_, '_>,
        expected_id: Option<u64>,
        reason: &'static str,
    ) -> JsResult<()> {
        let Some(drag) = self.dnd.roots.outbound.borrow_mut()
            .take_if(|drag| expected_id.is_none_or(|id| drag.id == id))
        else {
            return Ok(());
        };
        if let Some(surface) = self.platform_surface(drag.surface) {
            surface.cancel_outbound_drag();
        }
        if let Some(on_end) = drag.on_end {
            call_on_end(s, on_end, "accepted", false, DragEffect::None, reason)?;
        }
        Ok(())
    }

    fn start_internal_drag<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        source_node: &ui_bridge::NativeNode,
        options: Local<'s, Object>,
    ) -> JsResult<Local<'s, Object>> {
        self.require_drag_start(s)?;
        let (surface, native_node) = self.resolve_node_and_surface(s, source_node)?;
        if self.bridge_for_surface(surface)
            .is_some_and(|bridge| bridge.is_native_node_effectively_inert(native_node))
        {
            return Err(throw_type_error(s, "cannot start internal drag from an inert node"));
        }
        let value = get_prop(s, options, "types")?;
        let types_arr = array(s, value, "drag types must be an array")?;
        let len = types_arr.length();
        let mut types = Vec::new();
        for index in 0..len {
            let value = types_arr.get_index(s, index).ok_or(PendingException)?;
            let value = Local::<v8::String>::try_from(value)
                .map_err(|_| throw_type_error(s, "drag types must contain strings"))?;
            types.push(value.to_rust_string_lossy(s));
        }
        let payload = get_prop(s, options, "payload")?;
        let on_end = drag_end_callback(s, options)?;
        self.require_drag_start(s)?;
        let drag_id = self.dnd.alloc_id();
        let handle = self.drag_handle(s, drag_id, DragKind::Internal)?;
        let _ = self.bridges.take_active_gesture_grant();
        let payload = Global::new(s, payload);
        let on_end = on_end.map(|f| Global::new(s, f));
        *self.dnd.roots.internal.borrow_mut() = Some(InternalDrag {
            id: drag_id,
            surface,
            source_node: native_node,
            types,
            payload,
            on_end,
            hovered: Vec::new(),
            accepted: None,
        });
        Ok(handle)
    }

    fn drag_handle<'s>(self: &Rc<Self>, s: &mut PinScope<'s, '_>, id: u64, kind: DragKind) -> JsResult<Local<'s, Object>> {
        let handle = Object::new(s);
        number_prop(s, handle, "id", id as f64)?;
        let weak = Rc::downgrade(self);
        let cancel = new_closure(s, move |s, _, _| {
            if let Some(session) = weak.upgrade() {
                let _ = match kind {
                    DragKind::Internal => session.cancel_internal_drag_in_ctx(s, Some(id), "cancel"),
                    DragKind::Outbound | DragKind::System => session.cancel_outbound_drag_in_ctx(s, Some(id), "cancel"),
                };
            }
        })?;
        set_method(s, handle, "cancel", cancel)?;
        Ok(handle)
    }

    fn cancel_internal_drag_in_ctx(
        &self,
        s: &mut PinScope<'_, '_>,
        expected_id: Option<u64>,
        reason: &'static str,
    ) -> JsResult<()> {
        let Some(drag) = self.dnd.roots.internal.borrow_mut()
            .take_if(|drag| expected_id.is_none_or(|id| drag.id == id))
        else {
            return Ok(());
        };
        if let Some(bridge) = self.bridge_for_surface(drag.surface) {
            for node in drag.hovered {
                if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave) {
                    let ev = build_drag_event(
                        s,
                        drag.id,
                        "internal",
                        &drag.types,
                        0,
                        Point::new(CssPx(0.0), CssPx(0.0)),
                        BoxGeometry::from_window(None, node),
                        DragEffect::Move,
                        Rc::new(Cell::new(None)),
                        Rc::new(Cell::new(false)),
                    )?;
                    bridge.invoke_event_callback(s, cb, ev)?;
                }
            }
        }
        if let Some(on_end) = drag.on_end {
            call_on_end(s, on_end, "dropped", false, DragEffect::None, reason)?;
        }
        Ok(())
    }

    /// Cancels an active internal drag (e.g. Escape, detach, surface loss) inside a bridge turn.
    pub(crate) fn cancel_internal_drag(&self, surface_filter: Option<SurfaceId>, reason: &'static str) -> SessionResult<()> {
        if self.shutdown_started.get() {
            return Ok(());
        }
        let matches = self
            .dnd
            .roots.internal
            .borrow()
            .as_ref()
            .is_some_and(|d| surface_filter.is_none_or(|s| d.surface == s));
        if !matches {
            return Ok(());
        }
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return Ok(());
        };
        let Some(engine) = engine.as_mut() else {
            return Ok(());
        };
        self.bridges
            .run(engine.turn(), |js| {
                js.with_context(|s| self.cancel_internal_drag_in_ctx(s, None, reason))
            })
            .map_err(|error| self.diagnostic(error).into())
    }

    /// Cancels any active internal or outbound drag whose source node was detached or became
    /// effectively inert, and prunes inert targets from an active external drag.
    pub(crate) fn reconcile_inert_drags(&self) -> SessionResult<()> {
        if self.shutdown_started.get() {
            return Ok(());
        }
        let internal_cancel = {
            let guard = self.dnd.roots.internal.borrow();
            guard.as_ref().and_then(|drag| {
                let bridge = self.bridge_for_surface(drag.surface);
                let attached = bridge
                    .as_ref()
                    .is_some_and(|b| b.is_native_node_attached(drag.source_node));
                if !attached {
                    return Some("detach");
                }
                let inert = bridge
                    .as_ref()
                    .is_some_and(|b| b.is_native_node_effectively_inert(drag.source_node));
                inert.then_some("inert")
            })
        };
        if let Some(reason) = internal_cancel {
            self.cancel_internal_drag(None, reason)?;
        }

        let outbound_cancel = {
            let guard = self.dnd.roots.outbound.borrow();
            guard.as_ref().and_then(|drag| {
                let bridge = self.bridge_for_surface(drag.surface);
                let attached = bridge
                    .as_ref()
                    .is_some_and(|b| b.is_native_node_attached(drag.source_node));
                if !attached {
                    return Some((drag.id, "detach"));
                }
                let inert = bridge
                    .as_ref()
                    .is_some_and(|b| b.is_native_node_effectively_inert(drag.source_node));
                inert.then_some((drag.id, "inert"))
            })
        };
        if let Some((drag_id, reason)) = outbound_cancel
            && let Ok(mut engine) = self.engine.try_borrow_mut()
            && let Some(engine) = engine.as_mut()
        {
            self.bridges
                .run(engine.turn(), |js| {
                    js.with_context(|s| {
                        self.cancel_outbound_drag_in_ctx(s, Some(drag_id), reason)
                    })
                })
                .map_err(|error| self.diagnostic(error))?;
        }

        let external_inert = {
            let guard = self.dnd.external.borrow();
            guard.as_ref().and_then(|ext| {
                let bridge = self.bridge_for_surface(ext.surface)?;
                let inert_nodes: Vec<NodeId> = ext
                    .hovered
                    .iter()
                    .copied()
                    .filter(|node| bridge.is_native_node_effectively_inert(*node))
                    .collect();
                if inert_nodes.is_empty() {
                    None
                } else {
                    Some((ext.surface, ext.id, ext.types.clone(), ext.file_count, inert_nodes))
                }
            })
        };
        if let Some((surface, drag_id, types, file_count, inert_nodes)) = external_inert {
            if let Some(ext) = self.dnd.external.borrow_mut().as_mut()
                && ext.id == drag_id
            {
                ext.hovered.retain(|node| !inert_nodes.contains(node));
                if ext
                    .accepted
                    .is_some_and(|(target, _)| inert_nodes.contains(&target))
                {
                    ext.accepted = None;
                }
            }
            if let Some(bridge) = self.bridge_for_surface(surface)
                && let Ok(mut engine) = self.engine.try_borrow_mut()
                && let Some(engine) = engine.as_mut()
            {
                self.bridges
                    .run(engine.turn(), |js| {
                        js.with_context(|s| {
                            for node in inert_nodes {
                                if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave)
                                {
                                    let ev = build_drag_event(
                                        s,
                                        drag_id,
                                        "external",
                                        &types,
                                        file_count,
                                        Point::new(CssPx(0.0), CssPx(0.0)),
                                        BoxGeometry::from_window(None, node),
                                        DragEffect::Copy,
                                        Rc::new(Cell::new(None)),
                                        Rc::new(Cell::new(false)),
                                    )?;
                                    bridge.invoke_event_callback(s, cb, ev)?;
                                }
                            }
                            Ok(())
                        })
                    })
                    .map_err(|error| self.diagnostic(error))?;
            }
        }
        Ok(())
    }

    /// Cancels any internal, external, or outbound drag targeting a surface that was just destroyed.
    pub(crate) fn cancel_drags_for_surface(&self, surface: SurfaceId) -> SessionResult<()> {
        if self
            .dnd
            .external
            .borrow()
            .as_ref()
            .is_some_and(|ext| ext.surface == surface)
        {
            self.dnd.external.borrow_mut().take();
        }
        let has_outbound = self
            .dnd
            .roots.outbound
            .borrow()
            .as_ref()
            .is_some_and(|d| d.surface == surface);
        if has_outbound
            && let Ok(mut engine) = self.engine.try_borrow_mut()
            && let Some(engine) = engine.as_mut()
        {
            self.bridges
                .run(engine.turn(), |js| {
                    js.with_context(|s| self.cancel_outbound_drag_in_ctx(s, None, "surface-lost"))
                })
                .map_err(|error| self.diagnostic(error))?;
        }
        self.cancel_internal_drag(Some(surface), "surface-lost")
    }

    /// Handles `Escape` cancellation for an active internal drag.
    /// Returns `true` if Escape cancelled an active drag.
    pub(crate) fn handle_drag_key(&self, state: KeyState, key: &KeyEvent) -> SessionResult<bool> {
        if state != KeyState::Pressed
            || key.key != Key::Named(NamedKey::Escape)
            || !self.dnd.has_active_internal()
        {
            return Ok(false);
        }
        self.cancel_internal_drag(None, "escape")?;
        Ok(true)
    }

    /// Handles pointer motion/release/cancel while an internal drag is active.
    pub(crate) fn handle_internal_drag_pointer(
        &self,
        window: &Window,
        surface: SurfaceId,
        action: PointerAction,
        position: Point<CssPx, Css>,
    ) -> SessionResult<()> {
        if self.shutdown_started.get() || !self.dnd.has_active_internal() {
            return Ok(());
        }
        let (drag_surface, source_node) = {
            let guard = self.dnd.roots.internal.borrow();
            let Some(drag) = guard.as_ref() else {
                return Ok(());
            };
            (drag.surface, drag.source_node)
        };
        // Auto-cancel if the source node was detached or became effectively inert while dragging.
        let bridge_for_source = self.bridge_for_surface(drag_surface);
        let live = bridge_for_source
            .as_ref()
            .is_some_and(|bridge| bridge.is_native_node_attached(source_node));
        if !live {
            return self.cancel_internal_drag(None, "detach");
        }
        if bridge_for_source
            .as_ref()
            .is_some_and(|bridge| bridge.is_native_node_effectively_inert(source_node))
        {
            return self.cancel_internal_drag(None, "inert");
        }
        if action == PointerAction::Cancelled {
            return self.cancel_internal_drag(None, "cancel");
        }
        if !matches!(action, PointerAction::Moved | PointerAction::Released) {
            return Ok(());
        }
        let Some(bridge) = self.bridge_for_surface(surface) else {
            return Ok(());
        };
        let chain = window.chain_at_css(position);
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return Ok(());
        };
        let Some(engine) = engine.as_mut() else {
            return Ok(());
        };
        self.bridges
            .run(engine.turn(), |js| {
                js.with_context(|s| {
                    let (drag_id, types, prev_hovered) = {
                        let guard = self.dnd.roots.internal.borrow();
                        let Some(drag) = guard.as_ref() else {
                            return Ok(());
                        };
                        (drag.id, drag.types.clone(), drag.hovered.clone())
                    };
                    let accepted = self.dispatch_hover_and_over(
                        s,
                        &bridge,
                        Some(window),
                        drag_id,
                        "internal",
                        &types,
                        0,
                        position,
                        DragEffect::Move,
                        &prev_hovered,
                        &chain,
                        None,
                    )?;
                    if action == PointerAction::Moved {
                        if let Some(drag) = self.dnd.roots.internal.borrow_mut().as_mut()
                            && drag.id == drag_id
                        {
                            drag.hovered = chain;
                            drag.accepted = accepted;
                        }
                        return Ok(());
                    }
                    // Hover callbacks can cancel and replace this drag before release is committed.
                    let Some(drag) = self.dnd.roots.internal.borrow_mut().take_if(|drag| drag.id == drag_id) else {
                        return Ok(());
                    };
                    if let Some((target_node, effect)) = accepted {
                        let drop_payload = Local::new(s, &drag.payload);
                        let dropped = self.dispatch_drop(
                            s,
                            &bridge,
                            Some(window),
                            drag.id,
                            "internal",
                            &drag.types,
                            position,
                            effect,
                            target_node,
                            &chain,
                            Some(drop_payload),
                            None,
                        )?;
                        if let Some(on_end) = drag.on_end {
                            let effect = if dropped { effect } else { DragEffect::None };
                            call_on_end(s, on_end, "dropped", dropped, effect, if dropped { "drop" } else { "cancel" })?;
                        }
                    } else {
                        for node in chain {
                            if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave) {
                                let ev = build_drag_event(
                                    s,
                                    drag.id,
                                    "internal",
                                    &drag.types,
                                    0,
                                    position,
                                    BoxGeometry::from_window(Some(window), node),
                                    DragEffect::Move,
                                    Rc::new(Cell::new(None)),
                                    Rc::new(Cell::new(false)),
                                )?;
                                bridge.invoke_event_callback(s, cb, ev)?;
                            }
                        }
                        if let Some(on_end) = drag.on_end {
                            call_on_end(s, on_end, "dropped", false, DragEffect::None, "cancel")?;
                        }
                    }
                    Ok(())
                })
            })
            .map_err(|error| self.diagnostic(error).into())
    }

    /// Handles external platform drag events (`Entered`, `Moved`, `Left`, `Dropped`)
    /// through the exact `Window::chain_at_css` hit-testing pipeline.
    ///
    /// Hover stages expose MIME types & file count only (never raw paths or handles).
    /// Only an accepted drop mints confined read-only file and directory capabilities.
    pub(crate) fn handle_external_drag(
        self: &Rc<Self>,
        window: &Window,
        surface: SurfaceId,
        event: &DragEvent,
    ) -> SessionResult<()> {
        if self.shutdown_started.get() {
            return Ok(());
        }
        let Some(bridge) = self.bridge_for_surface(surface) else {
            return Ok(());
        };
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return Ok(());
        };
        let Some(engine) = engine.as_mut() else {
            return Ok(());
        };
        let mut reply = None;
        self.bridges
            .run(engine.turn(), |js| {
                js.with_context(|s| match event {
                    DragEvent::Entered { position, .. } | DragEvent::Moved { position } => {
                        let mut drag = if let DragEvent::Entered { paths, .. } = event {
                            ExternalDrag {
                                id: self.dnd.alloc_id(),
                                surface,
                                types: infer_external_mime_types(&self.work, paths),
                                file_count: paths.len(),
                                hovered: Vec::new(),
                                enter_effects: Vec::new(),
                                accepted: None,
                            }
                        } else {
                            let Some(drag) = self.dnd.external.borrow_mut().take_if(|drag| drag.surface == surface) else {
                                return Ok(());
                            };
                            drag
                        };
                        let chain = window.chain_at_css(*position);
                        drag.accepted = self.dispatch_hover_and_over(
                            s,
                            &bridge,
                            Some(window),
                            drag.id,
                            "external",
                            &drag.types,
                            drag.file_count,
                            *position,
                            DragEffect::Copy,
                            &drag.hovered,
                            &chain,
                            Some(&mut drag.enter_effects),
                        )?;
                        let requested = drag.accepted.map_or(DragAction::None, |(_, effect)| effect.into());
                        reply = Some(requested);
                        drag.hovered = chain;
                        *self.dnd.external.borrow_mut() = Some(drag);
                        Ok(())
                    }
                    DragEvent::Left => {
                        let Some(ext) = self.dnd.external.borrow_mut().take_if(|drag| drag.surface == surface) else {
                            return Ok(());
                        };
                        for node in ext.hovered {
                            if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave) {
                                let ev = build_drag_event(
                                    s,
                                    ext.id,
                                    "external",
                                    &ext.types,
                                    ext.file_count,
                                    Point::new(CssPx(0.0), CssPx(0.0)),
                                    BoxGeometry::from_window(Some(window), node),
                                    DragEffect::Copy,
                                    Rc::new(Cell::new(None)),
                                    Rc::new(Cell::new(false)),
                                )?;
                                bridge.invoke_event_callback(s, cb, ev)?;
                            }
                        }
                        Ok(())
                    }
                    DragEvent::Dropped { paths, position }
                    | DragEvent::DroppedWithAction { paths, position, .. } => {
                        let action = event.drop_action().expect("matched a drop");
                        let existing = self.dnd.external.borrow_mut().take_if(|drag| drag.surface == surface);
                        let chain = window.chain_at_css(*position);
                        let (drag_id, types, hovered, accepted) = if let Some(drag) = existing {
                            (drag.id, drag.types, drag.hovered, drag.accepted)
                        } else {
                            // Preview can simulate a drop without separate enter/motion steps.
                            let id = self.dnd.alloc_id();
                            let types = infer_external_mime_types(&self.work, paths);
                            let accepted = self.dispatch_hover_and_over(
                                s, &bridge, Some(window), id, "external", &types, paths.len(),
                                *position, DragEffect::Copy, &[], &chain, Some(&mut Vec::new()),
                            )?;
                            (id, types, chain.clone(), accepted)
                        };
                        if action != DragAction::None
                            && let Some((target, effect)) = accepted
                            && DragAction::from(effect) == action
                            && let Some(index) = chain.iter().position(|&node| node == target)
                            && chain[..=index].iter().any(|&node| bridge.dnd_callback(s, node, DndEventKind::Drop).is_some())
                            && let Some(entries) = self.work.mint_dropped_handles(s, paths, action)?
                        {
                            if self.dispatch_drop(
                                s, &bridge, Some(window), drag_id, "external", &types, *position,
                                effect, target, &chain, None, Some(entries),
                            )? {
                                reply = Some(action);
                            }
                        } else {
                            for node in hovered {
                                if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave) {
                                    let ev = build_drag_event(
                                        s,
                                        drag_id,
                                        "external",
                                        &types,
                                        paths.len(),
                                        *position,
                                        BoxGeometry::from_window(Some(window), node),
                                        DragEffect::Copy,
                                        Rc::new(Cell::new(None)),
                                        Rc::new(Cell::new(false)),
                                    )?;
                                    bridge.invoke_event_callback(s, cb, ev)?;
                                }
                            }
                        }
                        Ok(())
                    }
                    DragEvent::OutboundFinished { action } => {
                        let Some(drag) = self.dnd.roots.outbound.borrow_mut().take_if(|drag| drag.surface == surface) else {
                            return Ok(());
                        };
                        let accepted = *action != DragAction::None;
                        if let Some(on_end) = drag.on_end {
                            call_on_end(s, on_end, "accepted", accepted, (*action).into(), if accepted { "finished" } else { "cancel" })?;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                })
            })
            .map_err(|error| self.diagnostic(error))?;
        if let Some(action) = reply {
            window.surface().set_drag_action(action);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_hover_and_over(
        &self,
        s: &mut PinScope<'_, '_>,
        bridge: &Rc<ui_bridge::UiBridge>,
        window: Option<&Window>,
        drag_id: u64,
        source: &'static str,
        types: &[String],
        file_count: usize,
        position: Point<CssPx, Css>,
        default_effect: DragEffect,
        prev_hovered: &[NodeId],
        chain: &[NodeId],
        mut enter_effects: Option<&mut Vec<(NodeId, DragEffect)>>,
    ) -> JsResult<Option<(NodeId, DragEffect)>> {
        // 1. Fire onDragLeave on nodes no longer under the pointer.
        for &node in prev_hovered {
            if !chain.contains(&node)
                && let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragLeave)
            {
                let ev = build_drag_event(
                    s,
                    drag_id,
                    source,
                    types,
                    file_count,
                    position,
                    BoxGeometry::from_window(window, node),
                    default_effect,
                    Rc::new(Cell::new(None)),
                    Rc::new(Cell::new(false)),
                )?;
                bridge.invoke_event_callback(s, cb, ev)?;
            }
        }
        if let Some(effects) = &mut enter_effects {
            effects.retain(|(node, _)| chain.contains(node));
        }
        // 2. Fire onDragEnter on newly entered nodes (root to leaf).
        for &node in chain {
            if !prev_hovered.contains(&node)
                && let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragEnter)
            {
                let acc_cell = Rc::new(Cell::new(None));
                let ev = build_drag_event(
                    s,
                    drag_id,
                    source,
                    types,
                    file_count,
                    position,
                    BoxGeometry::from_window(window, node),
                    default_effect,
                    acc_cell.clone(),
                    Rc::new(Cell::new(false)),
                )?;
                bridge.invoke_event_callback(s, cb, ev)?;
                if let Some(effects) = &mut enter_effects
                    && let Some(effect) = acc_cell.get().filter(|effect| *effect != DragEffect::None)
                {
                    effects.push((node, effect));
                }
            }
        }
        // 3. Fire synchronous onDragOver bubbling from leaf to root; first acceptor wins.
        let mut accepted: Option<(NodeId, DragEffect)> = None;
        let stopped = Rc::new(Cell::new(false));
        for &node in chain.iter().rev() {
            if stopped.get() {
                break;
            }
            let mut effect = enter_effects.as_deref().and_then(|effects| {
                effects.iter().find_map(|(entered, effect)| (*entered == node).then_some(*effect))
            });
            if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::DragOver) {
                let acc_cell = Rc::new(Cell::new(None));
                let ev = build_drag_event(
                    s,
                    drag_id,
                    source,
                    types,
                    file_count,
                    position,
                    BoxGeometry::from_window(window, node),
                    default_effect,
                    acc_cell.clone(),
                    stopped.clone(),
                )?;
                bridge.invoke_event_callback(s, cb, ev)?;
                effect = acc_cell.get().or(effect);
            }
            if accepted.is_none()
                && let Some(effect) = effect.filter(|effect| *effect != DragEffect::None)
            {
                accepted = Some((node, effect));
            }
        }
        Ok(accepted)
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_drop<'s>(
        &self,
        s: &mut PinScope<'s, '_>,
        bridge: &Rc<ui_bridge::UiBridge>,
        window: Option<&Window>,
        drag_id: u64,
        source: &'static str,
        types: &[String],
        position: Point<CssPx, Css>,
        effect: DragEffect,
        target_node: NodeId,
        chain: &[NodeId],
        payload: Option<Local<'s, Value>>,
        entries: Option<DroppedEntries<'s>>,
    ) -> JsResult<bool> {
        let stopped = Rc::new(Cell::new(false));
        let cancelled = Rc::new(Cell::new(false));
        // Bubble from the accepting target up through its ancestors in `chain`.
        let target_idx = chain.iter().position(|&n| n == target_node);
        let slice = match target_idx {
            Some(idx) => &chain[..=idx],
            None => chain,
        };
        let files_len = entries.as_ref().map_or(0, |entries| entries.files.length() as usize);
        for &node in slice.iter().rev() {
            if stopped.get() {
                break;
            }
            if let Some(cb) = bridge.dnd_callback(s, node, DndEventKind::Drop) {
                let geom = BoxGeometry::from_window(window, node);
                let ev = drag_event_fields(s, drag_id, source, types, Some(effect), files_len, position, geom)?;
                let payload = payload.unwrap_or_else(|| v8::undefined(s).into());
                set_prop(s, ev, "payload", payload)?;
                let (files, directories, system_entries) = match &entries {
                    Some(entries) => (entries.files, entries.directories, entries.system_entries),
                    None => (Array::new(s, 0), Array::new(s, 0), Array::new(s, 0)),
                };
                set_prop(s, ev, "files", files.into())?;
                set_prop(s, ev, "directories", directories.into())?;
                set_prop(s, ev, "systemEntries", system_entries.into())?;
                let cancelled = Rc::clone(&cancelled);
                let prevent = new_closure(s, move |_, _, _| cancelled.set(true))?;
                set_method(s, ev, "preventDefault", prevent)?;
                let stop_cell = stopped.clone();
                let stop = new_closure(s, move |_, _, _| stop_cell.set(true))?;
                set_method(s, ev, "stopPropagation", stop)?;
                bridge.invoke_event_callback(s, cb, ev)?;
            }
        }
        Ok(!cancelled.get())
    }
}

fn read_outbound_items<'s>(
    s: &mut PinScope<'s, '_>,
    items: Local<'s, Array>,
) -> JsResult<Vec<(String, Vec<u8>)>> {
    let len = items.length();
    if !(1..=MAX_OUTBOUND_DRAG_ITEMS as u32).contains(&len) {
        return Err(throw_range_error(s, "outbound drag items must contain between 1 and 16 MIME entries"));
    }
    let mut payload = Vec::with_capacity(len as usize);
    let mut remaining = MAX_OUTBOUND_DRAG_BYTES;
    for index in 0..len {
        let value = items.get_index(s, index).ok_or(PendingException)?;
        let entry = Local::<Object>::try_from(value)
            .map_err(|_| throw_type_error(s, "outbound drag item must be an object"))?;
        let mime = get_prop(s, entry, "mime")?;
        let mime = Local::<v8::String>::try_from(mime)
            .map_err(|_| throw_type_error(s, "outbound drag MIME type must be a string"))?
            .to_rust_string_lossy(s);
        if mime.trim().is_empty() || mime.chars().any(char::is_control) {
            return Err(throw_type_error(s, "outbound drag MIME type must be non-empty without control characters"));
        }
        let data = get_prop(s, entry, "data")?;
        let bytes = if let Ok(text) = Local::<v8::String>::try_from(data) {
            if text.length() > remaining || text.utf8_length(s) > remaining {
                return throw_drag_error(s, "E_LIMIT", "outbound drag payload exceeds 4 MiB limit");
            }
            text.to_rust_string_lossy(s).into_bytes()
        } else if let Ok(view) = Local::<v8::Uint8Array>::try_from(data) {
            if view.byte_length() > remaining {
                return throw_drag_error(s, "E_LIMIT", "outbound drag payload exceeds 4 MiB limit");
            }
            read_uint8_array(s, view, remaining, "outbound drag Uint8Array")?
        } else {
            return Err(throw_type_error(s, "outbound drag item.data must be a string or Uint8Array"));
        };
        remaining -= bytes.len();
        payload.push((mime, bytes));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_drag_preserves_view_offsets_and_rejects_invalid_or_oversized_payloads() {
        let mut rt = js_runtime::JsRuntime::new(js_runtime::RuntimeLimits::default()).unwrap();
        rt.with_context(|s| {
            let global = s.get_current_context().global(s);
            let read = new_closure(s, |s, args, mut rv| {
                let result = (|| {
                    let items = array(s, args.get(0), "expected items")?;
                    read_outbound_items(s, items)
                })();
                if let Ok(items) = result {
                    let receiver = args.get(1);
                    let Ok(receiver) = Local::<Function>::try_from(receiver) else { return; };
                    for (mime, bytes) in items {
                        let Ok(mime) = alloc_string(s, &mime) else { return; };
                        let Ok(bytes) = js_runtime::v8_helpers::alloc_bytes(s, &bytes) else { return; };
                        let this = v8::undefined(s).into();
                        if receiver.call(s, this, &[mime.into(), bytes.into()]).is_none() {
                            return;
                        }
                    }
                    rv.set(v8::Boolean::new(s, true).into());
                }
            })?;
            set_method(s, global, "readOutbound", read)?;
            let source = alloc_string(s, r#"
                const item = (data, mime = 'application/octet-stream') => ({mime, data});
                const seen = [];
                readOutbound([item(new Uint8Array([7, 8, 9]).subarray(1)), item('é\0', 'text/plain')],
                    (mime, bytes) => seen.push(`${mime}:${Array.from(bytes)}`));
                if (seen.join('|') !== 'application/octet-stream:8,9|text/plain:195,169,0')
                    throw Error(`unexpected payload: ${seen}`);

                const detached = new Uint8Array(1);
                detached.buffer.transfer();
                const reject = (items, expected) => {
                    try { readOutbound(items, () => { throw Error('delivered invalid payload'); }); }
                    catch (e) { if ((e.code ?? e.name) === expected) return; throw e; }
                    throw Error(`expected ${expected}`);
                };
                reject([item(detached)], 'TypeError');
                reject([item(new Uint8Array(new SharedArrayBuffer(1)))], 'TypeError');
                reject([item(new Uint8Array(new ArrayBuffer(1, { maxByteLength: 2 })))], 'TypeError');
                reject([item(new DataView(new ArrayBuffer(1)))], 'TypeError');
                reject([item('data', 'bad\nmime')], 'TypeError');
                reject([], 'RangeError');
                reject(Array.from({ length: 17 }, () => item('')), 'RangeError');
                const exact = item(new Uint8Array(4 * 1024 * 1024));
                readOutbound([exact], (_, bytes) => {
                    if (bytes.length !== 4 * 1024 * 1024) throw Error('truncated payload');
                });
                reject([exact, item('é')], 'E_LIMIT');
                reject([item('é'.repeat(2 * 1024 * 1024 + 1))], 'E_LIMIT');
            "#)?;
            let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
            script.run(s).ok_or(PendingException)?;
            Ok(())
        }).unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
    }
}
