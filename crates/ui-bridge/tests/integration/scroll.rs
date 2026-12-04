use std::{cell::RefCell, rc::Rc};

use ui_bridge::BridgeOptions;
use zgui::{
    geom::{DevicePx, Point, Size},
    view::{ScrollBehavior, ScrollPosition, ScrollTarget, stub::StubHost},
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::common::BridgeFixture;

const LEASE: &str = r#"
    const a = __zgui.createElement('box');
    __zgui.insertNode(root, a, null);
    globalThis.release = __zgui.lockScroll(a);
    'locked'
"#;

#[test]
fn scroll_leases_nest_bound_stop_fault_and_follow_node_removal() {
    let mut fx = BridgeFixture::new(85, 100);
    // Outside-turn call rejected.
    fx.engine.evaluate_script("{ let ok=false; try{__zgui.lockScroll(root);}catch(e){ok=e instanceof TypeError;} if(!ok) throw Error('outside'); } 'ok'").unwrap();
    assert!(!fx.host.scrolling_frozen());

    fx.script(
        r#"
        const a = __zgui.createElement('box');
        const b = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        __zgui.insertNode(a, b, null);
        globalThis.outer = __zgui.lockScroll(a);
        globalThis.inner = __zgui.lockScroll(b);
        'mounted'
    "#,
    );
    assert_eq!(fx.bridge.scroll_lock_count(), 2);
    assert!(fx.host.scrolling_frozen());
    fx.script("inner(); inner(); 'released'");
    assert_eq!(fx.bridge.scroll_lock_count(), 1);
    fx.script("__zgui.removeNode(root, a); __zgui.insertNode(root, a, null); 'reinserted'");
    assert_eq!(fx.bridge.scroll_lock_count(), 1);
    fx.script("__zgui.removeNode(root, a); outer(); inner(); 'removed'");
    assert_eq!(fx.bridge.scroll_lock_count(), 0);
    assert!(!fx.host.scrolling_frozen());

    // Stopping blocks new leases but permits releasing existing ones.
    fx.script("globalThis.keep = __zgui.lockScroll(root); 'leased'");
    fx.bridge.begin_stop();
    fx.script("{ let ok=false; try{__zgui.lockScroll(root);}catch(e){ok=e instanceof ReferenceError;} if(!ok) throw Error('stop'); } keep(); 'released'");
    assert!(!fx.host.scrolling_frozen());
    fx.bridge.dispose();

    // Limit enforcement & slot reuse.
    let mut bounded = BridgeFixture::new(86, 2);
    bounded.script(
        r#"
        globalThis.first = __zgui.lockScroll(root);
        globalThis.second = __zgui.lockScroll(root);
        let ok = false;
        try { __zgui.lockScroll(root); } catch (e) { ok = e instanceof RangeError; }
        if (!ok) throw Error('exceeded limit');
        first(); globalThis.third = __zgui.lockScroll(root); first(); 'reused'
    "#,
    );
    assert_eq!(bounded.bridge.scroll_lock_count(), 2);
    bounded.bridge.dispose();
    assert!(!bounded.host.scrolling_frozen());
    bounded
        .engine
        .evaluate_script("second(); third(); 'post-dispose'")
        .unwrap();

    // Faulted turn & implicit drop both unfreeze the host.
    let mut faulted = BridgeFixture::new(88, 100);
    assert!(
        faulted
            .try_script("__zgui.lockScroll(root); throw Error('abort');")
            .is_err()
    );
    assert_eq!(faulted.bridge.scroll_lock_count(), 0);
    assert!(!faulted.host.scrolling_frozen());
    let host = {
        let mut dropped = BridgeFixture::new(89, 100);
        let host = dropped.host.clone();
        dropped.script("__zgui.lockScroll(root); 'held'");
        assert!(host.scrolling_frozen());
        host
    };
    assert!(!host.scrolling_frozen());
}

#[test]
fn scroll_leases_share_a_window_across_sessions_and_isolate_distinct_windows() {
    let doc = Rc::new(RefCell::new(Document::new()));
    let backend = Rc::new(DocumentDom::new(doc.clone()));
    let host = Rc::new(StubHost::default());
    let mut second = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        93,
        1,
        100,
        BridgeOptions::default(),
    );
    let mut first = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        94,
        1,
        100,
        BridgeOptions::default(),
    );
    second.script(LEASE);
    first.script(LEASE);
    assert!(host.scrolling_frozen());

    first.script("__zgui.removeNode(root, a); 'removed'");
    assert_eq!(
        (
            first.bridge.scroll_lock_count(),
            second.bridge.scroll_lock_count()
        ),
        (0, 1)
    );
    assert!(host.scrolling_frozen(), "peer lease keeps window frozen");

    first.script("globalThis.finalHold = __zgui.lockScroll(root); 'held'");
    first.bridge.dispose();
    assert!(
        host.scrolling_frozen(),
        "disposing one owner preserves peer hold"
    );
    second.bridge.dispose();
    assert!(!host.scrolling_frozen());

    // Faulted peer does not disturb active peer.
    let mut peer = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        95,
        1,
        100,
        BridgeOptions::default(),
    );
    let mut faulted = BridgeFixture::on(
        doc,
        backend,
        host.clone(),
        96,
        1,
        100,
        BridgeOptions::default(),
    );
    peer.script(LEASE);
    faulted.script(LEASE);
    assert!(
        faulted
            .try_script("__zgui.lockScroll(root); throw Error('abort');")
            .is_err()
    );
    assert!(host.scrolling_frozen());
    peer.script("release(); 'released'");
    assert!(!host.scrolling_frozen());

    // Independent windows do not interfere.
    let mut w1 = BridgeFixture::new(97, 100);
    let mut w2 = BridgeFixture::new(98, 100);
    w1.script(LEASE);
    assert!(w1.host.scrolling_frozen() && !w2.host.scrolling_frozen());
    w2.script(LEASE);
    w1.script("release(); 'released'");
    assert!(!w1.host.scrolling_frozen() && w2.host.scrolling_frozen());
}

