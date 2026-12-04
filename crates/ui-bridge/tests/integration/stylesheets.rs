use std::{cell::RefCell, rc::Rc};

use ui_bridge::BridgeOptions;
use zgui::view::{ViewHost, stub::StubHost};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::common::BridgeFixture;

fn shared_doc() -> (Rc<RefCell<Document>>, Rc<DocumentDom>, Rc<StubHost>) {
    let doc = Rc::new(RefCell::new(Document::new()));
    let backend = Rc::new(DocumentDom::new(doc.clone()));
    (doc, backend, Rc::new(StubHost::default()))
}

#[test]
fn names_are_scoped_to_generation_and_updates_keep_cascade_position() {
    let (doc, backend, host) = shared_doc();
    host.install_stylesheet("application", "text { color: black; }");
    let mut first = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        5,
        1,
        100,
        BridgeOptions::default(),
    );
    let mut second = BridgeFixture::on(
        doc,
        backend,
        host.clone(),
        5,
        2,
        100,
        BridgeOptions::default(),
    );
    first.script("__zgui.installStylesheet('theme', 'text { color: red; }'); 'a'");
    second.script("__zgui.installStylesheet('theme', 'text { color: blue; }'); 'b'");
    assert_eq!(
        host.stylesheet("zgui-js-5-1-theme").as_deref(),
        Some("text { color: red; }")
    );
    assert_eq!(
        host.stylesheet("zgui-js-5-2-theme").as_deref(),
        Some("text { color: blue; }")
    );
    assert_eq!(host.stylesheet("theme"), None);
    assert_eq!(
        host.stylesheet_names(),
        ["application", "zgui-js-5-1-theme", "zgui-js-5-2-theme"]
    );
    assert_eq!(host.stylesheet_installs(), 3);

    first.script("__zgui.installStylesheet('theme', 'text { color: green; }'); 'updated'");
    assert_eq!(
        host.stylesheet("zgui-js-5-1-theme").as_deref(),
        Some("text { color: green; }")
    );
    assert_eq!(
        host.stylesheet_names(),
        ["application", "zgui-js-5-1-theme", "zgui-js-5-2-theme"]
    );
    let installs = host.stylesheet_installs();
    assert_eq!(installs, 4);
    first.script("__zgui.installStylesheet('theme', 'text { color: green; }'); 'duplicate'");
    assert_eq!(host.stylesheet_installs(), installs);

    first.bridge.dispose();
    assert_eq!(
        host.stylesheet_names(),
        ["application", "zgui-js-5-2-theme"]
    );
    drop(first);
    drop(second);
}

#[test]
fn removal_begin_stop_faults_and_drop_retire_every_owned_sheet() {
    let mut fx = BridgeFixture::new(6, 100);
    fx.script("__zgui.installStylesheet('theme', 'box { width: 1px; }'); __zgui.removeStylesheet('theme'); __zgui.removeStylesheet('theme'); __zgui.removeStylesheet('absent'); 'ok'");
    assert_eq!(fx.host.stylesheet_count(), 0);

    fx.script("__zgui.installStylesheet('theme', 'box { width: 1px; }'); __zgui.installStylesheet('kept', 'box { width: 2px; }'); 'installed'");
    fx.bridge.begin_stop();
    fx.script(
        r#"
        let rejected = false;
        try { __zgui.installStylesheet('late', 'box { width: 3px; }'); }
        catch (e) { rejected = String(e).includes('stopping'); }
        if (!rejected) throw Error('install allowed while stopping');
        __zgui.removeStylesheet('theme'); 'removed'
    "#,
    );
    assert_eq!(fx.host.stylesheet_names(), ["zgui-js-6-1-kept"]);
    let host = fx.host.clone();
    drop(fx);
    assert_eq!(host.stylesheet_count(), 0);

    let mut faulted = BridgeFixture::new(8, 100);
    let err = faulted
        .try_script("__zgui.installStylesheet('leak', 'box { width: 1px; }'); throw Error('boom');")
        .unwrap_err();
    assert!(err.message.contains("boom"));
    assert!(faulted.bridge.is_disposed());
    assert_eq!(faulted.host.stylesheet_count(), 0);
    faulted.bridge.dispose();
    faulted.bridge.dispose();
    assert_eq!(faulted.host.stylesheet_count(), 0);
}

