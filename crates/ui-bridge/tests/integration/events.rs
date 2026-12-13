//! Integration tests crossing the public [`UiBridge`] and [`HostPort`] interface
//! with real `DocumentDom` registrations and `EventCx` controls.
use std::{cell::RefCell, rc::Rc, time::Duration};

use ui_bridge::{MAX_QUEUED_NOTIFICATIONS, QueueOverflow};
use zgui::{
    geom::{CssPx, Point, Size},
    view::{DiscardCommands, EventControl, EventCx, EventSink, Ident, NodeId},
    vocab::{
        AnimationEvent, AnimationPhase, DefaultAction, EventKind, FocusCause, FocusEvent, Key,
        KeyCode, KeyEvent, KeyLocation, Modifiers, NamedKey, Payload, Phase, PhysicalKey,
        PinchEvent, PinchPhase, PointerButton, PointerEvent, PointerId, PointerKind, Propagation,
        Pseudo, ScrollDelta, ScrollPhase, Timestamp, TransitionEvent, TransitionPhase, ValueChange,
        ValueEvent, WheelEvent,
    },
};

use super::common::{SyncFixture, registrations};

struct EventSpec {
    node: NodeId,
    kind: EventKind,
    phase: Phase,
    modifiers: Modifiers,
    timestamp: Timestamp,
    payload: Payload,
    expected: (DefaultAction, Propagation),
}

fn fire_event(
    fx: &SyncFixture,
    node: NodeId,
    target: NodeId,
    kind: EventKind,
    phase: Phase,
    payload: &Payload,
) -> (DefaultAction, Propagation) {
    fire_event_full(
        fx,
        node,
        target,
        kind,
        phase,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        payload,
    )
}

#[allow(clippy::too_many_arguments)]
fn fire_event_full(
    fx: &SyncFixture,
    node: NodeId,
    target: NodeId,
    kind: EventKind,
    phase: Phase,
    modifiers: Modifiers,
    timestamp: Timestamp,
    payload: &Payload,
) -> (DefaultAction, Propagation) {
    let reg = registrations(&fx.backend, node)
        .into_iter()
        .find(|r| r.kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?} listener on node"));
    let control = EventControl::new();
    let mut sink = DiscardCommands;
    let mut cx = EventCx::<zgui::view::events::AnyEvent>::new(
        kind, target, node, phase, modifiers, timestamp, payload, &control, &mut sink,
    );
    fx.backend.handler(reg.id).unwrap()(&mut cx);
    (control.default_action(), control.propagation())
}

