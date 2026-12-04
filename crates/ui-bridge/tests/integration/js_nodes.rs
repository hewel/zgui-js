use super::common::BridgeFixture;

#[test]
fn wrappers_preserve_identity_and_reject_fabrication_and_cross_frame_reuse() {
    let mut fx = BridgeFixture::new(7, 100);
    fx.script(r#"
        const a = __zgui.createTextNode('A');
        const b = __zgui.createTextNode('B');
        const anchor = __zgui.createTextNode('');
        __zgui.insertNode(root, a, null);
        __zgui.insertNode(root, anchor, null);
        __zgui.insertNode(root, b, anchor);
        if (__zgui.getFirstChild(root) !== a || __zgui.getNextSibling(a) !== b || __zgui.getNextSibling(b) !== anchor || __zgui.getParentNode(a) !== root) throw Error('identity lost');
        if (__zgui.getParentNode(root) != null) throw Error('root escaped');
        let rejected = false;
        try { __zgui.replaceText(Object.assign(Object.create(Object.getPrototypeOf(a)), a), 'forged'); } catch { rejected = true; }
        if (!rejected) throw Error('fabricated object accepted');
        __zgui.removeNode(root, b);
        __zgui.insertNode(root, b, a);
        'mounted'
    "#);
    assert_eq!(fx.dom.text_content(fx.root), "BA");
    fx.backend.end_frame();
    fx.script("__zgui.removeNode(root, b); 'removed'");
    fx.backend.end_frame();
    fx.script(
        r#"
        let staleRejected = false;
        try { __zgui.insertNode(root, b, null); } catch { staleRejected = true; }
        if (!staleRejected) throw Error('stale wrapper reused');
        const replacement = __zgui.createTextNode('C');
        __zgui.insertNode(root, replacement, a);
        if (replacement === b) throw Error('stale identity recycled');
        'recreated'
    "#,
    );
    assert_eq!(fx.dom.text_content(fx.root), "CA");
    fx.bridge.dispose();
    fx.backend.end_frame();
    assert_eq!(fx.dom.text_content(fx.root), "");
    assert_eq!((fx.bridge.live_count(), fx.bridge.wrapper_count()), (0, 0));
    fx.bridge.dispose();
}

#[test]
fn failed_construction_releases_attached_and_never_linked_native_nodes() {
    let mut fx = BridgeFixture::new(8, 100);
    let error = fx
        .try_script(
            r#"
        const attached = __zgui.createTextNode('partial');
        const orphan = __zgui.createElement('column');
        __zgui.insertNode(orphan, __zgui.createTextNode('never linked'), null);
        __zgui.insertNode(root, attached, null);
        throw Error('construction failed');
    "#,
        )
        .unwrap_err();
    assert!(error.message.contains("construction failed"));
    fx.backend.end_frame();
    assert_eq!(fx.dom.text_content(fx.root), "");
    assert_eq!((fx.bridge.live_count(), fx.bridge.wrapper_count()), (0, 0));
    assert!(
        fx.engine
            .evaluate_script("__zgui.createTextNode('after fault'); 'bad'")
            .unwrap_err()
            .message
            .contains("disposed")
    );
}

#[test]
fn stopping_rejects_new_work_but_allows_listener_and_tree_cleanup() {
    let mut fx = BridgeFixture::new(9, 100);
    fx.script(
        r#"
        const control = __zgui.createElement('control');
        __zgui.insertNode(root, control, null);
        __zgui.setProperty(control, 'onClick', () => {});
        'mounted'
    "#,
    );
    assert_eq!(fx.bridge.callback_count(), 1);
    fx.bridge.begin_stop();
    fx.script(
        r#"
        for (const create of [
            () => __zgui.createElement('box'),
            () => __zgui.createTextNode('late'),
            () => __zgui.insertNode(root, control, null),
            () => __zgui.setProperty(control, 'onClick', () => {})
        ]) {
            let rejected = false;
            try { create(); } catch (error) { rejected = error.message.includes('stopping'); }
            if (!rejected) throw Error('cleanup admitted new work');
        }
        __zgui.setProperty(control, 'onClick', null);
        __zgui.clearRoot(root);
        'cleaned'
    "#,
    );
    fx.backend.end_frame();
    assert!(fx.dom.is_live(fx.root));
    assert_eq!((fx.bridge.live_count(), fx.bridge.callback_count()), (0, 0));
    fx.bridge.dispose();
    assert_eq!(fx.bridge.wrapper_count(), 0);
}
