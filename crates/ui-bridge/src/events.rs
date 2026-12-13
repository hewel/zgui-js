//! Native listener roots and owned snapshots. No native borrow crosses into JavaScript.
//!
//! `onFocus`/`onBlur` deliberately subscribe to native `FocusIn`/`FocusOut`, so their
//! snapshot types are `focusin`/`focusout` and they participate in native bubbling.
//! Timestamps are monotonic milliseconds, positions are window-relative CSS pixels,
//! pointer IDs are lossless decimal strings, and selection offsets are UTF-16 code units.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use crate::UiBridge;
use crate::js::{self, Function, Global, L, Object, S, ToValue, Value, put_key};
use js_runtime::{
    JsResult,
    helpers::{throw_range_error, throw_reference_error, throw_type_error},
    js as engine, new_closure, set_tracked_slot,
};
use rustc_hash::{FxHashMap, FxHashSet};
use zgui::{
    view::{DomHandle, EventCx, ListenerId, NodeId},
    vocab::{
        EventKind, FocusCause, Key, KeyLocation, ListenerOptions, Modifiers, NamedKey, Payload,
        Phase, PhysicalKey, PinchPhase, PointerButton, PointerKind, PointerSample, ScrollDelta,
        ScrollPhase, Timestamp, ValueChange,
    },
};

use crate::registry::Handle;

