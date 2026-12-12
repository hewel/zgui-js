use std::{cell::Cell, rc::Rc};

use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use zgui::{
    view::{DomHandle, EventCx, ListenerId, NodeId},
    vocab::{
        EventKind, FocusCause, Key, KeyLocation, ListenerOptions, Payload, Phase, PhysicalKey,
        PinchPhase, PointerButton, PointerKind, ScrollDelta, ScrollPhase, ValueChange,
    },
};

use super::{Port, Result, uint};
use crate::{
    GrantScopeGuard,
    events::{parse_event_property, utf8_byte_to_utf16},
    registry::Handle,
};

pub(super) type Listeners = FxHashMap<(u32, EventKind, bool), Registration>;

pub(super) struct Registration {
    dom: DomHandle,
    node: NodeId,
    id: ListenerId,
    active: Rc<Cell<bool>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.active.set(false);
        self.dom.remove_listener(self.node, self.id);
    }
}

impl Port {
    pub(super) fn bind_event(&self, owner: Handle, name: &str, value: &Value) -> Result<()> {
        let (kind, capture) = parse_event_property(name)
            .ok_or_else(|| format!("unsupported Ibex event property {name}"))?;
        let callback = if value.is_null() {
            None
        } else {
            self.creating()?;
            let callback = uint(value)?;
            if callback == 0 {
                return Err("expected a positive callback ID".into());
            }
            Some(callback)
        };
        let (dom, node) = {
            let registry = self.bridge.registry.borrow();
            (registry.dom_handle(), registry.native(owner)?)
        };
        let owner_id = *self
            .nodes
            .borrow()
            .by_handle
            .get(&owner)
            .ok_or("unknown native listener owner")?;
        let key = (owner_id, kind, capture);
        self.listeners.borrow_mut().remove(&key);
        let Some(callback) = callback else {
            return Ok(());
        };
        let bridge = Rc::downgrade(&self.bridge);
        let nodes = Rc::downgrade(&self.nodes);
        let dispatch = Rc::clone(&self.dispatch);
        let active = Rc::new(Cell::new(true));
        let live = Rc::clone(&active);
        let id = dom.add_listener(
            node,
            kind,
            ListenerOptions {
                capture,
                ..ListenerOptions::DEFAULT
            },
            Rc::new(move |event| {
                let (Some(bridge), Some(nodes)) = (bridge.upgrade(), nodes.upgrade()) else {
                    return;
                };
                if !live.get() || bridge.is_disposed() || bridge.stopping.get() {
                    return;
                }
                let (target, current, document) = {
                    let registry = bridge.registry.borrow();
                    let nodes = nodes.borrow();
                    let id = |native| {
                        registry
                            .event_handle(native)
                            .and_then(|handle| nodes.by_handle.get(&handle).copied())
                    };
                    let (Some(target), Some(current)) = (id(event.target), id(event.current))
                    else {
                        return;
                    };
                    (target, current, registry.root().document())
                };
                let Some(payload) = snapshot(event, target, current) else {
                    event.prevent_default();
                    event.stop_immediate_propagation();
                    return;
                };
                let is_gesture = matches!(
                    kind,
                    EventKind::Click
                        | EventKind::PointerDown
                        | EventKind::PointerUp
                        | EventKind::KeyDown
                        | EventKind::KeyUp
                        | EventKind::ContextMenu
                );
                let _gesture = is_gesture.then(|| bridge.enter_user_gesture());
                let _grant = GrantScopeGuard::enter(
                    &bridge,
                    event
                        .gesture_grant()
                        .cloned()
                        .map(|grant| (document, grant)),
                );
                // The dispatcher records interpreter exceptions on the owning session. Never let
                // native default activation proceed on the strength of a failed event entry.
                let Ok(flags) = dispatch(callback, payload) else {
                    event.prevent_default();
                    event.stop_immediate_propagation();
                    return;
                };
                let (Some(prevent), Some(stop), Some(immediate)) = (
                    flags["preventDefault"].as_bool(),
                    flags["stopPropagation"].as_bool(),
                    flags["stopImmediatePropagation"].as_bool(),
                ) else {
                    event.prevent_default();
                    event.stop_immediate_propagation();
                    return;
                };
                if prevent {
                    event.prevent_default();
                }
                if immediate {
                    event.stop_immediate_propagation();
                } else if stop {
                    event.stop_propagation();
                }
            }),
        );
        self.listeners.borrow_mut().insert(
            key,
            Registration {
                dom,
                node,
                id,
                active,
            },
        );
        Ok(())
    }
}

fn pointer_kind(kind: PointerKind) -> &'static str {
    match kind {
        PointerKind::Mouse => "mouse",
        PointerKind::Touch => "touch",
        PointerKind::Pen => "pen",
        _ => "unknown",
    }
}