#[test]
fn listener_replacement_clearing_capture_and_disposal_manage_native_handlers() {
    let h = SyncFixture::synchronous(1, 100);
    h.script("globalThis.calls = []; __zgui.setProperty(root, 'onClick', () => calls.push('first')); 'armed'");
    let first_reg = registrations(&h.backend, h.mount)[0];
    let first_handler = h.backend.handler(first_reg.id).unwrap();

    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    let control = EventControl::new();
    let mut sink = DiscardCommands;
    let mut event = EventCx::new(
        EventKind::Click,
        h.mount,
        h.mount,
        Phase::Target,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        &payload,
        &control,
        &mut sink,
    );
    first_handler(&mut event);
    assert_eq!(h.eval("calls.join(',')"), "first");

    h.script(
        r#"
        __zgui.setPropertyId(root, 40, () => calls.push('second'));
        for (const bad of [{ handleEvent() {} }, [() => {}, { once: true }], true, 42]) {
            let ok = false; try { __zgui.setProperty(root, 'onClick', bad); } catch { ok = true; }
            if (!ok) throw Error('invalid listener accepted');
        }
        for (const name of ['onClickOnce', 'onClickPassive', 'on:click', 'onClickCaptureCapture']) {
            let ok = false; try { __zgui.setProperty(root, name, () => {}); } catch { ok = true; }
            if (!ok) throw Error('invalid event name accepted: ' + name);
        }
        'replaced'
    "#,
    );
    assert_eq!(
        (h.bridge.callback_count(), h.backend.handler_count()),
        (1, 1)
    );
    assert!(h.backend.handler(first_reg.id).is_none());

    // Detached handler stays silent; replacement fires.
    first_handler(&mut event);
    assert_eq!(h.eval("calls.join(',')"), "first");
    fire_event(
        &h,
        h.mount,
        h.mount,
        EventKind::Click,
        Phase::Target,
        &payload,
    );
    assert_eq!(h.eval("calls.join(',')"), "first,second");

    // Capture registration across event families, node removal cleanup, and bridge disposal.
    h.script(r#"
        __zgui.setPropertyId(root, 40, null);
        const box = __zgui.createElement('control');
        __zgui.insertNode(root, box, null);
        for (const name of [
            'onClick', 'onPointerDown', 'onPointerMove', 'onPointerEnter', 'onPointerLeave', 'onPointerUp',
            'onPointerCancel', 'onContextMenu', 'onKeyDown', 'onKeyUp', 'onInput', 'onChange', 'onFocus',
            'onBlur', 'onAnimationStart', 'onAnimationIteration', 'onAnimationEnd', 'onAnimationCancel',
            'onTransitionRun', 'onTransitionStart', 'onTransitionEnd', 'onTransitionCancel',
        ]) {
            __zgui.setProperty(root, name + 'Capture', () => {});
        }
        __zgui.setProperty(box, 'onClick', () => {});
        globalThis.box = box;
        'registered'
    "#);
    assert_eq!(
        (h.backend.handler_count(), h.bridge.callback_count()),
        (23, 23)
    );
    h.script("__zgui.removeNode(root, box); 'removed'");
    assert_eq!(
        (h.backend.handler_count(), h.bridge.callback_count()),
        (22, 22)
    );
    h.bridge.dispose();
    assert_eq!(
        (h.backend.handler_count(), h.bridge.callback_count()),
        (0, 0)
    );
    assert!(registrations(&h.backend, h.mount).is_empty());
}

#[test]
fn event_payload_snapshots_preserve_native_fields_and_expire_authority() {
    let h = SyncFixture::synchronous(3, 100);
    h.script(r#"
        const box = __zgui.createElement('control');
        __zgui.insertNode(root, box, null);
        globalThis.box = box;
        globalThis.seen = [];
        for (const [node, prop] of [
            [box, 'onPointerDownCapture'], [root, 'onWheelCapture'], [box, 'onWheel'],
            [root, 'onPinchCapture'], [box, 'onPinch'],
            [root, 'onPointerEnter'], [root, 'onPointerLeave'], [root, 'onContextMenu'],
            [root, 'onKeyDown'], [root, 'onKeyUp'], [root, 'onInput'], [root, 'onChange'],
            [root, 'onFocus'], [root, 'onBlur'],
            [root, 'onAnimationEnd'], [root, 'onTransitionCancel'], [root, 'onAnimationStart'],
        ]) {
            __zgui.setProperty(node, prop, event => {
                seen.push(event);
                if (event.type === 'pointerdown') { event.preventDefault(); event.stopImmediatePropagation(); }
                if (event.type === 'wheel' && event.phase === 'capture') { event.preventDefault(); event.stopPropagation(); }
                if (event.type === 'wheel' && event.phase === 'target') { event.stopImmediatePropagation(); }
                if (event.type === 'pinch' && event.gesturePhase === 'update') { event.preventDefault(); }
                if (event.type === 'contextmenu' || event.type === 'animationend') { event.preventDefault(); }
                if (['pointerenter', 'pointerleave', 'contextmenu'].includes(event.type)) {
                    for (const m of ['capturePointer', 'releasePointer', 'activateNow']) {
                        let ok = false; try { event[m](); } catch (e) { ok = e instanceof TypeError; }
                        if (!ok) throw Error(`${event.type} granted ${m}`);
                    }
                }
            });
        }
        'armed'
    "#);
    let target = h.backend.children(h.mount)[0];

    // Pointer + coalesced samples.
    let pointer = PointerEvent {
        id: PointerId::new(u64::MAX),
        kind: PointerKind::Pen,
        primary: false,
        position: Point::new(CssPx(12.5), CssPx(-4.0)),
        button: Some(PointerButton::Other(12)),
        pressure: Some(0.75),
    };
    let pointer_payload = Payload::Pointer(pointer);
    let samples = [pointer.sample(Timestamp::from_origin(Duration::from_millis(10)))];
    {
        let reg = registrations(&h.backend, target)
            .into_iter()
            .find(|r| r.kind == EventKind::PointerDown)
            .unwrap();
        let control = EventControl::new();
        let mut sink = DiscardCommands;
        let mut cx = EventCx::<zgui::view::events::AnyEvent>::new(
            EventKind::PointerDown,
            target,
            target,
            Phase::Capture,
            Modifiers::CONTROL | Modifiers::SHIFT,
            Timestamp::from_origin(Duration::from_micros(12_500)),
            &pointer_payload,
            &control,
            &mut sink,
        )
        .with_samples(&samples);
        h.backend.handler(reg.id).unwrap()(&mut cx);
        assert_eq!(
            (control.default_action(), control.propagation()),
            (DefaultAction::Prevented, Propagation::StopImmediate)
        );
    }

    // Wheel, pinch, pointer boundaries, key/value/focus, animation/transition table.
    let mut numpad_enter = KeyEvent::named(NamedKey::Enter, KeyCode::Enter.into());
    numpad_enter.location = KeyLocation::Numpad;
    numpad_enter.repeat = true;
    let mut dead_key = KeyEvent::character("x");
    dead_key.key = Key::Dead(Some('´'));
    dead_key.physical = PhysicalKey::Unidentified(123);
    let mouse = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(12.5), CssPx(4.0))));

    let spec = |node, kind, phase, modifiers, timestamp, payload, expected| EventSpec {
        node,
        kind,
        phase,
        modifiers,
        timestamp,
        payload,
        expected,
    };
    let cases = [
        spec(
            h.mount,
            EventKind::Wheel,
            Phase::Capture,
            Modifiers::SHIFT | Modifiers::ALT,
            Timestamp::ORIGIN,
            Payload::Wheel(WheelEvent {
                id: PointerId::new(u64::MAX),
                kind: PointerKind::Touch,
                position: Point::new(CssPx(12.5), CssPx(-4.0)),
                delta: ScrollDelta::Pixels(Size::new(CssPx(-2.5), CssPx(30.0))),
                phase: ScrollPhase::Moved,
            }),
            (DefaultAction::Prevented, Propagation::Stop),
        ),
        spec(
            target,
            EventKind::Wheel,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Wheel(WheelEvent {
                id: PointerId::new(1),
                kind: PointerKind::Mouse,
                position: Point::new(CssPx(1.0), CssPx(2.0)),
                delta: ScrollDelta::Lines { x: 1.5, y: -3.0 },
                phase: ScrollPhase::Discrete,
            }),
            (DefaultAction::Allowed, Propagation::StopImmediate),
        ),
        spec(
            h.mount,
            EventKind::Pinch,
            Phase::Capture,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Pinch(PinchEvent {
                phase: PinchPhase::Begin,
                position: Point::new(CssPx(210.5), CssPx(140.25)),
                scale: 1.0,
            }),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::Pinch,
            Phase::Capture,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Pinch(PinchEvent {
                phase: PinchPhase::Update,
                position: Point::new(CssPx(210.5), CssPx(140.25)),
                scale: 1.35,
            }),
            (DefaultAction::Prevented, Propagation::Continue),
        ),
        spec(
            target,
            EventKind::Pinch,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Pinch(PinchEvent {
                phase: PinchPhase::End,
                position: Point::new(CssPx(210.5), CssPx(140.25)),
                scale: 1.35,
            }),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::PointerEnter,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            mouse.clone(),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::PointerLeave,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            mouse.clone(),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::ContextMenu,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            mouse,
            (DefaultAction::Prevented, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::KeyDown,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Key(numpad_enter),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::KeyUp,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Key(dead_key),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::Input,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Value(ValueEvent {
                value: "é🙂".into(),
                selection: 2..6,
                kind: ValueChange::Input,
            }),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::Change,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Value(ValueEvent::new("done", ValueChange::Committed)),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::FocusIn,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Focus(FocusEvent::new(FocusCause::Keyboard)),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::FocusOut,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Focus(FocusEvent::new(FocusCause::Window)),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::AnimationEnd,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::from_origin(Duration::from_millis(7)),
            Payload::Animation(AnimationEvent {
                name: Ident::new("fade"),
                elapsed: Duration::from_millis(125),
                phase: AnimationPhase::Ended,
                pseudo: Some(Pseudo::Before),
            }),
            (DefaultAction::Prevented, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::TransitionCancel,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Transition(TransitionEvent {
                property: Ident::new("opacity"),
                elapsed: Duration::from_millis(250),
                phase: TransitionPhase::Cancelled,
                pseudo: None,
            }),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
        spec(
            h.mount,
            EventKind::AnimationStart,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            Payload::Animation(AnimationEvent {
                name: Ident::new("pulse"),
                elapsed: Duration::ZERO,
                phase: AnimationPhase::Started,
                pseudo: Some(Pseudo::After),
            }),
            (DefaultAction::Allowed, Propagation::Continue),
        ),
    ];
    for c in &cases {
        let got = fire_event_full(
            &h,
            c.node,
            target,
            c.kind,
            c.phase,
            c.modifiers,
            c.timestamp,
            &c.payload,
        );
        assert_eq!(*h.runner.last_error.borrow(), None, "{:?}", c.kind);
        assert_eq!(got, c.expected, "{:?}", c.kind);
    }

    assert_eq!(h.eval(r#"
        const [ptr, wheelPx, wheelLn, pBegin, pUpd, pEnd, pEnter, pLeave, ctx, kDown, kUp, inp, chg, fIn, fOut, aEnd, tCan, aStart] = seen;
        if (ptr.target !== box || ptr.pointerId !== '18446744073709551615' || ptr.pointerKind !== 'pen' || ptr.button !== 'other' || ptr.buttonIndex !== 12 || ptr.coalesced[0].pressure !== 0.75 || !ptr.modifiers.control) throw Error('pointer');
        if (wheelPx.delta.unit !== 'pixels' || wheelPx.delta.y !== 30 || wheelPx.scrollPhase !== 'moved' || wheelLn.delta.unit !== 'lines' || wheelLn.delta.x !== 1.5) throw Error('wheel');
        if (pBegin.gesturePhase !== 'begin' || pUpd.scale.toFixed(2) !== '1.35' || pEnd.gesturePhase !== 'end') throw Error('pinch');
        if (pEnter.type !== 'pointerenter' || pLeave.type !== 'pointerleave' || ctx.type !== 'contextmenu') throw Error('boundary');
        if (kDown.key !== 'Enter' || kDown.location !== 'numpad' || !kDown.repeat || kUp.deadKey !== '´' || kUp.physicalCode !== 123) throw Error('key');
        if (inp.value !== 'é🙂' || inp.selection.start !== 1 || inp.selection.end !== 3 || chg.valueChange !== 'committed') throw Error('value');
        if (fIn.cause !== 'keyboard' || fOut.cause !== 'window') throw Error('focus');
        if (aEnd.animationName !== 'fade' || aEnd.elapsedTime !== 0.125 || aEnd.pseudoElement !== '::before' || aEnd.timestamp !== 7) throw Error('animEnd');
        if (tCan.propertyName !== 'opacity' || tCan.elapsedTime !== 0.25 || tCan.pseudoElement !== '' || aStart.pseudoElement !== '::after') throw Error('anim/trans');
        // Retained event snapshots stay readable, while cancellation methods expire.
        for (const ev of [ptr, wheelPx, ctx, aEnd]) {
            for (const m of ['preventDefault', 'stopPropagation', 'stopImmediatePropagation']) {
                let expired = false;
                try { ev[m](); } catch (e) { expired = e instanceof ReferenceError && e.message.includes('expired-dispatch'); }
                if (!expired) throw Error(`${ev.type}.${m} retained authority`);
            }
        }
        'verified'
    "#), "verified");

    // Keyboard character category vs named/dead/other/unidentified distinction.
    let q = SyncFixture::queued(12, 100);
    q.script(
        "globalThis.chars = []; __zgui.setProperty(root, 'onKeyDown', e => chars.push(e)); 'armed'",
    );
    for key in [
        Key::character("é"),
        Key::character("e\u{301}"),
        Key::character("𐐷"),
        Key::character("Enter"),
        Key::character(" "),
        Key::Named(NamedKey::Enter),
        Key::Named(NamedKey::Space),
        Key::Dead(Some('´')),
        Key::Other("x".into()),
        Key::Unidentified,
    ] {
        let mut ke = KeyEvent::character("unused");
        ke.key_without_modifiers = key.clone();
        ke.key = key;
        fire_event(
            &q,
            q.mount,
            q.mount,
            EventKind::KeyDown,
            Phase::Bubble,
            &Payload::Key(ke),
        );
    }
    assert_eq!(q.flush_all(), 10);
    assert_eq!(q.eval(r#"
        const exp = ['é', 'e\u0301', '𐐷', 'Enter', ' ', null, null, null, null, null];
        for (let i = 0; i < exp.length; i++) {
            if (chars[i].character !== exp[i]) throw Error('char ' + i);
            let ok = false; try { chars[i].preventDefault(); } catch (e) { ok = e instanceof ReferenceError; }
            if (!ok) throw Error('queued authority survived');
        }
        if (chars[3].key !== chars[5].key || chars[4].key !== chars[6].key) throw Error('identical key strings');
        'verified'
    "#), "verified");
}

#[derive(Default)]
struct ActionRecorder {
    synth: Rc<RefCell<Vec<(NodeId, EventKind)>>>,
    capture: Rc<RefCell<Vec<(NodeId, bool)>>>,
}
impl EventSink for ActionRecorder {
    fn capture_pointer(&mut self, node: NodeId) {
        self.capture.borrow_mut().push((node, true));
    }
    fn release_pointer(&mut self, node: NodeId) {
        self.capture.borrow_mut().push((node, false));
    }
    fn request_focus(&mut self, _node: NodeId) {}
    fn synthesize(&mut self, node: NodeId, event: EventKind) {
        self.synth.borrow_mut().push((node, event));
    }
}

#[test]
fn synchronous_action_methods_apply_once_and_reject_wrong_kinds_or_expiry() {
    let h = SyncFixture::synchronous(8, 100);
    h.script(r#"
        const child = __zgui.createElement('control');
        __zgui.insertNode(root, child, null);
        globalThis.seen = [];
        __zgui.setProperty(root, 'onPointerDown', e => {
            seen.push(e);
            const { activateNow, capturePointer } = e;
            activateNow(); activateNow(); capturePointer(); capturePointer();
        });
        __zgui.setProperty(root, 'onPointerMove', e => {
            e.releasePointer();
            // An extracted method from an earlier event cannot act on this live event.
            const { preventDefault } = seen[0];
            let expired = false;
            try { preventDefault(); } catch (err) {
                expired = err instanceof ReferenceError && err.message.includes('expired-dispatch');
            }
            if (!expired) throw Error('old event retained authority');
            let ok = false; try { e.capturePointer(); } catch (err) { ok = err instanceof TypeError; }
            if (!ok) throw Error('capturePointer accepted move');
        });
        __zgui.setProperty(root, 'onPointerUp', e => {
            let ok = false; try { e.activateNow(); } catch (err) { ok = err instanceof TypeError; }
            if (!ok) throw Error('activateNow accepted pointerup');
        });
        __zgui.setProperty(root, 'onClick', e => {
            for (const m of ['capturePointer', 'releasePointer']) {
                let ok = false; try { e[m](); } catch (err) { ok = err instanceof TypeError; }
                if (!ok) throw Error(m + ' accepted click');
            }
        });
        'armed'
    "#);
    let child = h.backend.children(h.mount)[0];
    let regs = registrations(&h.backend, h.mount);
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    let synth = Rc::new(RefCell::new(Vec::new()));
    let capture = Rc::new(RefCell::new(Vec::new()));

    for (kind, expect_claimed) in [
        (EventKind::PointerDown, true),
        (EventKind::PointerMove, false),
        (EventKind::PointerUp, false),
        (EventKind::Click, false),
    ] {
        let control = EventControl::new();
        let mut sink = ActionRecorder {
            synth: synth.clone(),
            capture: capture.clone(),
        };
        let mut cx = EventCx::new(
            kind,
            child,
            h.mount,
            Phase::Bubble,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            &payload,
            &control,
            &mut sink,
        );
        h.backend
            .handler(regs.iter().find(|r| r.kind == kind).unwrap().id)
            .unwrap()(&mut cx);
        assert_eq!(control.activation_claimed(), expect_claimed, "{kind:?}");
        assert_eq!(control.default_action(), DefaultAction::Allowed, "{kind:?}");
        assert!(h.runner.last_error.borrow().is_none(), "{kind:?}");
    }
    assert_eq!(*synth.borrow(), vec![(h.mount, EventKind::Click)]);
    assert_eq!(*capture.borrow(), vec![(h.mount, true), (h.mount, false)]);
    h.runner
        .engine
        .borrow_mut()
        .collect_memory_usage_bytes()
        .expect("engine is idle");
    assert_eq!(h.eval(r#"
        for (const m of ['activateNow', 'capturePointer', 'releasePointer']) {
            let ok = false;
            const method = seen[0][m];
            try { method(); } catch (e) { ok = e instanceof ReferenceError && e.message.includes('expired-dispatch'); }
            if (!ok) throw Error(m + ' retained authority');
        }
        'verified'
    "#), "verified");
}

#[test]
fn retained_pointer_events_do_not_grow_native_callback_high_water() {
    let h = SyncFixture::synchronous(8, 100);
    h.script(
        r#"
        globalThis.retained = [];
        __zgui.setProperty(root, 'onPointerDown', e => {
            retained.push(e);
            const { activateNow, capturePointer, releasePointer, preventDefault,
                    stopPropagation, stopImmediatePropagation } = e;
            activateNow(); capturePointer(); releasePointer();
            preventDefault(); stopPropagation(); stopImmediatePropagation();
        });
        'armed'
    "#,
    );
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    let dispatch = || {
        let result = fire_event(
            &h,
            h.mount,
            h.mount,
            EventKind::PointerDown,
            Phase::Target,
            &payload,
        );
        assert_eq!(
            result,
            (DefaultAction::Prevented, Propagation::StopImmediate)
        );
    };
    dispatch();
    let warm = h.runner.engine.borrow().callback_metrics().high_water;
    for _ in 1..500 {
        dispatch();
    }
    assert_eq!(h.runner.engine.borrow().callback_metrics().high_water, warm);
}

#[test]
fn event_control_callbacks_increment_bridge_calls() {
    let h = SyncFixture::synchronous(8, 100);
    h.script(
        r#"
        const child = __zgui.createElement('control');
        __zgui.insertNode(root, child, null);
        __zgui.setProperty(root, 'onPointerDown', e => {
            e.preventDefault();
            e.stopPropagation();
            e.stopImmediatePropagation();
            e.activateNow();
            e.capturePointer();
            e.releasePointer();
        });
        'armed'
    "#,
    );
    let before = h.bridge.work_counts().bridge_calls;
    let child = h.backend.children(h.mount)[0];
    let regs = registrations(&h.backend, h.mount);
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    let control = EventControl::new();
    let mut sink = ActionRecorder {
        synth: Rc::new(RefCell::new(Vec::new())),
        capture: Rc::new(RefCell::new(Vec::new())),
    };
    let mut cx = EventCx::new(
        EventKind::PointerDown,
        child,
        h.mount,
        Phase::Bubble,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        &payload,
        &control,
        &mut sink,
    );
    h.backend
        .handler(
            regs.iter()
                .find(|r| r.kind == EventKind::PointerDown)
                .unwrap()
                .id,
        )
        .unwrap()(&mut cx);
    assert!(h.runner.last_error.borrow().is_none());
    assert_eq!(
        h.bridge.work_counts().bridge_calls - before,
        6,
        "all six native event control callbacks must increment bridge_calls"
    );
}

#[test]
fn thrown_handler_applies_prethrow_flags_disposes_bridge_and_revokes_cancellation() {
    let h = SyncFixture::synchronous(6, 100);
    h.script(
        r#"
        __zgui.installStylesheet('leak', 'box { width: 1px; }');
        __zgui.setProperty(root, 'onInput', event => {
            globalThis.saved = event;
            event.preventDefault();
            event.stopPropagation();
            throw Error('handler failed');
        });
        'armed'
    "#,
    );
    let payload = Payload::Value(ValueEvent::new("value", ValueChange::Input));
    let got = fire_event(
        &h,
        h.mount,
        h.mount,
        EventKind::Input,
        Phase::Target,
        &payload,
    );
    assert!(
        h.runner
            .last_error
            .borrow()
            .as_ref()
            .is_some_and(|e| e.contains("handler failed"))
    );
    assert!(h.bridge.is_disposed());
    assert_eq!(h.backend.handler_count(), 0);
    assert_eq!(got, (DefaultAction::Prevented, Propagation::Stop));
    assert_eq!(h.eval("let ok=false; try{saved.preventDefault();}catch(e){ok=e.message.includes('expired-dispatch');} if(!ok || saved.value !== 'value') throw Error('bad'); 'ok'"), "ok");
}

#[test]
fn reentrant_busy_faulted_and_overflow_dispatch_enforce_queue_and_lifecycle_bounds() {
    // 1. Re-entrant dispatch inside an active turn queues without synchronous authority.
    let sync = SyncFixture::synchronous(10, 100);
    sync.script(r#"
        globalThis.calls = [];
        __zgui.setProperty(root, 'onPointerDown', e => {
            calls.push(e.type);
            try { e.preventDefault(); calls.push('cancel-allowed'); } catch (err) { calls.push(err.message); }
            try { e.capturePointer(); calls.push('capture-allowed'); } catch (err) { calls.push(err.message); }
        });
        'armed'
    "#);
    let handler = sync
        .backend
        .handler(registrations(&sync.backend, sync.mount)[0].id)
        .unwrap();
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(3.0), CssPx(4.0))));

    let nested_ctrl = EventControl::new();
    let capture = Rc::new(RefCell::new(Vec::new()));
    let mut nested_sink = ActionRecorder {
        synth: Rc::default(),
        capture: capture.clone(),
    };
    let mut nested = EventCx::new(
        EventKind::PointerDown,
        sync.mount,
        sync.mount,
        Phase::Target,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        &payload,
        &nested_ctrl,
        &mut nested_sink,
    );
    {
        let mut engine = sync.runner.engine.borrow_mut();
        sync.bridge
            .run_turn(engine.turn(), |_, _| -> Result<(), ()> {
                handler(&mut nested);
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(nested_ctrl.default_action(), DefaultAction::Allowed);
    assert!(capture.borrow().is_empty());
    assert_eq!(sync.bridge.has_queued_notifications(), Ok(true));
    assert_eq!(sync.flush_all(), 1);
    let log = sync.eval("calls.join('|')");
    assert!(
        log.contains("expired-dispatch") && !log.contains("cancel-allowed"),
        "{log}"
    );

    // 2. HostPort::Busy falls back to queue; HostPort::Faulted disposes without queueing.
    sync.runner.force_busy.set(true);
    assert_eq!(
        fire_event(
            &sync,
            sync.mount,
            sync.mount,
            EventKind::PointerDown,
            Phase::Target,
            &payload
        )
        .0,
        DefaultAction::Allowed
    );
    assert_eq!(sync.bridge.has_queued_notifications(), Ok(true));
    sync.runner.force_busy.set(false);
    assert_eq!(sync.flush_all(), 1);

    sync.runner.force_fault.set(true);
    fire_event(
        &sync,
        sync.mount,
        sync.mount,
        EventKind::PointerDown,
        Phase::Target,
        &payload,
    );
    assert!(sync.bridge.is_disposed());
    assert_eq!(sync.bridge.has_queued_notifications(), Ok(false));
    assert_eq!(sync.bridge.live_count(), 0);

    // 3. Exceeding MAX_QUEUED_NOTIFICATIONS disposes bridge and yields Err(QueueOverflow).
    let q = SyncFixture::queued(11, 100);
    q.script("__zgui.setProperty(root, 'onPointerDown', () => {}); 'armed'");
    let q_handler = q
        .backend
        .handler(registrations(&q.backend, q.mount)[0].id)
        .unwrap();
    for _ in 0..MAX_QUEUED_NOTIFICATIONS {
        let ctrl = EventControl::new();
        let mut s = DiscardCommands;
        let mut ev = EventCx::new(
            EventKind::PointerDown,
            q.mount,
            q.mount,
            Phase::Target,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            &payload,
            &ctrl,
            &mut s,
        );
        q_handler(&mut ev);
    }
    assert!(!q.bridge.is_disposed());
    let ctrl = EventControl::new();
    let mut s = DiscardCommands;
    let mut overflow = EventCx::new(
        EventKind::PointerDown,
        q.mount,
        q.mount,
        Phase::Target,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        &payload,
        &ctrl,
        &mut s,
    );
    q_handler(&mut overflow);
    assert!(q.bridge.is_disposed());
    assert_eq!(q.backend.handler_count(), 0);
    assert_eq!(q.bridge.has_queued_notifications(), Err(QueueOverflow));
}

#[test]
fn batched_create_element_with_props_and_event_invoker_preserve_semantics() {
    let sync = SyncFixture::synchronous(12, 100);
    sync.script(
        r#"
        globalThis.invoked = [];
        let badType = false;
        try { __zgui.setEventInvoker(42); } catch (e) { badType = e instanceof TypeError; }
        if (!badType) throw Error('expected TypeError for invalid event invoker');

        __zgui.setEventInvoker((fn, event) => {
            invoked.push('wrap:' + event.type);
            fn(event);
            invoked.push('after:' + event.type);
        });

        const btn = __zgui.createElementWithProps(0, {
            class: 'primary active',
            'data-role': 'row',
            children: 'ignored-by-host',
            onClick: e => {
                invoked.push('click:' + e.type);
                e.preventDefault();
                e.stopPropagation();
            },
        });
        __zgui.insertNode(root, btn, null);

        // Also test clearing the invoker restores direct callback dispatch.
        globalThis.btnNode = btn;
        'ready'
    "#,
    );

    let btn = sync.backend.children(sync.mount)[0];
    assert_eq!(
        sync.backend.classes(btn),
        vec!["primary", "active"],
        "createElementWithProps must apply space-separated class list"
    );
    assert_eq!(
        sync.backend
            .attribute(btn, zgui::view::AttrName::new("data-role"))
            .as_deref(),
        Some("row"),
        "createElementWithProps must apply attributes while skipping children/ref"
    );
    assert_eq!(registrations(&sync.backend, btn).len(), 1);

    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(5.0), CssPx(6.0))));
    let got = fire_event(&sync, btn, btn, EventKind::Click, Phase::Target, &payload);
    assert_eq!(got, (DefaultAction::Prevented, Propagation::Stop));
    assert_eq!(
        sync.eval("invoked.join('|')"),
        "wrap:click|click:click|after:click",
        "installed event invoker must wrap listener execution and preserve sync preventDefault/stopPropagation"
    );

    sync.script("__zgui.setEventInvoker(null); invoked.length = 0; 'cleared'");
    let got2 = fire_event(&sync, btn, btn, EventKind::Click, Phase::Target, &payload);
    assert_eq!(got2, (DefaultAction::Prevented, Propagation::Stop));
    assert_eq!(
        sync.eval("invoked.join('|')"),
        "click:click",
        "clearing event invoker with null must restore direct listener calls"
    );
}

#[test]
fn bulk_owner_teardown_cleans_event_and_dnd_listeners_while_preserving_survivors() {
    let sync = SyncFixture::synchronous(19, 10_000);
    sync.script(
        r#"
        globalThis.survivorHits = 0;
        globalThis.rows = [];
        for (let i = 0; i < 1500; i++) {
            const row = __zgui.createElement('control');
            __zgui.setProperty(row, 'onClick', () => { survivorHits += 1; });
            __zgui.setProperty(row, 'onPointerDown', () => {});
            __zgui.setProperty(row, 'onClickCapture', () => {});
            __zgui.setProperty(row, 'onDragOver', () => {});
            __zgui.setProperty(row, 'onDrop', () => {});
            __zgui.insertNode(root, row, null);
            rows.push(row);
        }
        'mounted'
    "#,
    );
    assert_eq!(sync.bridge.callback_count(), 1500 * 5);

    // Replace/remove 1,000 rows in one turn, leaving 500 intact, and verify DnD + event cleanup.
    sync.script(
        r#"
        for (let i = 0; i < 1000; i++) {
            __zgui.removeNode(root, rows[i]);
        }
        'trimmed'
    "#,
    );
    assert_eq!(sync.bridge.callback_count(), 500 * 5);
    assert_eq!(sync.backend.children(sync.mount).len(), 500);

    // Surviving listener still fires and DnD callback stays registered.
    let survivor = sync.backend.children(sync.mount)[0];
    sync.runner
        .engine
        .borrow_mut()
        .with_context(|s| {
            use ui_bridge::dnd::DndEventKind;
            assert!(
                sync.bridge
                    .dnd_callback(s, survivor, DndEventKind::DragOver)
                    .is_some()
            );
            assert!(
                sync.bridge
                    .dnd_callback(s, survivor, DndEventKind::Drop)
                    .is_some()
            );
            Ok(())
        })
        .unwrap();
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(1.0))));
    let _ = fire_event(
        &sync,
        survivor,
        survivor,
        EventKind::Click,
        Phase::Target,
        &payload,
    );
    assert_eq!(sync.eval("String(survivorHits)"), "1");

    // Clear all remaining rows and confirm zero retained callbacks or native listeners.
    sync.script("__zgui.clearRoot(root); 'cleared'");
    assert_eq!(sync.bridge.callback_count(), 0);
    assert_eq!(sync.backend.handler_count(), 0);
}