pub(crate) type Dispatcher = dyn Fn(u64, &mut EventCx<'_>);

struct Listener {
    native: NodeId,
    registration: ListenerId,
    callback: u64,
}

struct BoundListener {
    kind: EventKind,
    capture: bool,
    listener: Listener,
}

enum OwnerListeners {
    One(BoundListener),
    Many(Vec<BoundListener>),
}

/// Persistent roots are held here, never in closures owned by the native tree.
pub(crate) struct Events {
    dom: DomHandle,
    listeners: FxHashMap<u64, OwnerListeners>,
    callbacks: FxHashMap<u64, Global<engine::Function>>,
    dismiss_callbacks: FxHashSet<u64>,
    next_callback: u64,
}

impl Events {
    pub(crate) fn new(dom: DomHandle) -> Self {
        Self {
            dom,
            listeners: FxHashMap::default(),
            callbacks: FxHashMap::default(),
            dismiss_callbacks: FxHashSet::default(),
            next_callback: 1,
        }
    }

    fn reserve(&mut self, ctx: &mut S<'_, '_>) -> JsResult<u64> {
        let id = self.next_callback;
        self.next_callback = id
            .checked_add(1)
            .ok_or_else(|| throw_range_error(ctx, "native callback identifiers exhausted"))?;
        Ok(id)
    }

    pub(crate) fn set<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        owner: Handle,
        native: NodeId,
        (kind, capture): (EventKind, bool),
        value: Value<'js>,
        dispatcher: Rc<Dispatcher>,
    ) -> JsResult<()> {
        let callback = if value.is_null() || value.is_undefined() {
            None
        } else {
            Some(Function::try_from(value).map_err(|_| throw_type_error(
                ctx, "native event properties accept only Function, null, or undefined; listener options are unsupported",
            ))?)
        };
        // Validate everything before replacing a working listener.
        let id = if callback.is_some() {
            Some(self.reserve(ctx)?)
        } else {
            None
        };
        let token = owner.token();
        if let Some(old) = self.take_listener(token, kind, capture) {
            self.dom.remove_listener(old.native, old.registration);
            self.callbacks.remove(&old.callback);
        }
        if let (Some(callback), Some(id)) = (callback, id) {
            self.callbacks.insert(id, Global::new(ctx, callback));
            let registration = self.dom.add_listener(
                native,
                kind,
                ListenerOptions {
                    capture,
                    ..ListenerOptions::DEFAULT
                },
                Rc::new(move |event| dispatcher(id, event)),
            );
            let bound = BoundListener {
                kind,
                capture,
                listener: Listener {
                    native,
                    registration,
                    callback: id,
                },
            };
            match self.listeners.get_mut(&token) {
                None => {
                    self.listeners.insert(token, OwnerListeners::One(bound));
                }
                Some(entry) => match entry {
                    OwnerListeners::Many(list) => list.push(bound),
                    OwnerListeners::One(_) => {
                        let OwnerListeners::One(first) =
                            std::mem::replace(entry, OwnerListeners::Many(Vec::with_capacity(2)))
                        else {
                            unreachable!();
                        };
                        if let OwnerListeners::Many(list) = entry {
                            list.push(first);
                            list.push(bound);
                        }
                    }
                },
            }
        }
        Ok(())
    }

    fn take_listener(&mut self, token: u64, kind: EventKind, capture: bool) -> Option<Listener> {
        use std::collections::hash_map::Entry;
        let Entry::Occupied(mut occupied) = self.listeners.entry(token) else {
            return None;
        };
        match occupied.get_mut() {
            OwnerListeners::One(bound) => {
                if bound.kind == kind && bound.capture == capture {
                    let OwnerListeners::One(removed) = occupied.remove() else {
                        unreachable!();
                    };
                    Some(removed.listener)
                } else {
                    None
                }
            }
            OwnerListeners::Many(list) => {
                let pos = list
                    .iter()
                    .position(|entry| entry.kind == kind && entry.capture == capture)?;
                let removed = list.swap_remove(pos).listener;
                if list.len() == 1 {
                    let only = list.pop().expect("single remaining listener");
                    *occupied.get_mut() = OwnerListeners::One(only);
                } else if list.is_empty() {
                    occupied.remove();
                }
                Some(removed)
            }
        }
    }

    pub(crate) fn callback<'js>(&self, ctx: &mut S<'js, '_>, id: u64) -> Option<Function<'js>> {
        self.callbacks
            .get(&id)
            .map(|callback| L::new(ctx, callback))
    }

    pub(crate) fn register_dismiss<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        callback: Function<'js>,
    ) -> JsResult<u64> {
        let id = self.reserve(ctx)?;
        self.callbacks.insert(id, Global::new(ctx, callback));
        self.dismiss_callbacks.insert(id);
        Ok(id)
    }

    pub(crate) fn is_dismiss(&self, id: u64) -> bool {
        self.dismiss_callbacks.contains(&id)
    }

    pub(crate) fn remove_callback(&mut self, id: u64) {
        self.callbacks.remove(&id);
        self.dismiss_callbacks.remove(&id);
    }

    /// Removes every listener belonging to one reclaimed bridge node token.
    pub(crate) fn remove(&mut self, token: u64) {
        let Some(owned) = self.listeners.remove(&token) else {
            return;
        };
        let mut retire = |bound: BoundListener| {
            self.dom
                .remove_listener(bound.listener.native, bound.listener.registration);
            self.callbacks.remove(&bound.listener.callback);
            self.dismiss_callbacks.remove(&bound.listener.callback);
        };
        match owned {
            OwnerListeners::One(bound) => retire(bound),
            OwnerListeners::Many(list) => {
                for bound in list {
                    retire(bound);
                }
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.clear_js_handles();
        self.clear_listeners();
    }

    pub(crate) fn clear_js_handles(&mut self) {
        self.callbacks.clear();
        self.dismiss_callbacks.clear();
    }

    pub(crate) fn clear_listeners(&mut self) {
        for (_, owned) in self.listeners.drain() {
            match owned {
                OwnerListeners::One(bound) => {
                    self.dom
                        .remove_listener(bound.listener.native, bound.listener.registration);
                }
                OwnerListeners::Many(list) => {
                    for bound in list {
                        self.dom
                            .remove_listener(bound.listener.native, bound.listener.registration);
                    }
                }
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.callbacks.len()
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(crate) fn event_property(ctx: &mut S<'_, '_>, name: &str) -> JsResult<(EventKind, bool)> {
    parse_event_property(name).ok_or_else(|| {
        throw_type_error(ctx, "unsupported native event property or listener options")
    })
}

pub(crate) fn parse_event_property(name: &str) -> Option<(EventKind, bool)> {
    let (name, capture) = name
        .strip_suffix("Capture")
        .map_or((name, false), |name| (name, true));
    let kind = match name {
        "onClick" => EventKind::Click,
        "onDblClick" => EventKind::DoubleClick,
        "onPointerDown" => EventKind::PointerDown,
        "onPointerMove" => EventKind::PointerMove,
        "onPointerEnter" => EventKind::PointerEnter,
        "onPointerLeave" => EventKind::PointerLeave,
        "onPointerUp" => EventKind::PointerUp,
        "onPointerCancel" => EventKind::PointerCancel,
        "onWheel" => EventKind::Wheel,
        "onPinch" => EventKind::Pinch,
        "onContextMenu" => EventKind::ContextMenu,
        "onKeyDown" => EventKind::KeyDown,
        "onKeyUp" => EventKind::KeyUp,
        "onInput" => EventKind::Input,
        "onChange" => EventKind::Change,
        "onFocus" => EventKind::FocusIn,
        "onBlur" => EventKind::FocusOut,
        "onAnimationStart" => EventKind::AnimationStart,
        "onAnimationIteration" => EventKind::AnimationIteration,
        "onAnimationEnd" => EventKind::AnimationEnd,
        "onAnimationCancel" => EventKind::AnimationCancel,
        "onTransitionRun" => EventKind::TransitionRun,
        "onTransitionStart" => EventKind::TransitionStart,
        "onTransitionEnd" => EventKind::TransitionEnd,
        "onTransitionCancel" => EventKind::TransitionCancel,
        _ => return None,
    };
    Some((kind, capture))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DismissReason {
    OutsidePress,
    Escape,
}

impl DismissReason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::OutsidePress => "outside-press",
            Self::Escape => "escape",
        }
    }
}

pub(crate) fn dismiss_reason(
    kind: EventKind,
    payload: &Payload,
    composing: bool,
) -> Option<DismissReason> {
    match (kind, payload) {
        (EventKind::PointerDown, Payload::Pointer(_)) => Some(DismissReason::OutsidePress),
        (EventKind::KeyDown, Payload::Key(key))
            if !composing && key.key == Key::Named(NamedKey::Escape) =>
        {
            Some(DismissReason::Escape)
        }
        _ => None,
    }
}

js::property_keys! { EventKeys {
    kind => "type",
    timestamp => "timestamp",
    phase => "phase",
    target => "target",
    current_target => "currentTarget",
    shift => "shift",
    control => "control",
    alt => "alt",
    meta => "meta",
    caps_lock => "capsLock",
    num_lock => "numLock",
    modifiers => "modifiers",
    position => "position",
    pointer_id => "pointerId",
    pointer_kind => "pointerKind",
    primary => "primary",
    button => "button",
    button_index => "buttonIndex",
    pressure => "pressure",
    coalesced => "coalesced",
    x => "x",
    y => "y",
    unit => "unit",
    delta => "delta",
    scroll_phase => "scrollPhase",
    gesture_phase => "gesturePhase",
    scale => "scale",
    key => "key",
    character => "character",
    key_without_modifiers => "keyWithoutModifiers",
    dead_key => "deadKey",
    code => "code",
    physical_code => "physicalCode",
    location => "location",
    repeat => "repeat",
    is_composing => "isComposing",
    value => "value",
    start => "start",
    end => "end",
    selection => "selection",
    value_change => "valueChange",
    cause => "cause",
    animation_name => "animationName",
    elapsed_time => "elapsedTime",
    pseudo_element => "pseudoElement",
    property_name => "propertyName",
}}

pub(crate) struct EventSnapshot {
    pub(crate) target: NodeId,
    pub(crate) current_target: NodeId,
    kind: EventKind,
    timestamp: Timestamp,
    phase: Phase,
    modifiers: Modifiers,
    locks: Modifiers,
    composing: bool,
    payload: Payload,
    coalesced: Vec<PointerSample>,
}

impl EventSnapshot {
    pub(crate) fn capture(event: &EventCx<'_>) -> Self {
        Self {
            target: event.target,
            current_target: event.current,
            kind: event.kind,
            timestamp: event.timestamp,
            phase: event.phase,
            modifiers: event.modifiers,
            locks: event.lock_keys(),
            composing: event.is_composing(),
            payload: event.payload().clone(),
            coalesced: event.coalesced().to_vec(),
        }
    }

    pub(crate) fn is_user_gesture(&self) -> bool {
        matches!(
            self.kind,
            EventKind::Click
                | EventKind::PointerDown
                | EventKind::PointerUp
                | EventKind::KeyDown
                | EventKind::KeyUp
                | EventKind::ContextMenu
        )
    }

    /// Wrappers are resolved/retargeted by the owner; no raw native IDs enter JS.
    pub(crate) fn to_js<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        target: Object<'js>,
        current: Object<'js>,
        owner: &Weak<UiBridge>,
    ) -> JsResult<(Object<'js>, DispatchControl)> {
        let keys = EventKeys::get(ctx)?;
        let (object, control) = DispatchControl::begin(
            ctx,
            owner,
            self.kind,
            matches!(self.payload, Payload::Pointer(_)),
        )?;
        put_key!(ctx, object, keys.kind, self.kind.web_name())?;
        put_key!(ctx, object, keys.timestamp, milliseconds(self.timestamp))?;
        put_key!(
            ctx,
            object,
            keys.phase,
            match self.phase {
                Phase::Capture => "capture",
                Phase::Target => "target",
                Phase::Bubble => "bubble",
                _ => "unknown",
            }
        )?;
        put_key!(ctx, object, keys.target, target)?;
        put_key!(ctx, object, keys.current_target, current)?;
        let modifiers = engine::Object::new(ctx)?;
        put_key!(ctx, modifiers, keys.shift, self.modifiers.shift())?;
        put_key!(ctx, modifiers, keys.control, self.modifiers.control())?;
        put_key!(ctx, modifiers, keys.alt, self.modifiers.alt())?;
        put_key!(ctx, modifiers, keys.meta, self.modifiers.meta())?;
        put_key!(ctx, modifiers, keys.caps_lock, self.locks.caps_lock())?;
        put_key!(ctx, modifiers, keys.num_lock, self.locks.num_lock())?;
        put_key!(ctx, object, keys.modifiers, modifiers)?;
        match &self.payload {
            Payload::Pointer(pointer) => {
                put_key!(
                    ctx,
                    object,
                    keys.position,
                    xy_object(ctx, &keys, pointer.position.x.0, pointer.position.y.0)?
                )?;
                put_key!(ctx, object, keys.pointer_id, pointer.id.raw().to_string())?;
                put_key!(ctx, object, keys.pointer_kind, pointer_kind(pointer.kind))?;
                put_key!(ctx, object, keys.primary, pointer.primary)?;
                let button = match pointer.button {
                    Some(PointerButton::Primary) => Some("primary"),
                    Some(PointerButton::Secondary) => Some("secondary"),
                    Some(PointerButton::Middle) => Some("middle"),
                    Some(PointerButton::Back) => Some("back"),
                    Some(PointerButton::Forward) => Some("forward"),
                    Some(PointerButton::Other(_)) => Some("other"),
                    Some(_) => Some("unknown"),
                    None => None,
                };
                put_key!(ctx, object, keys.button, nullable(ctx, button)?)?;
                if let Some(PointerButton::Other(index)) = pointer.button {
                    put_key!(ctx, object, keys.button_index, index)?;
                }
                put_key!(ctx, object, keys.pressure, nullable(ctx, pointer.pressure)?)?;
                let mut samples = Vec::with_capacity(self.coalesced.len());
                for sample in &self.coalesced {
                    let value = engine::Object::new(ctx)?;
                    put_key!(
                        ctx,
                        value,
                        keys.position,
                        xy_object(ctx, &keys, sample.position.x.0, sample.position.y.0)?
                    )?;
                    put_key!(ctx, value, keys.pressure, nullable(ctx, sample.pressure)?)?;
                    put_key!(ctx, value, keys.timestamp, milliseconds(sample.timestamp))?;
                    samples.push(value.into());
                }
                put_key!(
                    ctx,
                    object,
                    keys.coalesced,
                    engine::Array::new_with_elements(ctx, &samples)?
                )?;
            }
            Payload::Wheel(wheel) => {
                let (x, y, unit) = match wheel.delta {
                    ScrollDelta::Pixels(size) => (size.width.0, size.height.0, "pixels"),
                    ScrollDelta::Lines { x, y } => (x, y, "lines"),
                    _ => return Err(throw_type_error(ctx, "unsupported native wheel delta")),
                };
                let delta = xy_object(ctx, &keys, x, y)?;
                put_key!(ctx, delta, keys.unit, unit)?;
                put_key!(ctx, object, keys.delta, delta)?;
                put_key!(
                    ctx,
                    object,
                    keys.scroll_phase,
                    match wheel.phase {
                        ScrollPhase::Discrete => "discrete",
                        ScrollPhase::Started => "started",
                        ScrollPhase::Moved => "moved",
                        ScrollPhase::Ended => "ended",
                        ScrollPhase::Momentum => "momentum",
                        _ => "unknown",
                    }
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.position,
                    xy_object(ctx, &keys, wheel.position.x.0, wheel.position.y.0)?
                )?;
                put_key!(ctx, object, keys.pointer_id, wheel.id.raw().to_string())?;
                put_key!(ctx, object, keys.pointer_kind, pointer_kind(wheel.kind))?;
            }
            Payload::Pinch(pinch) => {
                put_key!(
                    ctx,
                    object,
                    keys.gesture_phase,
                    match pinch.phase {
                        PinchPhase::Begin => "begin",
                        PinchPhase::Update => "update",
                        PinchPhase::End => "end",
                        PinchPhase::Cancel => "cancel",
                        _ => "unknown",
                    }
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.position,
                    xy_object(ctx, &keys, pinch.position.x.0, pinch.position.y.0)?
                )?;
                put_key!(ctx, object, keys.scale, pinch.scale)?;
            }
            Payload::Key(key) => {
                put_key!(ctx, object, keys.key, nullable(ctx, key.key.as_str())?)?;
                put_key!(
                    ctx,
                    object,
                    keys.character,
                    nullable(
                        ctx,
                        match &key.key {
                            Key::Character(text) => Some(text.as_str()),
                            _ => None,
                        }
                    )?
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.key_without_modifiers,
                    nullable(ctx, key.key_without_modifiers.as_str())?
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.dead_key,
                    nullable(
                        ctx,
                        match &key.key {
                            Key::Dead(accent) => accent.map(|accent| accent.to_string()),
                            _ => None,
                        }
                    )?
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.code,
                    nullable(ctx, key.physical.code().map(|code| code.as_str()))?
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.physical_code,
                    nullable(
                        ctx,
                        match key.physical {
                            PhysicalKey::Unidentified(code) => Some(code),
                            _ => None,
                        }
                    )?
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.location,
                    match key.location {
                        KeyLocation::Standard => "standard",
                        KeyLocation::Left => "left",
                        KeyLocation::Right => "right",
                        KeyLocation::Numpad => "numpad",
                        _ => "unknown",
                    }
                )?;
                put_key!(ctx, object, keys.repeat, key.repeat)?;
                put_key!(ctx, object, keys.is_composing, self.composing)?;
            }
            Payload::Value(value) => {
                put_key!(ctx, object, keys.value, value.value.as_str())?;
                let selection = engine::Object::new(ctx)?;
                put_key!(
                    ctx,
                    selection,
                    keys.start,
                    utf8_byte_to_utf16(&value.value, value.selection.start)
                )?;
                put_key!(
                    ctx,
                    selection,
                    keys.end,
                    utf8_byte_to_utf16(&value.value, value.selection.end)
                )?;
                put_key!(ctx, object, keys.selection, selection)?;
                put_key!(
                    ctx,
                    object,
                    keys.value_change,
                    match value.kind {
                        ValueChange::Input => "input",
                        ValueChange::Committed => "committed",
                        _ => "unknown",
                    }
                )?;
            }
            Payload::Focus(focus) => {
                put_key!(
                    ctx,
                    object,
                    keys.cause,
                    match focus.cause {
                        FocusCause::Pointer => "pointer",
                        FocusCause::Keyboard => "keyboard",
                        FocusCause::Programmatic => "programmatic",
                        FocusCause::Window => "window",
                        _ => "unknown",
                    }
                )?;
                // Related is an accessibility ID, not a view NodeId. Do not fabricate a wrapper.
            }
            Payload::Animation(animation) => {
                put_key!(ctx, object, keys.animation_name, animation.name.as_str())?;
                put_key!(
                    ctx,
                    object,
                    keys.elapsed_time,
                    animation.elapsed.as_secs_f64()
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.pseudo_element,
                    animation
                        .pseudo
                        .map(|pseudo| format!("::{}", pseudo.label()))
                        .unwrap_or_default()
                )?;
            }
            Payload::Transition(transition) => {
                put_key!(
                    ctx,
                    object,
                    keys.property_name,
                    transition.property.as_str()
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.elapsed_time,
                    transition.elapsed.as_secs_f64()
                )?;
                put_key!(
                    ctx,
                    object,
                    keys.pseudo_element,
                    transition
                        .pseudo
                        .map(|pseudo| format!("::{}", pseudo.label()))
                        .unwrap_or_default()
                )?;
            }
            _ => return Err(throw_type_error(ctx, "unsupported native event payload")),
        }
        Ok((object, control))
    }

    pub(crate) fn dismiss_reason(&self) -> Option<DismissReason> {
        dismiss_reason(self.kind, &self.payload, self.composing)
    }
}

/// Converts a UTF-8 byte offset in `text` to a UTF-16 code-unit offset.
///
/// Offsets beyond `text.len()` clamp to the full UTF-16 length; offsets falling inside a
/// multi-byte UTF-8 sequence clamp safely down to the preceding scalar boundary.
pub(crate) fn utf8_byte_to_utf16(text: &str, byte_offset: usize) -> usize {
    let target = byte_offset.min(text.len());
    let mut utf16 = 0;
    for (byte_idx, ch) in text.char_indices() {
        if byte_idx >= target || byte_idx + ch.len_utf8() > target {
            break;
        }
        utf16 += ch.len_utf16();
    }
    utf16
}

/// Converts a UTF-16 code-unit offset in `text` to a valid UTF-8 byte boundary.
///
/// Offsets beyond the string clamp to `text.len()`; offsets splitting a UTF-16 surrogate pair
/// clamp safely down to the preceding scalar boundary.
pub(crate) fn utf16_to_utf8_byte(text: &str, utf16_offset: usize) -> usize {
    let mut utf16 = 0;
    for (byte_idx, ch) in text.char_indices() {
        if utf16 >= utf16_offset {
            return byte_idx;
        }
        let next = utf16 + ch.len_utf16();
        if next > utf16_offset {
            return byte_idx;
        }
        utf16 = next;
    }
    text.len()
}

fn milliseconds(timestamp: Timestamp) -> f64 {
    timestamp.since_origin().as_secs_f64() * 1000.0
}

fn pointer_kind(kind: PointerKind) -> &'static str {
    match kind {
        PointerKind::Mouse => "mouse",
        PointerKind::Touch => "touch",
        PointerKind::Pen => "pen",
        _ => "unknown",
    }
}

fn nullable<'js>(ctx: &mut S<'js, '_>, value: Option<impl ToValue<'js>>) -> JsResult<Value<'js>> {
    value.to_value(ctx)
}