#[test]
fn programmatic_scroll_converts_css_to_device_px_and_validates_arguments() {
    let mut fx = BridgeFixture::new(99, 100);
    fx.host.set_scale(2.0);
    fx.script(
        r#"
        const scroller = __zgui.createElement('scroll');
        const child = __zgui.createElement('box');
        __zgui.insertNode(scroller, child, null);
        __zgui.insertNode(root, scroller, null);
        globalThis.__scroller = scroller;
        globalThis.__child = child;
        'mounted'
    "#,
    );
    let scroller = fx.child(0);
    let child = fx.backend.children(scroller)[0];
    fx.host.set_scroll_position(
        scroller,
        ScrollPosition {
            offset: Point::new(DevicePx(30.0), DevicePx(80.0)),
            content_size: Size::new(DevicePx(1000.0), DevicePx(2000.0)),
            scrollport: Size::new(DevicePx(400.0), DevicePx(300.0)),
        },
    );
    fx.script(
        r#"
        __zgui.scrollTo(__scroller, null, 120, 'instant');
        __zgui.scrollTo(__scroller, 25, 50, 'smooth');
        __zgui.scrollBy(__scroller, 10, -15, 'instant');
        __zgui.scrollIntoView(__child, 'nearest', 'instant');
        __zgui.scrollIntoView(__child, 'start', 'smooth');
        __zgui.scrollIntoView(__child, 'center', 'instant');
        __zgui.scrollIntoView(__child, 'end', 'instant');
        __zgui.scrollIntoView(__child);
        __zgui.scrollIntoView(__child, undefined, undefined);
        for (const bad of [
            () => __zgui.scrollTo(__scroller, NaN, 0, 'instant'),
            () => __zgui.scrollBy(__scroller, 0, Infinity, 'instant'),
            () => __zgui.scrollTo(__scroller, 0, 0, 'bouncy'),
            () => __zgui.scrollIntoView(__child, 'bogus', 'instant'),
        ]) {
            let threw = false;
            try { bad(); } catch { threw = true; }
            if (!threw) throw Error('expected invalid scroll call to throw');
        }
        'ok'
    "#,
    );
    assert_eq!(
        fx.host.scroll_commands(),
        vec![
            (
                scroller,
                ScrollTarget::Offset(Point::new(DevicePx(30.0), DevicePx(240.0))),
                ScrollBehavior::Instant
            ),
            (
                scroller,
                ScrollTarget::Offset(Point::new(DevicePx(50.0), DevicePx(100.0))),
                ScrollBehavior::Smooth
            ),
            (
                scroller,
                ScrollTarget::By(Point::new(DevicePx(20.0), DevicePx(-30.0))),
                ScrollBehavior::Instant
            ),
            (child, ScrollTarget::IntoView, ScrollBehavior::Instant),
            (child, ScrollTarget::IntoViewStart, ScrollBehavior::Smooth),
            (child, ScrollTarget::IntoViewCenter, ScrollBehavior::Instant),
            (child, ScrollTarget::IntoViewEnd, ScrollBehavior::Instant),
            (child, ScrollTarget::IntoView, ScrollBehavior::Instant),
            (child, ScrollTarget::IntoView, ScrollBehavior::Instant),
        ]
    );
}
