use std::{cell::RefCell, rc::Rc};

use js_runtime::{PendingException, v8};
use ui_bridge::BridgeOptions;
use zgui::{
    geom::{DevicePx, Point, Size},
    view::{NodeId, ObservedValue, ScrollPosition, stub::StubHost},
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::common::{BridgeFixture, device_rect, eval, set_global};

fn deliver(fx: &mut BridgeFixture, node: NodeId, value: ObservedValue) {
    fx.backend.deliver(node, value);
    fx.flush();
}

fn deliver_rejects(fx: &mut BridgeFixture, node: NodeId, value: ObservedValue, ctor: &'static str) {
    fx.backend.invalidate_observations();
    fx.backend.deliver(node, value);
    let mut count = 0usize;
    while fx
        .bridge
        .flush_notification(fx.engine.turn(), |js, cb| {
            count += 1;
            js.with_context(|ctx| {
                {
                    v8::tc_scope!(let tc, ctx);
                    let result = cb.call(tc);
                    if tc.has_terminated() {
                        return Err(PendingException);
                    }
                    assert!(result.is_err());
                    let thrown = tc
                        .exception()
                        .expect("geometry callback returned a JavaScript error");
                    tc.reset();
                    set_global(tc, "thrown", thrown)?;
                }
                assert!(eval(ctx, &format!("thrown instanceof {ctor}"))?.is_true());
                Ok(())
            })
        })
        .unwrap()
    {
        fx.engine
            .evaluate_script("thrown = undefined; 'cleared'")
            .unwrap();
    }
    assert!(count > 0);
}

#[test]
fn geometry_reports_css_pixel_snapshots_and_rejects_nonfinite_inputs() {
    let mut fx = BridgeFixture::new(71, 100);
    fx.host.set_scale(1.75);
    fx.script(
        r#"
        const a = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        globalThis.samples = { borderBox: [], borderSize: [], contentSize: [], scrollPosition: [] };
        for (const kind of Object.keys(samples)) {
            __zgui.observeGeometry(a, kind, value => samples[kind].push(value), undefined);
        }
        if (samples.borderBox.length !== 0) throw Error('registration invoked callback');
        for (const bad of [
            () => __zgui.observeGeometry(a, 'diagonal', () => {}),
            () => __zgui.observeGeometry(a, 'borderSize', 'not-fn'),
            () => __zgui.observeGeometry(a, 'borderSize', null),
        ]) {
            let ok = false;
            try { bad(); } catch (e) { ok = e instanceof TypeError; }
            if (!ok) throw Error('invalid observer accepted');
        }
        'mounted'
    "#,
    );
    assert_eq!(fx.bridge.take_wakes(), 4);
    let a = fx.child(0);
    deliver(
        &mut fx,
        a,
        ObservedValue::BorderBox(device_rect(87.5, -17.5, 350.0, 70.0)),
    );
    deliver(
        &mut fx,
        a,
        ObservedValue::BorderSize(Size::new(DevicePx(350.0), DevicePx(70.0))),
    );
    deliver(
        &mut fx,
        a,
        ObservedValue::ContentSize(Size::new(DevicePx(280.0), DevicePx(52.5))),
    );
    deliver(
        &mut fx,
        a,
        ObservedValue::ScrollPosition(ScrollPosition {
            offset: Point::new(DevicePx(35.0), DevicePx(70.0)),
            content_size: Size::new(DevicePx(350.0), DevicePx(700.0)),
            scrollport: Size::new(DevicePx(175.0), DevicePx(87.5)),
        }),
    );
    fx.script(r#"
        const box = samples.borderBox[0], border = samples.borderSize[0], content = samples.contentSize[0], scroll = samples.scrollPosition[0];
        if (box.x !== 50 || box.y !== -10 || box.width !== 200 || box.height !== 40) throw Error('borderBox');
        if (border.width !== 200 || border.height !== 40 || content.width !== 160 || content.height !== 30) throw Error('sizes');
        if (scroll.offset.x !== 20 || scroll.offset.y !== 40 || scroll.contentSize.height !== 400 || scroll.scrollport.width !== 100) throw Error('scroll');
        box.x = -999;
        'checked'
    "#);

    // Equal physical sample deduplicates; scale change emits fresh snapshot without aliasing.
    deliver(
        &mut fx,
        a,
        ObservedValue::BorderSize(Size::new(DevicePx(350.0), DevicePx(70.0))),
    );
    fx.host.set_scale(3.5);
    fx.backend.invalidate_observations();
    deliver(
        &mut fx,
        a,
        ObservedValue::BorderBox(device_rect(87.5, -17.5, 350.0, 70.0)),
    );
    fx.script(r#"
        const scaled = samples.borderBox[1];
        if (scaled.x !== 25 || scaled.width !== 100 || scaled === samples.borderBox[0] || samples.borderBox[0].x !== -999 || samples.borderSize.length !== 1)
            throw Error('rescaled snapshot mismatch');
        'verified'
    "#);

    // Non-finite scale or bounds reject with RangeError without reaching JS.
    let before_len = fx.script("String(samples.borderBox.length)");
    for scale in [0.0_f32, f32::NAN, f32::INFINITY] {
        fx.host.set_scale(scale);
        deliver_rejects(
            &mut fx,
            a,
            ObservedValue::BorderBox(device_rect(1.0, 2.0, 3.0, 4.0)),
            "RangeError",
        );
    }
    fx.host.set_scale(1.75);
    deliver_rejects(
        &mut fx,
        a,
        ObservedValue::BorderBox(device_rect(f32::NAN, 0.0, 3.0, 4.0)),
        "RangeError",
    );
    assert_eq!(fx.script("String(samples.borderBox.length)"), before_len);
    fx.bridge.dispose();
    assert_eq!(fx.backend.observation_count(), 0);
}

#[test]
fn geometry_subscriptions_attachments_limits_and_lifecycle_cleanup() {
    let mut fx = BridgeFixture::new(72, 100);
    fx.script(r#"
        const branch = __zgui.createElement('box');
        const node = __zgui.createElement('box');
        __zgui.insertNode(branch, node, null);
        __zgui.insertNode(root, branch, null);
        globalThis.hits = 0;
        globalThis.attachments = [];
        globalThis.cancel = __zgui.observeGeometry(node, 'borderBox', () => { hits += 1; }, a => attachments.push(a));
        'mounted'
    "#);
    let node = fx.backend.children(fx.child(0))[0];
    deliver(
        &mut fx,
        node,
        ObservedValue::BorderBox(device_rect(2.0, 4.0, 10.0, 20.0)),
    );
    fx.script(r#"
        __zgui.removeNode(root, branch);
        __zgui.insertNode(root, branch, null);
        if (attachments.join() !== 'true,false,true') throw Error('reattach: ' + attachments);
        __zgui.clearRoot(root);
        if (attachments.join() !== 'true,false,true,false') throw Error('clearRoot: ' + attachments);
        'cleared'
    "#);
    fx.backend.deliver(
        node,
        ObservedValue::BorderBox(device_rect(8.0, 6.0, 10.0, 20.0)),
    );
    fx.flush();
    assert_eq!(fx.script("String(hits)"), "1");
    assert_eq!(
        (fx.bridge.callback_count(), fx.backend.observation_count()),
        (0, 0)
    );

    // Turn guard, stop guard, and harmless cancellation outside turns.
    fx.script("globalThis.cancelA = __zgui.observeGeometry(root, 'borderSize', () => {}); 'reg'");
    assert!(
        fx.engine
            .evaluate_script("__zgui.observeGeometry(root, 'borderSize', () => {}); 'bad'")
            .is_err()
    );
    fx.engine
        .evaluate_script("cancelA(); cancelA(); 'cancelled'")
        .unwrap();
    assert_eq!(fx.bridge.callback_count(), 0);
    fx.script("globalThis.cancelB = __zgui.observeGeometry(root, 'borderSize', () => {}); 'reg'");
    fx.bridge.begin_stop();
    fx.script("try{__zgui.observeGeometry(root,'borderSize',()=>{}); throw Error('stop');}catch(e){if(!(e instanceof ReferenceError)) throw e;} cancelB(); 'ok'");
    assert_eq!(fx.bridge.callback_count(), 0);

    // 4x node limit pool + abort cleanup.
    let mut bounded = BridgeFixture::new(75, 1);
    bounded.script(r#"
        const cancels = Array.from({ length: 4 }, () => __zgui.observeGeometry(root, 'borderSize', () => {}));
        let ok = false;
        try { __zgui.observeGeometry(root, 'borderSize', () => {}); } catch (e) { ok = e instanceof RangeError; }
        if (!ok) throw Error('5th exceeded limit');
        cancels[0]();
        __zgui.observeGeometry(root, 'borderSize', () => {});
        'refilled'
    "#);
    assert_eq!(bounded.bridge.callback_count(), 4);
    assert!(bounded.try_script("throw Error('fault');").is_err());
    assert!(bounded.bridge.is_disposed());
    assert_eq!(
        (
            bounded.bridge.callback_count(),
            bounded.backend.observation_count()
        ),
        (0, 0)
    );
}

#[test]
fn viewport_samples_share_window_lease_across_sessions_and_preserve_density_changes() {
    let doc = Rc::new(RefCell::new(Document::new()));
    let backend = Rc::new(DocumentDom::new(doc.clone()));
    let host = Rc::new(StubHost::default());
    host.set_scale(1.75);
    let mut a = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        82,
        1,
        100,
        BridgeOptions::default(),
    );
    let mut b = BridgeFixture::on(
        doc,
        backend.clone(),
        host.clone(),
        83,
        1,
        100,
        BridgeOptions::default(),
    );
    let mount = r#"
        const source = __zgui.createElement('box');
        __zgui.insertNode(root, source, null);
        globalThis.samples = [];
        globalThis.cancel = __zgui.observeGeometry(source, 'viewport', v => samples.push(v));
        'mounted'
    "#;
    a.script(mount);
    b.script(mount);
    assert_eq!(backend.observation_count(), 1);

    // Source box updates do not trigger viewport; window updates scale with density.
    let window = backend.root_node();
    let a_child = a.child(0);
    deliver(
        &mut a,
        a_child,
        ObservedValue::BorderBox(device_rect(1.0, 2.0, 3.0, 4.0)),
    );
    assert_eq!(a.script("String(samples.length)"), "0");

    backend.deliver(
        window,
        ObservedValue::BorderBox(device_rect(17.5, 35.0, 1400.0, 1050.0)),
    );
    a.flush();
    b.flush();
    a.script(r#"
        const first = samples[0];
        if (samples.length !== 1 || first.x !== 10 || first.y !== 20 || first.width !== 800 || first.height !== 600 || first.scale !== 1.75) throw Error('units');
        if (Object.keys(first).sort().join(',') !== 'height,scale,width,x,y') throw Error('keys');
        'ok'
    "#);

    // Density-only change emits once and deduplicates repeat.
    host.set_scale(2.0);
    backend.deliver(
        window,
        ObservedValue::BorderBox(device_rect(20.0, 40.0, 1600.0, 1200.0)),
    );
    backend.deliver(
        window,
        ObservedValue::BorderBox(device_rect(20.0, 40.0, 1600.0, 1200.0)),
    );
    a.flush();
    b.flush();
    assert_eq!(
        a.script("String(samples.length) + ':' + samples[1].scale"),
        "2:2"
    );

    // Removing source cancels queued callback on A while preserving B's shared lease.
    backend.deliver(
        window,
        ObservedValue::BorderBox(device_rect(20.0, 40.0, 1800.0, 1200.0)),
    );
    a.script("__zgui.removeNode(root, source); 'removed'");
    a.flush();
    b.flush();
    assert_eq!(a.script("String(samples.length)"), "2");
    assert_eq!(b.script("String(samples.length)"), "3");
    a.bridge.dispose();
    assert_eq!(backend.observation_count(), 1);
    b.bridge.dispose();
    assert_eq!(backend.observation_count(), 0);
}

#[test]
fn attachment_watch_subtree_counts_ignore_unrelated_churn_and_track_nested_moves_and_cancels() {
    let mut fx = BridgeFixture::new(76, 5_000);
    fx.script(r#"
        const watchedBranch = __zgui.createElement('box');
        const inner = __zgui.createElement('box');
        const target = __zgui.createElement('box');
        const siblingContainer = __zgui.createElement('box');
        __zgui.insertNode(inner, target, null);
        __zgui.insertNode(watchedBranch, inner, null);
        __zgui.insertNode(root, watchedBranch, null);
        __zgui.insertNode(root, siblingContainer, null);

        globalThis.events = [];
        globalThis.cancel = __zgui.observeGeometry(
            target,
            'borderBox',
            () => {},
            attached => events.push(attached),
        );
        // Bulk unrelated structural mutations under siblingContainer must not trigger spurious notifications.
        for (let i = 0; i < 400; i++) {
            const row = __zgui.createElement('row');
            __zgui.insertNode(siblingContainer, row, null);
            if (i % 2 === 0) __zgui.removeNode(siblingContainer, row);
        }
        if (events.join(',') !== 'true') throw Error('unexpected churn events: ' + events);

        // Moving watched subtree between two attached parents does not emit false/true churn.
        __zgui.insertNode(siblingContainer, inner, null);
        if (events.join(',') !== 'true') throw Error('attached reparent emitted transition: ' + events);

        // Detaching ancestor fires false; rescuing back under root fires true.
        __zgui.removeNode(root, siblingContainer);
        if (events.join(',') !== 'true,false') throw Error('detach missed: ' + events);
        __zgui.insertNode(root, siblingContainer, null);
        if (events.join(',') !== 'true,false,true') throw Error('reattach missed: ' + events);

        // Cancelling decrements ancestor counts so subsequent detach emits nothing.
        cancel();
        __zgui.removeNode(root, siblingContainer);
        if (events.join(',') !== 'true,false,true') throw Error('cancelled watch fired: ' + events);
        'ok'
    "#);
}