fn xy_object<'js>(ctx: &mut S<'js, '_>, keys: &EventKeys, x: f32, y: f32) -> JsResult<Object<'js>> {
    let object = engine::Object::new(ctx)?;
    put_key!(ctx, object, keys.x, x)?;
    put_key!(ctx, object, keys.y, y)?;
    Ok(object)
}

#[derive(Clone, Copy, Default)]
struct ControlState {
    prevent_default: bool,
    stop: bool,
    immediate: bool,
    activate_now: bool,
    pointer_capture: Option<bool>,
}

#[derive(Clone, Copy)]
enum Action {
    PreventDefault,
    StopPropagation,
    StopImmediatePropagation,
    ActivateNow,
    PointerCapture(bool),
}

struct ActiveDispatch {
    id: u64,
    kind: EventKind,
    state: ControlState,
    owner: Weak<UiBridge>,
}

impl ActiveDispatch {
    fn apply(&mut self, action: Action) -> Result<(), &'static str> {
        let state = &mut self.state;
        match action {
            Action::PreventDefault => state.prevent_default = true,
            Action::StopPropagation => state.stop = true,
            Action::StopImmediatePropagation => state.immediate = true,
            Action::ActivateNow => {
                if self.kind != EventKind::PointerDown {
                    return Err("activateNow is only valid during a native pointerdown event");
                }
                state.activate_now = true;
            }
            Action::PointerCapture(capture) => {
                if (capture && self.kind != EventKind::PointerDown)
                    || !matches!(
                        self.kind,
                        EventKind::PointerDown
                            | EventKind::PointerMove
                            | EventKind::PointerUp
                            | EventKind::PointerCancel
                    )
                {
                    return Err(
                        "capturePointer requires pointerdown; releasePointer requires a pointer event",
                    );
                }
                state.pointer_capture = Some(capture);
            }
        }
        Ok(())
    }
}