#[test]
fn turn_guards_retired_cleanup_targets_and_key_validation() {
    let (doc, backend, host) = shared_doc();
    let mut owner = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        9,
        1,
        100,
        BridgeOptions::default(),
    );
    for script in [
        "__zgui.installStylesheet('idle', 'box { width: 1px; }'); 'bad'",
        "__zgui.removeStylesheet('idle'); 'bad'",
    ] {
        assert!(
            owner
                .engine
                .evaluate_script(script)
                .unwrap_err()
                .message
                .contains("structural turn")
        );
    }

    owner.script("__zgui.installStylesheet('theme', 'box { width: 1px; }'); 'installed'");
    owner.bridge.dispose();
    assert!(
        owner
            .engine
            .evaluate_script("__zgui.installStylesheet('late', 'box { width: 2px; }'); 'bad'")
            .unwrap_err()
            .message
            .contains("disposed")
    );

    let mut successor = BridgeFixture::on(
        doc.clone(),
        backend.clone(),
        host.clone(),
        9,
        2,
        100,
        BridgeOptions::default(),
    );
    successor.script("__zgui.installStylesheet('theme', 'box { width: 3px; }'); 'installed'");
    owner
        .engine
        .evaluate_script("__zgui.removeStylesheet('theme'); 'removed'")
        .expect("cleanup after disposal");
    let BridgeFixture {
        bridge, mut engine, ..
    } = owner;
    drop(bridge);
    assert_eq!(
        engine
            .evaluate_script(
                "if (__zgui.removeStylesheet('theme') !== undefined) throw Error('expected undefined'); 'removed'",
            )
            .expect("cleanup after dropping the bridge"),
        "removed"
    );
    engine
        .evaluate_script(
            r#"
            try { __zgui.removeStylesheet(42); throw Error('accepted non-string name'); }
            catch (error) { if (!(error instanceof TypeError)) throw error; }
            for (const method of ['removeNode', 'clearRoot', 'clearDocumentSelection', 'setEventInvoker']) {
                try { __zgui[method](); throw Error(`accepted dropped owner: ${method}`); }
                catch (error) {
                    if (!(error instanceof ReferenceError) || error.message !== 'bridge has been disposed') throw error;
                }
            }
            'checked'
            "#,
        )
        .unwrap();
    assert_eq!(host.stylesheet_names(), ["zgui-js-9-2-theme"]);

    // Explicit target must be live and attached; invalid keys rejected before host write.
    let mut fx = BridgeFixture::on(
        doc,
        backend,
        host.clone(),
        10,
        1,
        100,
        BridgeOptions::default(),
    );
    fx.script(r#"
        const target = __zgui.createElement('box');
        const css = 'box { width: 1px; }';
        __zgui.insertNode(root, target, null);
        __zgui.installStylesheet('live', css, target);
        __zgui.removeNode(root, target);
        globalThis.rejectTarget = (node, reason) => {
            try { __zgui.installStylesheet('invalid', css, node); }
            catch (e) { if (e.message.includes(reason)) return; throw e; }
            throw Error('accepted ' + reason);
        };
        rejectTarget(target, 'detached');
        for (const bad of ['', 'has space', 'has/slash', 'unicode-é', 'x'.repeat(129)]) {
            for (const fn of [() => __zgui.installStylesheet(bad, css), () => __zgui.removeStylesheet(bad)]) {
                let ok = false;
                try { fn(); } catch (e) { ok = e instanceof TypeError; }
                if (!ok) throw Error('accepted invalid name ' + bad);
            }
        }
        for (const valid of ['a', 'A-B_c.d:e', 'x'.repeat(128)]) {
            __zgui.installStylesheet(valid, css);
            __zgui.removeStylesheet(valid);
        }
        'checked'
    "#);
    fx.script("rejectTarget(target, 'stale'); rejectTarget({}, 'invalid'); 'checked'");
    assert_eq!(
        host.stylesheet_names(),
        ["zgui-js-9-2-theme", "zgui-js-10-1-live"]
    );
}
