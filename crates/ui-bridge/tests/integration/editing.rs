//! Adapter-boundary tests for field/editor editing controls.
use zgui::{
    view::{
        AttrName, DiscardCommands, ElementName, EventControl, EventCx, NodeId, UiState, ViewHost,
    },
    vocab::{
        EventKind, Modifiers, Payload, Phase, Role, SemanticFlags, Timestamp, ValueChange,
        ValueEvent,
    },
};

use super::common::{BridgeFixture, registrations};

fn editing(tag: &str) -> (BridgeFixture, NodeId) {
    let mut fx = BridgeFixture::new(61, 100);
    fx.script(&format!(
        "const node = __zgui.createElement('{tag}'); __zgui.insertNode(root, node, null); 'mounted'"
    ));
    let node = fx.child(0);
    (fx, node)
}

fn attach_internal_text(fx: &BridgeFixture, node: NodeId) -> NodeId {
    let span = fx.dom.create_element(ElementName::new("text"));
    let text = fx.dom.create_text("native-owned content");
    fx.dom.insert(node, span, None);
    fx.dom.insert(span, text, None);
    text
}

#[test]
fn defaults_values_and_validation_enforce_editable_boundaries() {
    for tag in ["field", "editor"] {
        let (mut fx, node) = editing(tag);
        fx.script("__zgui.setProperty(node, 'defaultValue', 'initial'); __zgui.setProperty(node, 'defaultValue', 'later'); 'default'");
        assert_eq!(fx.host.value(node).as_deref(), Some("initial"));
        fx.script("__zgui.setProperty(node, 'value', 'é🙂'); __zgui.setProperty(node, 'defaultValue', 'fallback'); 'controlled'");
        assert_eq!(fx.host.value(node).as_deref(), Some("é🙂"));
        for empty in ["null", "undefined"] {
            fx.script(&format!("__zgui.setProperty(node, 'value', {empty}); __zgui.setProperty(node, 'defaultValue', 'revive'); 'clear'"));
            assert_eq!(fx.host.value(node).as_deref(), Some(""));
        }
        assert!(fx.backend.children(node).is_empty());

        let (mut explicit, n2) = editing(tag);
        explicit.script("__zgui.setProperty(node, 'value', 'explicit'); __zgui.setProperty(node, 'defaultValue', 'default'); 'ok'");
        assert_eq!(explicit.host.value(n2).as_deref(), Some("explicit"));

        let (mut cleared, n3) = editing(tag);
        cleared.script("__zgui.setProperty(node, 'value', undefined); __zgui.setProperty(node, 'defaultValue', 'default'); 'ok'");
        assert_eq!(cleared.host.value(n3).as_deref(), Some(""));
    }

    // Non-editable nodes & invalid types rejected without mutating host state.
    let (mut fx, node) = editing("field");
    fx.script(r#"
        const ordinary = __zgui.createElement('control');
        const text = __zgui.createTextNode('x');
        for (const target of [root, ordinary, text]) {
            for (const [name, value] of [['value', 'bad'], ['defaultValue', 'bad'], ['readOnly', true], ['placeholder', 'bad']]) {
                let ok = false;
                try { __zgui.setProperty(target, name, value); }
                catch (e) { ok = e instanceof TypeError && e.message.includes('require a field or editor'); }
                if (!ok) throw Error(`accepted ${name} on noneditable`);
            }
        }
        for (const [name, value] of [['value', 1], ['defaultValue', {}], ['readOnly', 'false']]) {
            let ok = false;
            try { __zgui.setProperty(node, name, value); } catch (e) { ok = e instanceof TypeError; }
            if (!ok) throw Error(`accepted invalid ${name}`);
        }
        'rejected'
    "#);
    assert_eq!(fx.host.value(node), None);
    assert!(!fx.backend.ui_state(node).contains(UiState::READ_ONLY));
}

#[test]
fn editor_owned_descendants_stay_opaque_retarget_events_and_reclaim_on_remove() {
    for tag in ["field", "editor"] {
        let (mut fx, node) = editing(tag);
        let internal = attach_internal_text(&fx, node);
        fx.script(r#"
            const authored = __zgui.createTextNode('authored');
            const element = __zgui.createElement('box');
            __zgui.insertNode(root, authored, null);
            __zgui.insertNode(root, element, null);
            for (const child of [authored, element]) {
                let ok = false;
                try { __zgui.insertNode(node, child, null); }
                catch (e) { ok = e.message.includes('cannot contain reconciled children'); }
                if (!ok || __zgui.getParentNode(child) !== root) throw Error('child moved into editable');
            }
            if (__zgui.getFirstChild(node) != null || __zgui.isTextNode(node)) throw Error('internals exposed');
            __zgui.removeNode(root, node);
            __zgui.insertNode(root, node, element);
            globalThis.received = [];
            __zgui.setProperty(node, 'onInput', e => {
                if (e.target !== node || e.currentTarget !== node) throw Error('control retarget');
                received.push(e);
            });
            __zgui.setProperty(root, 'onChange', e => {
                if (e.target !== node || e.currentTarget !== root) throw Error('ancestor retarget');
                received.push(e);
            });
            'moved'
        "#);
        let wrappers_before = fx.bridge.wrapper_count();
        for (kind, current, phase, change) in [
            (EventKind::Input, node, Phase::Target, ValueChange::Input),
            (
                EventKind::Change,
                fx.root,
                Phase::Bubble,
                ValueChange::Committed,
            ),
        ] {
            let listener = registrations(&fx.backend, current)
                .into_iter()
                .find(|l| l.kind == kind)
                .unwrap();
            let payload = Payload::Value(ValueEvent {
                value: "é🙂".into(),
                selection: 2..6,
                kind: change,
            });
            let control = EventControl::new();
            let mut sink = DiscardCommands;
            let mut event = EventCx::new(
                kind,
                internal,
                current,
                phase,
                Modifiers::NONE,
                Timestamp::ORIGIN,
                &payload,
                &control,
                &mut sink,
            );
            fx.backend.handler(listener.id).unwrap()(&mut event);
            fx.flush();
        }
        assert_eq!(fx.bridge.wrapper_count(), wrappers_before);
        fx.script(r#"
            if (received.length !== 2 || received[0].value !== 'é🙂' || received[0].selection.start !== 1 || received[0].selection.end !== 3)
                throw Error('UTF-16 retargeted snapshot mismatch');
            __zgui.removeNode(root, node);
            'removed'
        "#);
        assert!(fx.dom.is_live(internal));
        fx.backend.end_frame();
        assert!(!fx.dom.is_live(node) && !fx.dom.is_live(internal));
        fx.bridge.dispose();
    }
}

#[test]
fn readonly_placeholder_and_secure_preserve_semantics_and_boundaries() {
    for (tag, role, native_role) in [
        ("field", "textInput", Role::TextInput),
        ("editor", "multilineTextInput", Role::MultilineTextInput),
    ] {
        let (mut fx, node) = editing(tag);
        fx.dom.set_ui_state(node, UiState::HOVER, true);
        fx.script(&format!("__zgui.setProperty(node, 'role', '{role}'); __zgui.setProperty(node, 'ariaLabel', 'Draft'); __zgui.setProperty(node, 'disabled', true); __zgui.setProperty(node, 'readOnly', true); __zgui.setProperty(node, 'placeholder', 'Search…'); 'set'"));
        assert!(
            fx.backend
                .ui_state(node)
                .contains(UiState::READ_ONLY | UiState::DISABLED | UiState::HOVER)
        );
        let sem = fx.backend.semantics(node).unwrap();
        assert_eq!(
            (sem.role, sem.label.as_deref(), sem.placeholder.as_deref()),
            (native_role, Some("Draft"), Some("Search…"))
        );
        assert!(
            sem.flags
                .contains(SemanticFlags::READ_ONLY | SemanticFlags::DISABLED)
        );
        for empty in ["false", "null", "undefined"] {
            fx.script(&format!("__zgui.setProperty(node, 'readOnly', true); __zgui.setProperty(node, 'readOnly', {empty}); 'clear'"));
            assert!(!fx.backend.ui_state(node).contains(UiState::READ_ONLY));
            assert!(
                fx.backend
                    .ui_state(node)
                    .contains(UiState::DISABLED | UiState::HOVER)
            );
        }
        fx.script("__zgui.setProperty(node, 'disabled', false); __zgui.setProperty(node, 'role', null); __zgui.setProperty(node, 'ariaLabel', null); __zgui.setProperty(node, 'placeholder', undefined); 'cleared'");
        assert_eq!(fx.backend.semantics(node), None);
    }

    // `secure` works in either write order on field and rejects editor/control/non-boolean.
    for script in [
        "__zgui.setProperty(node, 'secure', true); __zgui.setProperty(node, 'defaultValue', 'synthetic'); 'a'",
        "__zgui.setProperty(node, 'defaultValue', 'synthetic'); __zgui.setProperty(node, 'secure', true); 'b'",
    ] {
        let (mut fx, node) = editing("field");
        fx.script(script);
        assert_eq!(
            fx.backend
                .attribute(node, AttrName::new("secure"))
                .as_deref(),
            Some("")
        );
        assert_eq!(fx.host.value(node).as_deref(), Some("synthetic"));
        fx.script("__zgui.setProperty(node, 'secure', null); __zgui.setProperty(node, 'secure', false); for (const bad of ['yes', 1]) { let ok=false; try{__zgui.setProperty(node,'secure',bad);}catch(e){ok=e instanceof TypeError;} if(!ok) throw Error('bad'); } 'ok'");
        assert_eq!(fx.backend.attribute(node, AttrName::new("secure")), None);
    }
    for tag in ["editor", "control"] {
        let (mut fx, _) = editing(tag);
        fx.script("for (const v of [true, null]) { let ok=false; try{__zgui.setProperty(node,'secure',v);}catch(e){ok=e instanceof TypeError && e.message.includes('secure requires a field');} if(!ok) throw Error('accepted'); } 'ok'");
    }
}

#[test]
fn selection_api_converts_utf16_and_utf8_and_clamps_surrogates() {
    for tag in ["field", "editor"] {
        let (mut fx, node) = editing(tag);
        fx.script(r#"
            if (__zgui.getSelection(node) !== null) throw Error('expected null');
            __zgui.setProperty(node, 'value', 'A中🙂B');
            __zgui.setSelection(node, 1, 4);
            const sel = __zgui.getSelection(node);
            if (!sel || sel.start !== 1 || sel.end !== 4 || 'A中🙂B'.slice(sel.start, sel.end) !== '中🙂') throw Error('roundtrip');
            'selected'
        "#);
        assert_eq!(fx.host.selection(node), Some(1..8));

        fx.script(r#"
            __zgui.setSelection(node, 3);
            const clamped = __zgui.getSelection(node);
            if (!clamped || clamped.start !== 2 || clamped.end !== 2) throw Error('surrogate clamp');
            __zgui.selectAll(node);
            const all = __zgui.getSelection(node);
            if (!all || all.start !== 0 || all.end !== 5) throw Error('selectAll');
            const box = __zgui.createElement('box');
            __zgui.insertNode(root, box, null);
            for (const fn of [() => __zgui.getSelection(box), () => __zgui.setSelection(box, 0, 1), () => __zgui.selectAll(box), () => __zgui.setSelection(node, NaN, 1), () => __zgui.setSelection(node, 0, Infinity)]) {
                let threw = false;
                try { fn(); } catch { threw = true; }
                if (!threw) throw Error('expected throw');
            }
            'ok'
        "#);
        assert_eq!(fx.host.selection(node), Some(0..usize::MAX));
    }
}