// Object literals define own properties even if guest code installed prototype setters.
// Only the private factory sees the native dispatcher; extracted methods close over the ID.
const EVENT_FACTORY: &str = r#"
(dispatch, id, pointer) => {
    const preventDefault = () => dispatch(id, 0);
    const stopPropagation = () => dispatch(id, 1);
    const stopImmediatePropagation = () => dispatch(id, 2);
    if (!pointer) return { preventDefault, stopPropagation, stopImmediatePropagation };
    return {
        activateNow: () => dispatch(id, 3),
        capturePointer: () => dispatch(id, 4),
        releasePointer: () => dispatch(id, 5),
        preventDefault, stopPropagation, stopImmediatePropagation
    };
}
"#;

struct EventControls {
    factory: Global<engine::Function>,
    dispatch: Global<engine::Function>,
    next: Cell<u64>,
    active: RefCell<Option<ActiveDispatch>>,
}

impl EventControls {
    fn get(s: &mut S<'_, '_>) -> JsResult<Rc<Self>> {
        if let Some(controls) = s.get_slot::<Rc<Self>>() {
            return Ok(Rc::clone(controls));
        }
        let factory = Function::try_from(s.eval(EVENT_FACTORY, "<event controls>")?)
            .map_err(|_| throw_type_error(s, "invalid native event factory"))?;
        let dispatch = new_closure(s, |s, args, _| {
            let id = js::as_number(args.get(0)).expect("private dispatch ID") as u64;
            let action = match js::as_number(args.get(1)) {
                Some(0.0) => Action::PreventDefault,
                Some(1.0) => Action::StopPropagation,
                Some(2.0) => Action::StopImmediatePropagation,
                Some(3.0) => Action::ActivateNow,
                Some(4.0) => Action::PointerCapture(true),
                Some(5.0) => Action::PointerCapture(false),
                _ => unreachable!("private event action"),
            };
            event_control(s, id, action);
        })?;
        let controls = Rc::new(Self {
            factory: Global::new(s, factory),
            dispatch: Global::new(s, dispatch),
            next: Cell::new(1),
            active: RefCell::default(),
        });
        set_tracked_slot(s, Rc::clone(&controls))?;
        Ok(controls)
    }
}

