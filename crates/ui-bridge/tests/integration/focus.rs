use zgui::view::FocusTrapOptions;

use super::common::BridgeFixture;

#[test]
fn traps_track_options_idempotence_and_node_removal() {
    let mut fx = BridgeFixture::new(75, 100);
    fx.script(
        r#"
        const a = __zgui.createElement('box');
        const b = __zgui.createElement('box');
        __zgui.insertNode(root, a, null);
        __zgui.insertNode(a, b, null);
        globalThis.outer = __zgui.trapFocus(a, true, true, true);
        globalThis.inner = __zgui.trapFocus(b, false, false, false);
        'mounted'
    "#,
    );
    let a_node = fx.child(0);
    let b_node = fx.backend.children(a_node)[0];
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (2, 2)
    );
    let (_, top_root, options) = fx.host.topmost_focus_trap().expect("two traps stacked");
    assert_eq!(top_root, b_node);
    assert!(!options.wrap && !options.auto_focus && !options.restore);

    fx.script("inner(); inner(); 'released'");
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (1, 1)
    );
    let (_, top_root, options) = fx.host.topmost_focus_trap().expect("outer remains");
    assert_eq!((top_root, options), (a_node, FocusTrapOptions::MODAL));

    fx.script("__zgui.removeNode(root, a); __zgui.insertNode(root, a, null); 'reinserted'");
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (1, 1)
    );

    fx.script("__zgui.removeNode(root, a); 'removed'");
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (0, 0)
    );
    fx.script("outer(); inner(); 'gone'");
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (0, 0)
    );
    fx.bridge.dispose();
}

#[test]
fn trap_limit_is_bounded_and_identifiers_reuse_freed_slots() {
    let mut fx = BridgeFixture::new(76, 2);
    fx.script(r#"
        globalThis.first = __zgui.trapFocus(root, true, true, true);
        globalThis.second = __zgui.trapFocus(root, true, true, true);
        let rejected = false;
        try { __zgui.trapFocus(root, true, true, true); } catch (e) { rejected = e instanceof RangeError; }
        if (!rejected) throw Error('third lease exceeded limit');
        'bounded'
    "#);
    assert_eq!(fx.host.live_focus_traps(), 2);
    fx.script(
        "first(); globalThis.third = __zgui.trapFocus(root, true, true, true); first(); 'reused'",
    );
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (2, 2)
    );
    fx.bridge.dispose();
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (0, 0)
    );
    fx.engine
        .evaluate_script("second(); third(); 'post-dispose'")
        .unwrap();
}

#[test]
fn stopping_and_faulted_turns_enforce_focus_trap_cleanup() {
    let mut fx = BridgeFixture::new(77, 100);
    fx.script("globalThis.keep = __zgui.trapFocus(root, true, true, true); 'leased'");
    fx.bridge.begin_stop();
    fx.script(r#"
        let rejected = false;
        try { __zgui.trapFocus(root, true, true, true); } catch (e) { rejected = e instanceof ReferenceError; }
        if (!rejected) throw Error('stopping session accepted registration');
        keep(); 'released'
    "#);
    assert_eq!(
        (fx.host.live_focus_traps(), fx.bridge.focus_trap_count()),
        (0, 0)
    );
    fx.bridge.dispose();

    let mut faulted = BridgeFixture::new(78, 100);
    assert!(
        faulted
            .try_script("__zgui.trapFocus(root, true, true, true); throw Error('abort');")
            .is_err()
    );
    assert_eq!(
        (
            faulted.host.live_focus_traps(),
            faulted.bridge.focus_trap_count()
        ),
        (0, 0)
    );
    faulted.bridge.dispose();
}
