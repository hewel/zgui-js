use zgui::{
    platform::BackgroundBlurMode,
    reactive::prelude::GetUntracked,
    view::{ScrollBehavior, ScrollTarget, ViewHost},
};

use super::common::{BridgeFixture, device_rect};

#[test]
fn window_rect_scales_snapshots_and_rejects_nonfinite_values() {
    let mut fx = BridgeFixture::new(71, 100);
    fx.script(
        r#"
        const a = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        if (__zgui.getWindowRect(a) !== null) throw Error('unanswered layout read is not null');
        'mounted'
    "#,
    );
    let a = fx.child(0);
    fx.host.set_scale(1.75);
    fx.host
        .set_border_box(a, device_rect(87.5, -17.5, 350.0, 70.0));
    fx.script(r#"
        globalThis.saved = __zgui.getWindowRect(a);
        if (saved.x !== 50 || saved.y !== -10 || saved.width !== 200 || saved.height !== 40) throw Error('wrong rect');
        'scaled'
    "#);
    fx.host
        .set_border_box(a, device_rect(175.0, 0.0, 175.0, 35.0));
    fx.script(r#"
        const rect = __zgui.getWindowRect(a);
        if (rect.x !== 100 || rect.width !== 100 || saved.x !== 50) throw Error('not an owned snapshot');
        saved.x = 999;
        if (__zgui.getWindowRect(a).x !== 100) throw Error('result aliases host');
        'snapshots'
    "#);

    for (scale, bounds) in [
        (0.0, device_rect(0.0, 0.0, 10.0, 10.0)),
        (f32::NAN, device_rect(0.0, 0.0, 10.0, 10.0)),
        (1.0, device_rect(f32::NAN, 0.0, 10.0, 10.0)),
        (1.0, device_rect(0.0, 0.0, f32::INFINITY, 10.0)),
    ] {
        fx.host.set_scale(scale);
        fx.host.set_border_box(a, bounds);
        fx.script("{ let ok=false; try{__zgui.getWindowRect(a);}catch(e){ok=e instanceof RangeError;} if(!ok) throw Error('accepted nonfinite'); } 'ok'");
    }
    fx.bridge.dispose();
}

#[test]
fn precedes_is_animating_text_queries_and_focus_reveal_reflect_live_host_state() {
    let mut fx = BridgeFixture::new(72, 100);
    fx.script(r#"
        const a = __zgui.createElement('box');
        const b = __zgui.createElement('box');
        const c = __zgui.createElement('box');
        const detached = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        __zgui.insertNode(root, b, null);
        __zgui.insertNode(b, c, null);
        if (__zgui.isAnimating(a) !== false || __zgui.isAnimating(b) !== false) throw Error('idle animation');
        'mounted'
    "#);
    let (a, b) = (fx.child(0), fx.child(1));
    let c = fx.backend.children(b)[0];

    // precedes follows host tree order.
    fx.host.set_tree_order(vec![fx.root, a, b, c]);
    fx.script(r#"
        if (!__zgui.precedes(a, b) || !__zgui.precedes(b, c) || __zgui.precedes(a, a) || __zgui.precedes(c, a)) throw Error('order');
        if (__zgui.precedes(detached, a) || __zgui.precedes(a, detached)) throw Error('detached');
        __zgui.insertNode(root, b, a);
        'moved'
    "#);
    fx.host.set_tree_order(vec![fx.root, b, c, a]);
    fx.script(
        "if (!__zgui.precedes(c, a) || __zgui.precedes(a, b)) throw Error('reordered'); 'ok'",
    );

    // isAnimating reflects live running counts.
    fx.host.set_running_animations(a, 2);
    fx.host.set_running_animations(b, 0);
    fx.script("if (__zgui.isAnimating(a) !== true || __zgui.isAnimating(b) !== false) throw Error('running'); 'ok'");
    fx.host.set_running_animations(a, 0);
    fx.host.set_running_animations(b, 3);
    fx.script("if (__zgui.isAnimating(a) !== false || __zgui.isAnimating(b) !== true) throw Error('updated'); 'ok'");

    // focus reveal is opt-in behind focus command.
    fx.script("__zgui.focus(a); __zgui.focus(a, undefined); __zgui.focus(a, false); 'plain'");
    assert_eq!(fx.host.focused().get_untracked(), Some(a));
    assert!(fx.host.scroll_commands().is_empty());
    fx.script("__zgui.focus(a, true); 'revealed'");
    assert_eq!(
        fx.host.scroll_commands(),
        [(a, ScrollTarget::IntoView, ScrollBehavior::Instant)]
    );

    // text queries return owned Unicode snapshots and observe native edits.
    fx.script(r#"
        const first = __zgui.createTextNode('  Save α');
        const last = __zgui.createTextNode('漢字');
        __zgui.insertNode(a, first, null);
        __zgui.insertNode(b, last, null);
        if (__zgui.getTextContent(detached) !== '') throw Error('empty');
        globalThis.savedText = __zgui.getTextContent(root);
        if (savedText !== '漢字  Save α') throw Error('tree order');
        __zgui.replaceText(last, 'e\u0301𐐷');
        if (__zgui.getTextContent(b) !== 'e\u0301𐐷' || savedText !== '漢字  Save α') throw Error('snapshot mutated');
        __zgui.setDocumentSelection(b, last, 0);
        __zgui.setDocumentSelection(b, last, 0, undefined, undefined);
        try {
            __zgui.setDocumentSelection(b, last, 0, null);
            throw Error('null is not an omitted focus node');
        } catch (error) {
            if (!(error instanceof TypeError)) throw error;
        }
        'text'
    "#);
    fx.script(
        r#"
        for (const [input, expected] of [
            ['𐐷'.repeat(64), '𐐷'.repeat(64)],
            ['𐐷'.repeat(64) + '\0', '𐐷'.repeat(64) + '\0'],
            ['\uD800x\uDC00', '�x�'],
            ['', ''],
        ]) {
            __zgui.replaceText(last, input);
            if (__zgui.getTextContent(b) !== expected) throw Error('wrong replacement text');
        }
        'utf8'
    "#,
    );
    let first = fx.backend.children(a)[0];
    fx.dom.set_text(first, "Native change");
    fx.script(
        "if (__zgui.getTextContent(a) !== 'Native change') throw Error('cached JS text'); 'native'",
    );
    fx.bridge.dispose();
}

#[test]
fn background_blur_capability_seeds_notifies_unsubscribes_and_disposes_cleanly() {
    let mut fx = BridgeFixture::new(78, 32);
    fx.bridge
        .seed_background_blur_mode(BackgroundBlurMode::Region);
    fx.script(r#"
        if (__zgui.getBackgroundBlurSupported() !== true) throw Error('expected seeded true');
        globalThis.__blurEvents = [];
        globalThis.__unsub1 = __zgui.subscribeBackgroundBlurSupported(v => __blurEvents.push(['a', v]));
        globalThis.__unsub2 = __zgui.subscribeBackgroundBlurSupported(v => __blurEvents.push(['b', v]));
        'ok'
    "#);
    assert_eq!(fx.bridge.background_blur_subscriber_count(), 2);

    // Unchanged mode skips dispatch; transitions notify subscribers.
    fx.bridge
        .run_turn(fx.engine.turn(), |_, js| {
            js.with_context(|ctx| {
                fx.bridge
                    .dispatch_background_blur_mode(ctx, BackgroundBlurMode::Region)
            })
        })
        .unwrap();
    fx.bridge
        .seed_background_blur_mode(BackgroundBlurMode::None);
    fx.bridge
        .run_turn(fx.engine.turn(), |_, js| {
            js.with_context(|ctx| {
                fx.bridge
                    .dispatch_background_blur_mode(ctx, BackgroundBlurMode::Region)
            })
        })
        .unwrap();

    fx.script("__unsub1(); 'unsub'");
    assert_eq!(fx.bridge.background_blur_subscriber_count(), 1);
    fx.bridge
        .seed_background_blur_mode(BackgroundBlurMode::Shape);
    fx.bridge
        .run_turn(fx.engine.turn(), |_, js| {
            js.with_context(|ctx| {
                fx.bridge
                    .dispatch_background_blur_mode(ctx, BackgroundBlurMode::None)
            })
        })
        .unwrap();

    assert_eq!(
        fx.script("if (__zgui.getBackgroundBlurSupported() !== true) throw Error('live'); JSON.stringify(__blurEvents)"),
        r#"[["a",false],["b",false],["b",true]]"#
    );
    fx.bridge.dispose();
    assert_eq!(fx.bridge.background_blur_subscriber_count(), 0);
}