fn event_control(s: &mut S<'_, '_>, id: u64, action: Action) {
    let mut owner = None;
    let panicked = js::callback_boundary(s, |s| {
        let controls = s.get_slot::<Rc<EventControls>>().expect("event controls");
        let outcome = controls
            .active
            .borrow_mut()
            .as_mut()
            .filter(|active| active.id == id)
            .map(|active| {
                owner = active.owner.upgrade();
                active.apply(action)
            });
        if let Some(outcome) = outcome {
            if let Some(owner) = &owner {
                owner.record_bridge_call();
            }
            if let Err(message) = outcome {
                throw_type_error(s, message);
            }
        } else {
            let message = if matches!(action, Action::PointerCapture(_)) {
                "expired-dispatch: pointer capture is only valid during its synchronous handler"
            } else {
                "expired-dispatch: native event cancellation is only valid during its synchronous handler"
            };
            throw_reference_error(s, message);
        }
    });
    if panicked && let Some(owner) = owner {
        // Event controls do not enter the registry; the turn checks every member for faults.
        owner.panicked.set(true);
        js::catch_cleanup(|| drop(owner));
    }
}

/// Restore the enclosing dispatch on every exit, including a throw or unwind.
pub(crate) struct DispatchControl {
    controls: Rc<EventControls>,
    previous: Option<ActiveDispatch>,
}