fn snapshot(event: &EventCx<'_>, target: u32, current: u32) -> Option<Value> {
    let mut data = match event.payload() {
        Payload::Pointer(p) => {
            let button = p.button.map(|b| match b {
                PointerButton::Primary => "primary",
                PointerButton::Secondary => "secondary",
                PointerButton::Middle => "middle",
                PointerButton::Back => "back",
                PointerButton::Forward => "forward",
                PointerButton::Other(_) => "other",
                _ => "unknown",
            });
            let coalesced: Vec<_> = event.coalesced().iter().map(|p| json!({"position": {"x": p.position.x.0, "y": p.position.y.0}, "pressure": p.pressure, "timestamp": p.timestamp.since_origin().as_secs_f64() * 1000.0})).collect();
            let mut data = json!({"position": {"x": p.position.x.0,"y": p.position.y.0}, "pointerId": p.id.raw().to_string(), "pointerKind": pointer_kind(p.kind), "primary": p.primary, "pressure": p.pressure, "button": button, "coalesced": coalesced});
            if let Some(PointerButton::Other(index)) = p.button {
                data["buttonIndex"] = index.into();
            }
            data
        }
        Payload::Key(k) => json!({
            "key": k.key.as_str(), "keyWithoutModifiers": k.key_without_modifiers.as_str(),
            "character": match &k.key { Key::Character(text) => Some(text.as_str()), _ => None },
            "deadKey": match &k.key { Key::Dead(accent) => *accent, _ => None },
            "code": k.physical.code().map(|code| code.as_str()),
            "physicalCode": match k.physical { PhysicalKey::Unidentified(code) => Some(code), _ => None },
            "location": match k.location { KeyLocation::Standard => "standard", KeyLocation::Left => "left", KeyLocation::Right => "right", KeyLocation::Numpad => "numpad", _ => "unknown" },
            "repeat": k.repeat, "isComposing": event.is_composing()
        }),
        Payload::Focus(f) => {
            json!({"cause": match f.cause { FocusCause::Pointer => "pointer", FocusCause::Keyboard => "keyboard", FocusCause::Programmatic => "programmatic", FocusCause::Window => "window", _ => "unknown" }})
        }
        Payload::Value(v) => {
            json!({"value": v.value.as_str(), "selection": {"start": utf8_byte_to_utf16(&v.value, v.selection.start), "end": utf8_byte_to_utf16(&v.value, v.selection.end)}, "valueChange": match v.kind { ValueChange::Input => "input", ValueChange::Committed => "committed", _ => "unknown" }})
        }
        Payload::Animation(a) => {
            json!({"animationName": a.name.as_str(), "elapsedTime": a.elapsed.as_secs_f64(), "pseudoElement": a.pseudo.map(|p| format!("::{}", p.label())).unwrap_or_default()})
        }
        Payload::Transition(t) => {
            json!({"propertyName": t.property.as_str(), "elapsedTime": t.elapsed.as_secs_f64(), "pseudoElement": t.pseudo.map(|p| format!("::{}", p.label())).unwrap_or_default()})
        }
        Payload::Wheel(w) => {
            let delta = match w.delta {
                ScrollDelta::Pixels(size) => {
                    json!({"x": size.width.0, "y": size.height.0, "unit": "pixels"})
                }
                ScrollDelta::Lines { x, y } => json!({"x": x, "y": y, "unit": "lines"}),
                _ => return None,
            };
            json!({"delta": delta, "scrollPhase": match w.phase { ScrollPhase::Discrete => "discrete", ScrollPhase::Started => "started", ScrollPhase::Moved => "moved", ScrollPhase::Ended => "ended", ScrollPhase::Momentum => "momentum", _ => "unknown" }, "position": {"x": w.position.x.0, "y": w.position.y.0}, "pointerId": w.id.raw().to_string(), "pointerKind": pointer_kind(w.kind)})
        }
        Payload::Pinch(p) => {
            json!({"gesturePhase": match p.phase { PinchPhase::Begin => "begin", PinchPhase::Update => "update", PinchPhase::End => "end", PinchPhase::Cancel => "cancel", _ => "unknown" }, "position": {"x": p.position.x.0, "y": p.position.y.0}, "scale": p.scale})
        }
        _ => return None,
    };
    data["type"] = event.kind.web_name().into();
    data["timestamp"] = (event.timestamp.since_origin().as_secs_f64() * 1000.0).into();
    data["phase"] = match event.phase {
        Phase::Capture => "capture",
        Phase::Target => "target",
        Phase::Bubble => "bubble",
        _ => "unknown",
    }
    .into();
    data["target"] = target.into();
    data["currentTarget"] = current.into();
    let m = event.modifiers;
    let locks = event.lock_keys();
    data["modifiers"] = json!({"shift": m.shift(), "control": m.control(), "alt": m.alt(), "meta": m.meta(), "capsLock": locks.caps_lock(), "numLock": locks.num_lock()});
    Some(data)
}
