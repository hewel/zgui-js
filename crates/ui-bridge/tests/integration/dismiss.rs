use std::{cell::RefCell, rc::Rc};

use zgui::{
    geom::{CssPx, Point},
    view::{DiscardCommands, DomHandle, ElementName, EventControl, EventCx, NodeId},
    vocab::{
        DefaultAction, EventKind, KeyCode, KeyEvent, Modifiers, NamedKey, Payload, Phase,
        PhysicalKey, PointerEvent, Propagation, Timestamp,
    },
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::common::{SyncFixture, emit_capture, registrations};

const OPTS_HELPER: &str = "globalThis.calls = []; globalThis.options = (layer = 'modal', outside = true, escape = true, exclude = null, leaving = false) => ({ layer, dismissOnOutsidePress: outside, dismissOnEscape: escape, exclude, leaving }); 'ready'";

fn fixture(session: u64, limit: usize) -> SyncFixture {
    let fx = SyncFixture::synchronous(session, limit);
    fx.script(OPTS_HELPER);
    fx
}

fn press(fx: &SyncFixture, target: NodeId) -> (DefaultAction, Propagation) {
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    emit_capture(
        &fx.backend,
        fx.window,
        EventKind::PointerDown,
        &payload,
        target,
    )
}

fn key(fx: &SyncFixture, named: NamedKey, code: KeyCode) -> (DefaultAction, Propagation) {
    let payload = Payload::Key(KeyEvent::named(named, code.into()));
    emit_capture(
        &fx.backend,
        fx.window,
        EventKind::KeyDown,
        &payload,
        fx.mount,
    )
}

fn escape(fx: &SyncFixture) -> (DefaultAction, Propagation) {
    key(fx, NamedKey::Escape, KeyCode::Escape)
}

#[test]
fn topmost_layer_band_order_flags_and_leaving_gate_each_decision() {
    let fx = fixture(90, 100);
    fx.script(r#"
        const a = __zgui.createElement('box'), b = __zgui.createElement('box'), inner = __zgui.createElement('box');
        const trigger = __zgui.createElement('box'), triggerChild = __zgui.createElement('box'), outside = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        __zgui.insertNode(root, b, null);
        __zgui.insertNode(b, inner, null);
        __zgui.insertNode(root, trigger, null);
        __zgui.insertNode(trigger, triggerChild, null);
        __zgui.insertNode(root, outside, null);
        globalThis.aLease = __zgui.registerDismissLayer(a, r => calls.push('A:' + r), options('modal', true, true, b, false));
        let bLease;
        bLease = __zgui.registerDismissLayer(b, r => { calls.push('B:' + r); if (r === 'outside-press') bLease.dispose(); }, options('modal', true, true, trigger, false));
        'mounted'
    "#);
    let mounted = fx.backend.children(fx.mount);
    let (a, b, trigger, outside) = (mounted[0], mounted[1], mounted[2], mounted[3]);
    let inner = fx.backend.children(b)[0];
    let trigger_child = fx.backend.children(trigger)[0];
    assert_eq!(fx.backend.handler_count(), 2);

    press(&fx, inner);
    press(&fx, trigger_child);
    assert_eq!(fx.eval("calls.join(',')"), "");

    assert_eq!(
        escape(&fx),
        (DefaultAction::Prevented, Propagation::StopImmediate)
    );
    assert_eq!(
        press(&fx, outside),
        (DefaultAction::Allowed, Propagation::Continue)
    );
    press(&fx, outside);
    press(&fx, a);
    escape(&fx);
    assert_eq!(
        fx.eval("calls.join(',')"),
        "B:escape,B:outside-press,A:outside-press,A:escape"
    );
    fx.bridge.dispose();
    assert_eq!(fx.backend.handler_count(), 0);

    // Toast outranks modal; flags and `leaving` gate escape vs outside-press.
    let fx = fixture(91, 100);
    fx.script(r#"
        const t = __zgui.createElement('box'), m = __zgui.createElement('box'), out = __zgui.createElement('box');
        __zgui.insertNode(root, t, null); __zgui.insertNode(root, m, null); __zgui.insertNode(root, out, null);
        globalThis.tLease = __zgui.registerDismissLayer(t, r => calls.push('T:' + r), options('toast'));
        globalThis.mLease = __zgui.registerDismissLayer(m, r => calls.push('M:' + r), options('modal'));
        'mounted'
    "#);
    let out = fx.backend.children(fx.mount)[2];
    escape(&fx);
    fx.script("tLease.update(options('toast', false, false)); 'disabled'");
    escape(&fx);
    press(&fx, out);
    fx.script("tLease.update(options('toast', false, true, null, true)); 'leaving'");
    escape(&fx);
    press(&fx, out);
    fx.script("tLease.update(options('toast', true, true, null, true)); 'reopen'");
    press(&fx, fx.backend.children(fx.mount)[1]);
    key(&fx, NamedKey::Enter, KeyCode::Enter);
    assert_eq!(
        fx.eval("calls.join(',')"),
        "T:escape,M:escape,T:outside-press"
    );
}

#[test]
fn sessions_arbitrate_on_shared_window_and_preserve_peer_exclusions() {
    let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
    let dom = DomHandle::from_rc(backend.clone());
    let first_mount = dom.create_element(ElementName::new("box"));
    let second_mount = dom.create_element(ElementName::new("box"));
    dom.insert(backend.root_node(), first_mount, None);
    dom.insert(backend.root_node(), second_mount, None);
    let first = SyncFixture::on(backend.clone(), first_mount, 92, 100);
    let second = SyncFixture::on(backend.clone(), second_mount, 93, 100);
    first.script(OPTS_HELPER);
    second.script(OPTS_HELPER);

    first.script(r#"
        const trig = __zgui.createElement('box'), s = __zgui.createElement('box');
        __zgui.insertNode(root, trig, null); __zgui.insertNode(root, s, null);
        globalThis.trig = trig;
        globalThis.lease = __zgui.registerDismissLayer(s, r => calls.push('one:' + r), options('modal', true, true, trig));
        'mounted'
    "#);
    second.script(r#"
        const trig = __zgui.createElement('box'), s = __zgui.createElement('box');
        __zgui.insertNode(root, trig, null); __zgui.insertNode(root, s, null);
        globalThis.lease = __zgui.registerDismissLayer(s, r => calls.push('two:' + r), options('toast', true, true, trig));
        'mounted'
    "#);
    assert_eq!(backend.handler_count(), 2);

    // Retiring first session's trigger must not disturb second session's trigger exclusion.
    let second_trigger = backend.children(second_mount)[0];
    first.script("__zgui.removeNode(root, trig); 'retired'");
    press(&second, second_trigger);
    assert_eq!(
        (
            first.eval("calls.join(',')"),
            second.eval("calls.join(',')")
        ),
        ("".into(), "".into())
    );

    escape(&first);
    assert_eq!(
        (
            first.eval("calls.join(',')"),
            second.eval("calls.join(',')")
        ),
        ("".into(), "two:escape".into())
    );
    second.bridge.dispose();
    escape(&first);
    assert_eq!(first.eval("calls.join(',')"), "one:escape");
    first.script("lease.dispose(); 'released'");
    assert_eq!(backend.handler_count(), 0);
}

#[test]
fn runtime_first_teardown_revokes_only_its_window_dismissals() {
    let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
    let dom = DomHandle::from_rc(backend.clone());
    let window = backend.root_node();
    let open = |session| {
        let mount = dom.create_element(ElementName::new("box"));
        dom.insert(window, mount, None);
        let fx = SyncFixture::on(backend.clone(), mount, session, 16);
        fx.script(OPTS_HELPER);
        fx
    };
    let live = open(92);
    live.script(
        "globalThis.lease = __zgui.registerDismissLayer(root, r => calls.push(r), options('modal')); 'mounted'",
    );
    let retiring = open(93);
    retiring.script(
        "globalThis.lease = __zgui.registerDismissLayer(root, r => calls.push(r), options('toast')); 'mounted'",
    );
    assert_eq!(
        escape(&live),
        (DefaultAction::Prevented, Propagation::StopImmediate)
    );
    assert_eq!(retiring.eval("calls.join(',')"), "escape");
    assert_eq!(live.eval("calls.join(',')"), "");

    let SyncFixture { bridge, runner, .. } = retiring;
    drop(runner);
    assert!(!bridge.is_disposed());
    assert_eq!(
        escape(&live),
        (DefaultAction::Prevented, Propagation::StopImmediate)
    );
    assert_eq!(live.eval("calls.join(',')"), "escape");

    let SyncFixture {
        bridge: live_bridge,
        runner,
        mount,
        ..
    } = live;
    drop(runner);
    assert_eq!(backend.handler_count(), 0);
    let payload = Payload::Key(KeyEvent::named(NamedKey::Escape, KeyCode::Escape.into()));
    assert_eq!(
        emit_capture(&backend, window, EventKind::KeyDown, &payload, mount),
        (DefaultAction::Allowed, Propagation::Continue)
    );
    assert!(!live_bridge.is_disposed());
}

#[test]
fn owner_removal_limits_validation_getters_and_faults_maintain_clean_state() {
    let fx = fixture(95, 100);
    fx.script(r#"
        const wrap = __zgui.createElement('box'), l = __zgui.createElement('box'), out = __zgui.createElement('box');
        __zgui.insertNode(root, wrap, null); __zgui.insertNode(wrap, l, null); __zgui.insertNode(root, out, null);
        globalThis.lease = __zgui.registerDismissLayer(l, r => calls.push('L:' + r), options());
        __zgui.removeNode(root, wrap); __zgui.insertNode(root, wrap, null);
        'moved'
    "#);
    let out = fx.backend.children(fx.mount)[1];
    press(&fx, out);
    assert_eq!(fx.eval("calls.join(',')"), "L:outside-press");
    let stale_handlers: Vec<_> = registrations(&fx.backend, fx.window)
        .into_iter()
        .filter(|l| l.kind == EventKind::PointerDown)
        .filter_map(|l| fx.backend.handler(l.id))
        .collect();
    fx.script("__zgui.removeNode(root, wrap); 'gone'");
    assert_eq!(fx.backend.handler_count(), 0);

    // Stale captured native handler stays silent even after a new lease opens.
    fx.script("const l2=__zgui.createElement('box'); __zgui.insertNode(root,l2,null); globalThis.lease2=__zgui.registerDismissLayer(l2, r=>calls.push('L2:'+r), options('toast')); 'reopened'");
    let control = EventControl::new();
    let mut sink = DiscardCommands;
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(2.0))));
    let mut ev = EventCx::new(
        EventKind::PointerDown,
        out,
        fx.window,
        Phase::Capture,
        Modifiers::NONE,
        Timestamp::ORIGIN,
        &payload,
        &control,
        &mut sink,
    );
    for h in &stale_handlers {
        h(&mut ev);
    }
    assert_eq!(fx.eval("calls.join(',')"), "L:outside-press");
    press(&fx, out);
    assert_eq!(
        fx.eval("calls.join(',')"),
        "L:outside-press,L2:outside-press"
    );

    // Option getters may reenter; self-disposal in getter rejects with ReferenceError; throwing getter leaves no state.
    fx.script(r#"
        let ok = false;
        try { lease2.update({ get layer() { lease2.dispose(); return 'modal'; }, dismissOnOutsidePress: true, dismissOnEscape: true, exclude: null, leaving: false }); }
        catch (e) { ok = e instanceof ReferenceError; }
        if (!ok) throw Error('update survived self-dispose');
        ok = false;
        try { __zgui.registerDismissLayer(root, () => {}, { get layer() { throw Error('abort'); }, dismissOnOutsidePress: true, dismissOnEscape: true, exclude: null, leaving: false }); }
        catch (e) { ok = e instanceof Error; }
        if (!ok) throw Error('throwing getter registered');
        ok = false;
        try { __zgui.registerDismissLayer(root, () => {}, options('bogus')); }
        catch (e) { ok = e instanceof TypeError; }
        if (!ok) throw Error('bogus layer accepted');
        'checked'
    "#);
    assert_eq!(
        (fx.bridge.callback_count(), fx.backend.handler_count()),
        (0, 0)
    );

    // Stopping & limits & faulted turn.
    let bounded = fixture(96, 2);
    bounded.script(r#"
        const first = __zgui.registerDismissLayer(root, () => {}, options());
        const second = __zgui.registerDismissLayer(root, () => {}, options());
        let ok = false;
        try { __zgui.registerDismissLayer(root, () => {}, options()); } catch (e) { ok = e instanceof RangeError; }
        if (!ok) throw Error('3rd lease accepted');
        first.dispose();
        globalThis.third = __zgui.registerDismissLayer(root, () => calls.push('third'), options());
        'bounded'
    "#);
    bounded.bridge.begin_stop();
    bounded.script("for (const fn of [() => __zgui.registerDismissLayer(root,()=>{},options()), () => third.update(options())]) { let ok=false; try{fn();}catch(e){ok=e instanceof ReferenceError;} if(!ok) throw Error('stop'); } 'stopped'");
    let fault = {
        let mut engine = bounded.runner.engine.borrow_mut();
        bounded.bridge.run_turn(engine.turn(), |_, js| {
            js.evaluate_script("throw Error('abort')")
        })
    };
    assert!(fault.is_err());
    assert_eq!(
        (
            bounded.backend.handler_count(),
            bounded.bridge.callback_count()
        ),
        (0, 0)
    );
}

#[test]
fn key_event_is_composing_reaches_js_and_guards_capture_escape_dismiss() {
    let fx = SyncFixture::queued(106, 32);
    fx.script(r#"
        const overlay = __zgui.createElement('box'), field = __zgui.createElement('field');
        __zgui.insertNode(overlay, field, null);
        __zgui.insertNode(root, overlay, null);
        globalThis.__events = [];
        globalThis.__dismisses = [];
        __zgui.setProperty(field, 'onKeyDown', e => __events.push(['down', e.key, e.isComposing]));
        __zgui.setProperty(field, 'onKeyUp', e => __events.push(['up', e.key, e.isComposing]));
        __zgui.registerDismissLayer(overlay, r => __dismisses.push(r),
            { layer: 'modal', dismissOnOutsidePress: false, dismissOnEscape: true, exclude: null, leaving: false });
        'mounted'
    "#);
    let field_native = fx.backend.children(fx.backend.children(fx.mount)[0])[0];
    let dispatch = |kind: EventKind, composing: bool| {
        let payload = Payload::Key(KeyEvent::named(
            NamedKey::Escape,
            PhysicalKey::Code(KeyCode::Escape),
        ));
        let control = EventControl::new();
        let mut sink = DiscardCommands;
        for l in registrations(&fx.backend, fx.window)
            .into_iter()
            .filter(|l| l.kind == kind && l.options.capture)
        {
            let mut cx = EventCx::<zgui::view::AnyEvent>::new(
                kind,
                field_native,
                fx.window,
                Phase::Capture,
                Modifiers::NONE,
                Timestamp::ORIGIN,
                &payload,
                &control,
                &mut sink,
            )
            .with_composing(composing);
            fx.backend.handler(l.id).unwrap()(&mut cx);
        }
        if control.propagation().continues_to_next_element() {
            for l in registrations(&fx.backend, field_native)
                .into_iter()
                .filter(|l| l.kind == kind && !l.options.capture)
            {
                let mut cx = EventCx::<zgui::view::AnyEvent>::new(
                    kind,
                    field_native,
                    field_native,
                    Phase::Target,
                    Modifiers::NONE,
                    Timestamp::ORIGIN,
                    &payload,
                    &control,
                    &mut sink,
                )
                .with_composing(composing);
                fx.backend.handler(l.id).unwrap()(&mut cx);
            }
        }
        control.propagation()
    };

    // Escape during IME composition must not dismiss and reaches JS with isComposing === true.
    assert!(dispatch(EventKind::KeyDown, true).continues_to_next_element());
    dispatch(EventKind::KeyUp, true);
    fx.flush_all();
    assert_eq!(
        fx.eval("JSON.stringify({ events: __events, dismisses: __dismisses })"),
        r#"{"events":[["down","Escape",true],["up","Escape",true]],"dismisses":[]}"#
    );

    // Ordinary Escape triggers capture dismiss and stops propagation.
    assert!(!dispatch(EventKind::KeyDown, false).continues_to_next_element());
    fx.flush_all();
    assert_eq!(
        fx.eval("JSON.stringify({ events: __events, dismisses: __dismisses })"),
        r#"{"events":[["down","Escape",true],["up","Escape",true]],"dismisses":["escape"]}"#
    );
    fx.bridge.dispose();
}