impl Drop for DispatchControl {
    fn drop(&mut self) {
        self.controls.active.replace(self.previous.take());
    }
}

impl DispatchControl {
    fn begin<'s>(
        s: &mut S<'s, '_>,
        owner: &Weak<UiBridge>,
        kind: EventKind,
        pointer: bool,
    ) -> JsResult<(Object<'s>, Self)> {
        let controls = EventControls::get(s)?;
        let id = controls.next.get();
        if id >= 1 << 53 {
            return Err(throw_range_error(
                s,
                "native dispatch identifiers exhausted",
            ));
        }
        controls.next.set(id + 1);
        let factory = L::new(s, &controls.factory);
        let args = [
            L::new(s, &controls.dispatch).into(),
            (id as f64).to_value(s)?,
            pointer.to_value(s)?,
        ];
        let object = Object::try_from(js::call(s, factory, &args)?)
            .map_err(|_| throw_type_error(s, "invalid native event object"))?;
        let previous = controls.active.replace(Some(ActiveDispatch {
            id,
            kind,
            state: ControlState::default(),
            owner: owner.clone(),
        }));
        Ok((object, Self { controls, previous }))
    }

    pub(crate) fn expire_and_apply(self, event: &mut EventCx<'_>) {
        let state = self
            .controls
            .active
            .borrow()
            .as_ref()
            .expect("live dispatch")
            .state;
        // Revoke authority before touching native dispatch.
        drop(self);
        if state.prevent_default {
            event.prevent_default();
        }
        if state.immediate {
            event.stop_immediate_propagation();
        } else if state.stop {
            event.stop_propagation();
        }
        match state.pointer_capture {
            Some(true) => event.capture_pointer(),
            Some(false) => event.release_pointer(),
            None => {}
        }
        if state.activate_now {
            event.activate_now();
        }
    }
}
