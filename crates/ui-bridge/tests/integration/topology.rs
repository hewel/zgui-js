use std::collections::HashSet;

use ui_bridge::registry::BridgeError;
use zgui::view::ElementName;

use super::common::NativeDoc;

#[test]
fn mixed_children_moves_and_list_reordering_preserve_native_identity() {
    let native = NativeDoc::new();
    let mut reg = native.registry(1, 1, 100);
    let root = reg.root();
    reg.begin_turn();
    let row = reg.create_element("row").unwrap();
    let left = reg.create_text("left").unwrap();
    let anchor = reg.create_text("").unwrap();
    let right = reg.create_element("text").unwrap();
    let text = reg.create_text("right").unwrap();
    reg.insert(root, row, None).unwrap();
    for h in [left, anchor, right] {
        reg.insert(row, h, None).unwrap();
    }
    reg.insert(right, text, None).unwrap();
    assert!(reg.is_text(anchor).unwrap() && !reg.is_text(right).unwrap());
    assert_eq!(reg.replace_text(right, "no"), Err(BridgeError::NotText));
    reg.replace_text(left, "LEFT").unwrap();
    assert_eq!(native.backend.text_content(native.mount), "LEFTright");

    let right_native = reg.native(right).unwrap();
    reg.insert(row, right, Some(anchor)).unwrap();
    reg.insert(row, right, Some(right)).unwrap();
    native.assert_children(&reg, row, &[left, right, anchor]);
    reg.insert(row, left, None).unwrap();
    native.assert_children(&reg, row, &[right, anchor, left]);
    reg.remove(row, right).unwrap();
    reg.insert(root, right, Some(row)).unwrap();
    assert_eq!(reg.native(right).unwrap(), right_native);
    native.assert_children(&reg, root, &[right, row]);
    assert!(reg.finish_turn().is_empty());
    native.backend.end_frame();
    assert_eq!(reg.native(right).unwrap(), right_native);
    reg.dispose();
    native.backend.end_frame();

    // Deterministic 32-item shuffle preserves native identities and order at every step.
    let mut reg = native.registry(2, 1, 100);
    let root = reg.root();
    reg.begin_turn();
    let nodes: Vec<_> = (0..32)
        .map(|i| reg.create_text(&i.to_string()).unwrap())
        .collect();
    for &n in &nodes {
        reg.insert(root, n, None).unwrap();
    }
    let ids: Vec<_> = nodes.iter().map(|&n| reg.native(n).unwrap()).collect();
    let mut expected = nodes.clone();
    for step in 0..80 {
        let from = (step * 7 + 3) % expected.len();
        let node = expected.remove(from);
        let to = (step * 11 + 5) % (expected.len() + 1);
        reg.insert(root, node, expected.get(to).copied()).unwrap();
        expected.insert(to, node);
        native.assert_children(&reg, root, &expected);
    }
    assert!(reg.finish_turn().is_empty());
    native.backend.end_frame();
    for (&n, id) in nodes.iter().zip(ids) {
        assert_eq!(reg.native(n).unwrap(), id);
    }
    reg.dispose();
    native.backend.end_frame();
}

#[test]
fn snapshots_bound_attached_preorder_without_retaining_detached_subtrees() {
    let native = NativeDoc::new();
    let mut reg = native.registry(1, 1, 10);
    let root = reg.root();
    reg.begin_turn();
    let sibling = reg.create_element("box").unwrap();
    let branch = reg.create_element("row").unwrap();
    let text = reg.create_text("mounted").unwrap();
    let orphan = reg.create_element("box").unwrap();
    let orphan_text = reg.create_text("never").unwrap();
    reg.insert(root, sibling, None).unwrap();
    reg.insert(root, branch, Some(sibling)).unwrap();
    reg.insert(branch, text, None).unwrap();
    reg.insert(orphan, orphan_text, None).unwrap();
    reg.finish_turn();

    let snap = reg.snapshot(4);
    assert!(!snap.truncated);
    assert_eq!(
        snap.nodes
            .iter()
            .map(|n| (n.token, n.parent))
            .collect::<Vec<_>>(),
        vec![
            (0, None),
            (branch.token(), Some(0)),
            (text.token(), Some(branch.token())),
            (sibling.token(), Some(0))
        ]
    );
    assert!(reg.snapshot(0).truncated && reg.snapshot(0).nodes.is_empty());
    let limited = reg.snapshot(2);
    assert_eq!(limited.nodes, snap.nodes[..2]);
    assert!(limited.truncated);

    reg.begin_turn();
    reg.remove(root, branch).unwrap();
    assert!(native.dom.is_live(snap.nodes[2].native));
    assert_eq!(
        reg.snapshot(2)
            .nodes
            .iter()
            .map(|n| n.token)
            .collect::<Vec<_>>(),
        vec![0, sibling.token()]
    );
    reg.insert(root, branch, None).unwrap();
    reg.finish_turn();
    assert_eq!(
        reg.snapshot(4)
            .nodes
            .iter()
            .map(|n| n.token)
            .collect::<Vec<_>>(),
        vec![0, sibling.token(), branch.token(), text.token()]
    );
    reg.dispose();
    assert!(!reg.snapshot(0).truncated);
    native.backend.end_frame();
}

#[test]
fn invalid_topology_host_boundary_foreign_handles_and_turn_limits_leave_trees_unchanged() {
    let native = NativeDoc::new();
    let rust_sibling = native.dom.create_element(ElementName::new("row"));
    native
        .dom
        .insert(native.backend.root_node(), rust_sibling, None);
    let rust_child = native.dom.create_text("host owned");
    native.dom.insert(native.mount, rust_child, None);
    let before = native.count();

    let mut reg = native.registry(1, 1, 100);
    let root = reg.root();
    assert_eq!(
        (
            reg.parent(root).unwrap(),
            reg.next_sibling(root).unwrap(),
            reg.first_child(root).unwrap()
        ),
        (None, None, None)
    );
    assert_eq!(reg.create_text("outside"), Err(BridgeError::TurnNotActive));

    reg.begin_turn();
    assert!(matches!(
        reg.create_element("script"),
        Err(BridgeError::UnsupportedTag(_))
    ));
    let parent = reg.create_element("column").unwrap();
    let child = reg.create_element("box").unwrap();
    let other = reg.create_element("stack").unwrap();
    let text = reg.create_text("").unwrap();
    reg.insert(root, parent, None).unwrap();
    reg.insert(parent, child, None).unwrap();
    reg.insert(root, other, None).unwrap();
    reg.insert(other, text, None).unwrap();
    assert_eq!(reg.insert(child, parent, None), Err(BridgeError::Cycle));
    assert_eq!(reg.insert(child, child, None), Err(BridgeError::Cycle));
    assert_eq!(
        reg.insert(parent, child, Some(text)),
        Err(BridgeError::InvalidAnchor)
    );
    assert_eq!(reg.remove(other, child), Err(BridgeError::WrongParent));
    assert_eq!(reg.insert(text, child, None), Err(BridgeError::TextParent));
    assert_eq!(
        reg.insert(child, root, None),
        Err(BridgeError::RootBoundary)
    );
    assert_eq!(reg.remove(root, root), Err(BridgeError::RootBoundary));

    // Foreign session, generation, and document handles rejected before native access.
    let other_doc = NativeDoc::with_id(zgui_dom::DocumentId::new(1).unwrap());
    let foreign_session = native.registry(2, 1, 10);
    let foreign_gen = native.registry(1, 2, 10);
    let foreign_doc = other_doc.registry(1, 1, 10);
    assert_eq!(
        reg.native(foreign_session.root()),
        Err(BridgeError::WrongSession)
    );
    assert_eq!(
        reg.parent(foreign_gen.root()),
        Err(BridgeError::WrongGeneration)
    );
    assert_eq!(
        reg.is_text(foreign_doc.root()),
        Err(BridgeError::WrongDocument)
    );
    assert_eq!(
        reg.insert(root, foreign_doc.root(), None),
        Err(BridgeError::WrongDocument)
    );
    assert_eq!(
        reg.insert(root, child, Some(foreign_session.root())),
        Err(BridgeError::WrongSession)
    );

    assert_eq!(reg.first_child(root).unwrap(), Some(parent));
    assert_eq!(reg.next_sibling(parent).unwrap(), Some(other));
    assert_eq!(reg.next_sibling(other).unwrap(), None);
    native.assert_children(&reg, parent, &[child]);
    native.assert_children(&reg, other, &[text]);
    reg.finish_turn();
    assert_eq!(
        reg.replace_text(text, "outside"),
        Err(BridgeError::TurnNotActive)
    );
    let invalidated: HashSet<_> = reg.dispose().into_iter().collect();
    assert!(invalidated.contains(&root) && invalidated.contains(&parent));
    assert_eq!(reg.native(root), Err(BridgeError::Disposed));
    native.backend.end_frame();
    assert!(
        native.dom.is_live(native.mount)
            && native.dom.is_live(rust_sibling)
            && native.dom.is_live(rust_child)
    );
    assert_eq!(native.count(), before);

    // Node limit check leaves no orphans.
    let mut tiny = native.registry(3, 1, 2);
    tiny.begin_turn();
    let _ = tiny.create_text("").unwrap();
    let _ = tiny.create_element("box").unwrap();
    assert_eq!(tiny.create_text("over"), Err(BridgeError::NodeLimit));
    assert_eq!(native.count(), before + 2);
    tiny.dispose();
    native.backend.end_frame();
    assert_eq!(native.count(), before);
}

#[test]
fn removal_rescue_reparenting_orphans_and_external_reclamation_maintain_liveness() {
    let native = NativeDoc::new();
    let baseline = native.count();
    let mut reg = native.registry(1, 1, 20);
    let root = reg.root();

    // Rescue survivor out of removed branch; pending detached reparented under pending parent retires together.
    reg.begin_turn();
    let branch = reg.create_element("box").unwrap();
    let survivor = reg.create_element("label").unwrap();
    let survivor_text = reg.create_text("escape").unwrap();
    let discarded = reg.create_element("box").unwrap();
    let leaf = reg.create_text("discard").unwrap();
    let first = reg.create_element("box").unwrap();
    let second = reg.create_element("box").unwrap();
    let never_linked = reg.create_element("scroll").unwrap();
    reg.insert(root, branch, None).unwrap();
    reg.insert(branch, survivor, None).unwrap();
    reg.insert(survivor, survivor_text, None).unwrap();
    reg.insert(branch, discarded, None).unwrap();
    reg.insert(discarded, leaf, None).unwrap();
    reg.insert(root, first, None).unwrap();
    reg.insert(root, second, None).unwrap();
    reg.remove(root, branch).unwrap();
    reg.remove(branch, discarded).unwrap();
    reg.insert(root, survivor, None).unwrap();
    reg.remove(root, first).unwrap();
    reg.remove(root, second).unwrap();
    reg.insert(second, first, None).unwrap();
    let branch_native = reg.native(branch).unwrap();
    let invalid: HashSet<_> = reg.finish_turn().into_iter().collect();
    assert_eq!(
        invalid,
        HashSet::from([branch, discarded, leaf, first, second])
    );
    assert_eq!(reg.native(branch), Err(BridgeError::StaleHandle));
    assert!(native.dom.is_live(branch_native));
    native.backend.end_frame();
    assert!(!native.dom.is_live(branch_native));
    assert_eq!(native.backend.text_content(native.mount), "escape");
    assert_eq!(reg.parent(never_linked).unwrap(), None);

    // Defensive native-liveness check on unexpected external detach.
    let ext = reg.native(survivor_text).unwrap();
    native.dom.detach(ext);
    native.backend.end_frame();
    assert_eq!(reg.native(survivor_text), Err(BridgeError::StaleHandle));
    reg.begin_turn();
    assert_eq!(
        reg.replace_text(survivor_text, "late"),
        Err(BridgeError::StaleHandle)
    );
    reg.abort_turn();
    native.backend.end_frame();
    assert_eq!(native.count(), baseline);
}

#[test]
fn aborted_construction_reclaims_attached_preexisting_and_never_linked_nodes_across_generations() {
    let native = NativeDoc::new();
    let baseline = native.count();
    for generation in 1..=10 {
        let mut reg = native.registry(1, generation, 10);
        let root = reg.root();
        reg.begin_turn();
        let existing = reg.create_element("column").unwrap();
        let existing_text = reg.create_text("pre").unwrap();
        reg.insert(root, existing, None).unwrap();
        reg.insert(existing, existing_text, None).unwrap();
        reg.finish_turn();
        native.backend.end_frame();

        reg.begin_turn();
        reg.remove(root, existing).unwrap();
        let orphan = reg.create_element("control").unwrap();
        let orphan_child = reg.create_text("orphan").unwrap();
        reg.insert(orphan, orphan_child, None).unwrap();
        let attached = reg.create_element("row").unwrap();
        reg.insert(root, attached, None).unwrap();
        let owned = [existing, existing_text, orphan, orphan_child, attached];
        let native_nodes: Vec<_> = owned.iter().map(|&n| reg.native(n).unwrap()).collect();
        let invalid: HashSet<_> = reg.abort_turn().into_iter().collect();
        assert_eq!(invalid.len(), owned.len() + 1);
        assert_eq!(reg.live_count(), 0);
        assert_eq!(reg.create_text("late"), Err(BridgeError::Disposed));
        native.backend.end_frame();
        assert!(native_nodes.iter().all(|&n| !native.dom.is_live(n)));
        assert_eq!(
            native.count(),
            baseline,
            "orphan growth after generation {generation}"
        );
    }
}

#[test]
fn leaf_self_cycle_is_rejected_while_leaf_inserts_skip_ancestor_walks() {
    let native = NativeDoc::new();
    let mut reg = native.registry(91, 1, 100);
    reg.begin_turn();
    let empty_box = reg.create_element("box").unwrap();
    assert_eq!(
        reg.insert(empty_box, empty_box, None),
        Err(BridgeError::Cycle)
    );
    let child = reg.create_element("box").unwrap();
    reg.insert(empty_box, child, None).unwrap();
    assert_eq!(reg.insert(child, empty_box, None), Err(BridgeError::Cycle));
    reg.finish_turn();
    reg.dispose();
}

#[test]
fn static_text_leaf_and_compiled_templates_defer_internal_wrappers_and_preserve_identity() {
    let mut fx = super::common::BridgeFixture::new(92, 64);
    fx.script(r#"
        // 1. Static text leaf fusion keeps the raw text node unwrapped until queried.
        globalThis.leaf = __zgui.createElementWithText(4, { class: 'title', testId: 'hero' }, 'Hello');
        __zgui.insertNode(root, leaf, null);
        'leaf-mounted'
    "#);
    assert_eq!(fx.bridge.live_count(), 2);
    // Wrappers: root + leaf (the fused text child is NOT wrapped yet!).
    assert_eq!(fx.bridge.wrapper_count(), 2);
    assert_eq!(fx.backend.text_content(fx.root), "Hello");
    assert_eq!(fx.backend.classes(fx.child(0)), vec!["title"]);

    fx.script(
        r#"
        const t1 = __zgui.getFirstChild(leaf);
        const t2 = __zgui.getFirstChild(leaf);
        if (t1 !== t2 || !__zgui.isTextNode(t1) || __zgui.getParentNode(t1) !== leaf) {
            throw Error('fused text child identity or parent mismatch');
        }
        __zgui.replaceText(t1, 'World');
        'leaf-updated'
    "#,
    );
    assert_eq!(fx.bridge.wrapper_count(), 3);
    assert_eq!(fx.backend.text_content(fx.root), "World");

    // 2. Compiled static subtree template: 4 nodes created, only 2 exposed initially.
    fx.script(
        r#"
        globalThis.tplId = __zgui.compileTemplate({
            n: [
                { t: 1, p: -1, a: ['class', 'row', 'data-kind', 'item'] },
                { t: 4, p: 0, a: ['class', 'id'] },
                { t: 4, p: 0, a: ['class', 'badge', 'testId', 'badge-el'] },
                { t: -1, p: 2, x: 'static-badge' },
            ],
            e: [0, 1],
        });
        const [row, idEl] = __zgui.instantiateTemplate(tplId);
        __zgui.insertNode(idEl, __zgui.createTextNode('42'), null);
        __zgui.insertNode(root, row, null);
        globalThis.row = row;
        globalThis.idEl = idEl;
        'tpl-mounted'
    "#,
    );
    // Live nodes: 2 (leaf+text) + 4 (template) + 1 ('42') = 7.
    assert_eq!(fx.bridge.live_count(), 7);
    // Wrappers: 3 (root+leaf+text) + 2 (row+idEl) + 1 ('42') = 6 (badge & 'static-badge' still unwrapped!).
    assert_eq!(fx.bridge.wrapper_count(), 6);
    assert_eq!(fx.backend.text_content(fx.root), "World42static-badge");

    // Lazily traversing to internal template nodes wraps them on demand with stable === identity.
    fx.script(
        r#"
        const badge1 = __zgui.getNextSibling(idEl);
        const badge2 = __zgui.getNextSibling(__zgui.getFirstChild(row));
        if (badge1 !== badge2 || __zgui.getParentNode(badge1) !== row) {
            throw Error('lazy internal element wrapper identity mismatch');
        }
        const badgeText = __zgui.getFirstChild(badge1);
        if (!__zgui.isTextNode(badgeText) || __zgui.getParentNode(badgeText) !== badge1) {
            throw Error('lazy internal text wrapper mismatch');
        }
        'lazy-checked'
    "#,
    );
    assert_eq!(fx.bridge.wrapper_count(), 8);

    // Validation boundaries: childless parent, wrong-kind prop, and atomic NodeLimit check.
    fx.script(r#"
        for (const bad of [
            () => __zgui.compileTemplate({ n: [{ t: 10, p: -1 }, { t: -1, p: 0, x: 'no' }], e: [0] }),
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1, a: ['src', 'x.png'] }], e: [0] }),
            () => __zgui.compileTemplate({ n: [{ t: 0, p: 0 }], e: [0] }),
            () => __zgui.createElementWithText(10, null, 'no'),
        ]) {
            let threw = false;
            try { bad(); } catch (e) { threw = e instanceof TypeError || e instanceof RangeError; }
            if (!threw) throw Error('invalid template or text-leaf spec accepted');
        }
        'bounds-ok'
    "#);

    // Atomic NodeLimit enforcement: a 3-node template must fail cleanly when only 2 slots remain.
    let mut bounded = super::common::BridgeFixture::new(93, 2);
    bounded.script(r#"
        const id = __zgui.compileTemplate({
            n: [{ t: 0, p: -1 }, { t: 4, p: 0 }, { t: -1, p: 1, x: 'x' }],
            e: [0],
        });
        let limited = false;
        try { __zgui.instantiateTemplate(id); } catch (e) { limited = e instanceof TypeError && String(e.message).includes('limit'); }
        if (!limited) throw Error('expected NodeLimit TypeError on template instantiation');
        'atomic-limit'
    "#);
    assert_eq!(bounded.bridge.live_count(), 0);
}

#[test]
fn template_getter_exceptions_propagate_and_duplicate_exposures_share_one_wrapper() {
    let mut fx = super::common::BridgeFixture::new(94, 8);
    fx.script(
        r#"
        const marker = { message: 'STYLE_VALUE_INVALID: application exception' };
        for (const compile of [
            () => __zgui.compileTemplate({ get n() { throw marker; } }),
            () => __zgui.compileTemplate({
                n: [{ t: 0, p: -1, a: ['style', { get opacity() { throw marker; } }] }],
                e: [0],
            }),
        ]) {
            try { compile(); throw Error('template swallowed a getter exception'); }
            catch (error) { if (error !== marker) throw error; }
        }
        const id = __zgui.compileTemplate({
            n: [{ t: 0, p: -1 }, { t: -1, p: 0, x: 'internal' }],
            e: [0, 0],
        });
        const [first, second] = __zgui.instantiateTemplate(id);
        if (first !== second) throw Error('duplicate exposure lost wrapper identity');
        __zgui.insertNode(root, first, null);
        if (__zgui.getFirstChild(root) !== first) throw Error('query lost wrapper identity');
        'mounted'
    "#,
    );
    assert_eq!(fx.backend.text_content(fx.root), "internal");
    assert_eq!(fx.bridge.wrapper_count(), 2);
    assert!(fx.bridge.take_style_diagnostics().is_empty());
}

#[test]
fn template_getter_termination_retires_the_turn_without_a_style_diagnostic() {
    let mut fx = super::common::BridgeFixture::new(95, 8);
    let error = fx
        .try_script(
            r#"
        try {
            __zgui.compileTemplate({
                n: [{ t: 0, p: -1, a: ['style', { get opacity() { for (;;) {} } }] }],
                e: [0],
            });
        } catch (_) {}
        'not reached'
    "#,
        )
        .unwrap_err();
    assert_eq!(error.kind, js_runtime::DiagnosticKind::Interrupted);
    assert!(fx.bridge.is_disposed());
    assert!(fx.bridge.take_style_diagnostics().is_empty());
    assert_eq!(
        fx.engine.evaluate_script("'recovered'").unwrap(),
        "recovered"
    );
}

#[test]
fn node_retirement_tracking_reports_subtrees_rescues_overflows_and_disposal() {
    let mut fx = super::common::BridgeFixture::new(96, 512);
    fx.script(
        r#"
        globalThis.epoch = __zgui.enableNodeRetirementTracking();
        if (__zgui.enableNodeRetirementTracking() !== epoch) {
            throw Error('enableNodeRetirementTracking must return the same Uint32Array view');
        }
        if (!(epoch instanceof Uint32Array) || epoch.length !== 4) {
            throw Error('unexpected retirement tracking view shape');
        }
        globalThis.live = __zgui.createElement('box');
        globalThis.rescued = __zgui.createElement('box');
        const tpl = __zgui.compileTemplate({
            n: [{ t: 0, p: -1 }, { t: 1, p: 0 }, { t: 4, p: 1 }],
            e: [0, 2],
        });
        [globalThis.doomed, globalThis.doomedLeaf] = __zgui.instantiateTemplate(tpl);
        __zgui.insertNode(root, live, null);
        __zgui.insertNode(root, rescued, null);
        __zgui.insertNode(root, doomed, null);

        // Same-turn detach and reattach rescues `rescued` without retiring anything.
        __zgui.removeNode(root, rescued);
        if (__zgui.getParentNode(rescued) !== undefined) throw Error('detached parent mismatch');
        __zgui.insertNode(root, rescued, null);
        'turn-1'
    "#,
    );

    // Turn 2: same-turn rescue must not bump retire or reset epochs; now detach `doomed`.
    fx.script(
        r#"
        if (epoch[0] !== 0 || epoch[1] !== 0 || epoch[2] !== 0) {
            throw Error('unexpected epoch after same-turn rescue: ' + Array.from(epoch).join(','));
        }
        if (__zgui.takeRetiredNodes().length !== 0) {
            throw Error('expected empty retired queue after same-turn rescue');
        }
        if (__zgui.getParentNode(rescued) !== root) throw Error('rescued node lost parent');

        // Materialize the unexposed intermediate wrapper so all 3 subtree nodes are tracked.
        globalThis.doomedMid = __zgui.getParentNode(doomedLeaf);
        if (!doomedMid || __zgui.getParentNode(doomedMid) !== doomed) {
            throw Error('unexpected template subtree parent chain');
        }
        __zgui.removeNode(root, doomed);
        // Same-turn queries remain live until finish_turn.
        if (__zgui.getParentNode(doomed) !== undefined) throw Error('same-turn detached root mismatch');
        if (__zgui.getParentNode(doomedLeaf) !== doomedMid) {
            throw Error('same-turn detached descendant mismatch');
        }
        if (epoch[0] !== 0) throw Error('retire epoch bumped before turn end');
        'turn-2'
    "#,
    );
    // Live wrappers: root + live + rescued = 3 (doomed, doomedMid, doomedLeaf retired at finish_turn).
    assert_eq!(fx.bridge.wrapper_count(), 3);
    fx.engine
        .collect_memory_usage_bytes()
        .expect("engine is idle");

    // Turn 3: retire epoch bumped and takeRetiredNodes reports the entire retired subtree.
    fx.script(
        r#"
        if (epoch[0] !== 1 || epoch[1] !== 0 || epoch[2] !== 0) {
            throw Error('expected retire epoch 1, got ' + Array.from(epoch).join(','));
        }
        const retired = new Set(__zgui.takeRetiredNodes());
        if (retired.size !== 3 || !retired.has(doomed) || !retired.has(doomedMid) || !retired.has(doomedLeaf)) {
            throw Error('retired set missing subtree wrappers');
        }
        if (retired.has(live) || retired.has(rescued)) {
            throw Error('retired set must not include live nodes');
        }
        if (__zgui.takeRetiredNodes().length !== 0) {
            throw Error('takeRetiredNodes must drain the queue');
        }
        for (const stale of [doomed, doomedMid, doomedLeaf]) {
            let threw = false;
            try { __zgui.getParentNode(stale); }
            catch (e) { threw = e instanceof TypeError && String(e.message).includes('stale'); }
            if (!threw) throw Error('expected StaleHandle after turn end');
        }
        if (__zgui.getParentNode(live) !== root) throw Error('live node unexpectedly affected');

        // Overflow (> 256 retired wrappers in one turn) clears queue and bumps reset epoch.
        for (let i = 0; i < 260; i++) {
            const box = __zgui.createElement('box');
            __zgui.insertNode(root, box, null);
            __zgui.removeNode(root, box);
        }
        'turn-3'
    "#,
    );

    // Turn 4: reset epoch bumped and retired queue stayed bounded (empty after overflow reset).
    fx.script(
        r#"
        if (epoch[1] !== 1 || epoch[2] !== 0) {
            throw Error('expected reset epoch 1 on overflow, got ' + Array.from(epoch).join(','));
        }
        if (__zgui.takeRetiredNodes().length !== 0) {
            throw Error('overflow must clear queued retired wrappers');
        }
        'turn-4'
    "#,
    );

    fx.bridge.dispose();
    assert_eq!(
        fx.engine
            .evaluate_script(
                "epoch[2] === 1 && epoch[1] === 2 ? 'disposed' : Array.from(epoch).join(',')"
            )
            .unwrap(),
        "disposed"
    );
}

#[test]
fn topology_epoch_tracks_reentrant_geometry_attachment_and_post_commit_throws() {
    let mut fx = super::common::BridgeFixture::new(97, 32);
    fx.script(
        r#"
        const epoch = __zgui.enableNodeRetirementTracking();
        const parentA = __zgui.createElement('box');
        const parentB = __zgui.createElement('box');
        const child = __zgui.createElement('box');
        __zgui.insertNode(root, parentA, null);
        __zgui.insertNode(root, parentB, null);

        let mode = 'reparent';
        const stop = __zgui.observeGeometry(child, 'borderBox', () => {}, attached => {
            if (mode === 'reparent' && attached) {
                mode = 'throw-remove';
                __zgui.insertNode(parentB, child, null);
            } else if (mode === 'throw-remove' && !attached) {
                mode = 'throw-clear';
                throw new Error('remove attachment boom');
            } else if (mode === 'throw-clear' && !attached) {
                mode = 'done';
                throw new Error('clear attachment boom');
            }
        });

        // 1. Re-entrant reparenting during insertNode bumps topology_epoch twice (outer + inner).
        const topoBeforeInsert = epoch[3];
        __zgui.insertNode(parentA, child, null);
        if (epoch[3] !== ((topoBeforeInsert + 2) >>> 0)) {
            throw Error('expected topology epoch +2 on re-entrant insertNode, got ' + (epoch[3] - topoBeforeInsert));
        }
        if (__zgui.getParentNode(child) !== parentB) {
            throw Error('re-entrant reparenting did not commit parentB');
        }

        // 2. Post-commit throw during removeNode still advances topology_epoch and detaches child.
        const topoBeforeRemove = epoch[3];
        let caughtRemove = false;
        try { __zgui.removeNode(parentB, child); }
        catch (e) { caughtRemove = String(e.message).includes('remove attachment boom'); }
        if (!caughtRemove) throw Error('expected post-commit remove throw');
        if (epoch[3] !== ((topoBeforeRemove + 1) >>> 0)) {
            throw Error('expected topology epoch +1 on post-commit remove throw');
        }
        if (__zgui.getParentNode(child) !== undefined) {
            throw Error('child was not detached before throw');
        }

        // 3. Reattach directly to root and verify post-commit clearRoot throw advances topology_epoch.
        __zgui.insertNode(root, child, null);
        const topoBeforeClear = epoch[3];
        let caughtClear = false;
        try { __zgui.clearRoot(root); }
        catch (e) { caughtClear = String(e.message).includes('clear attachment boom'); }
        if (!caughtClear) throw Error('expected post-commit clearRoot throw');
        if (epoch[3] !== ((topoBeforeClear + 1) >>> 0)) {
            throw Error('expected topology epoch +1 on post-commit clearRoot throw');
        }
        if (__zgui.getParentNode(child) !== undefined) {
            throw Error('child was not cleared before throw');
        }
        stop();
        'ok'
    "#,
    );
}

#[test]
fn template_slots_batch_initial_values_defer_internal_wrappers_and_roll_back_atomically() {
    let mut fx = super::common::BridgeFixture::strict(98, 64);
    let baseline = fx.document.borrow().len();

    // 1. Reject malformed slot descriptors at compileTemplate time.
    fx.script(
        r#"
        for (const bad of [
            // Slot index out of bounds
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }], e: [0], s: [{ i: 1 }] }),
            // Slot target is a raw text node
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }, { t: -1, p: 0, x: 'hi' }], e: [0], s: [{ i: 1, k: 'class' }] }),
            // Child slot on childless element (image t=10)
            () => __zgui.compileTemplate({ n: [{ t: 10, p: -1 }], e: [0], s: [{ i: 0 }] }),
            // Child slot on container that already has a static child
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }, { t: -1, p: 0, x: 'x' }], e: [0], s: [{ i: 0 }] }),
            // Two child slots targeting the same container
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }], e: [0], s: [{ i: 0 }, { i: 0 }] }),
            // Forbidden slot prop names
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }], e: [0], s: [{ i: 0, k: 'children' }] }),
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }], e: [0], s: [{ i: 0, k: 'ref' }] }),
            // Out-of-bounds u entry
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }], e: [0], s: [{ i: 0 }], u: [2] }),
            // Non-empty u when exposed array e does not start with root index 0
            () => __zgui.compileTemplate({ n: [{ t: 0, p: -1 }, { t: 4, p: 0 }], e: [1], s: [{ i: 1 }], u: [1] }),
        ]) {
            let threw = false;
            try { bad(); } catch (e) { threw = e instanceof TypeError || e instanceof RangeError; }
            if (!threw) throw Error('malformed template slot spec accepted');
        }
        // Engine-level isProxy identifies ES6 Proxies without invoking any Proxy traps.
        const hostileProxy = new Proxy({}, {
            has() { throw Error('has trap must not run'); },
            get() { throw Error('get trap must not run'); },
            getPrototypeOf() { throw Error('getPrototypeOf trap must not run'); },
            getOwnPropertyDescriptor() { throw Error('getOwnPropertyDescriptor trap must not run'); },
        });
        if (__zgui.isProxy({}) !== false || __zgui.isProxy(null) !== false || __zgui.isProxy(42) !== false) {
            throw Error('plain values must not be classified as Proxy');
        }
        if (__zgui.isProxy(hostileProxy) !== true) {
            throw Error('ES6 Proxy must be classified as Proxy without firing traps');
        }
        'validated'
    "#,
    );

    // 2. Single-call batch injection with retainSlots=false creates zero internal JS wrappers.
    fx.script(
        r#"
        globalThis.rowTpl = __zgui.compileTemplate({
            n: [
                { t: 1, p: -1, a: ['class', 'order'] },
                { t: 4, p: 0, a: ['class', 'num'] },
                { t: 4, p: 0 },
                { t: 0, p: 0, a: ['class', 'empty'] },
            ],
            e: [0],
            s: [
                { i: 1 },
                { i: 2 },
                { i: 3 },
                { i: 2, k: 'class' },
                { i: 2, k: 'style' },
            ],
            u: [1, 2, 3],
        });
        // Static mount (retainSlots = false): 4 elements + 2 text nodes ('#1001', '42') = 6 live nodes,
        // while slot 2 (null) emits 0 text nodes, and ONLY root (1 wrapper + host root = 2) is wrapped!
        globalThis.staticRow = __zgui.instantiateTemplateSlots(
            rowTpl,
            ['#1001', 42, null, 'pill paid', { opacity: 0.75 }],
            false,
        );
        __zgui.insertNode(root, staticRow, null);

        let noRetained = false;
        try { __zgui.takeTemplateSlots(staticRow); }
        catch (e) { noRetained = e instanceof ReferenceError; }
        if (!noRetained) throw Error('retainSlots=false should not retain slot tokens');
        'static-mounted'
    "#,
    );
    assert_eq!(fx.bridge.live_count(), 6);
    assert_eq!(
        fx.bridge.wrapper_count(),
        2,
        "only mount root + staticRow root should have JS wrappers"
    );
    assert_eq!(fx.backend.text_content(fx.root), "#100142");

    // 3. Reactive mount (retainSlots = true) defers internal wrappers until takeTemplateSlots(root),
    // and unmounted unclaimed reactive rows release retained slot records on turn end.
    fx.script(
        r#"
        globalThis.reactiveRow = __zgui.instantiateTemplateSlots(
            rowTpl,
            ['#2002', 0, false, 'pill pending', { width: '50%' }],
            true,
        );
        globalThis.unclaimedRow = __zgui.instantiateTemplateSlots(
            rowTpl,
            ['#3003', 99, undefined, 'pill draft', null],
            true,
        );
        __zgui.insertNode(root, reactiveRow, null);
        __zgui.insertNode(root, unclaimedRow, null);
        'reactive-mounted'
    "#,
    );
    // 6 + 6 + 6 = 18 live nodes; only 2 more root wrappers (total 4 wrappers).
    assert_eq!(fx.bridge.live_count(), 18);
    assert_eq!(fx.bridge.wrapper_count(), 4);
    assert_eq!(fx.backend.text_content(fx.root), "#100142#20020#300399");

    fx.script(
        r#"
        const slots = __zgui.takeTemplateSlots(reactiveRow);
        if (!Array.isArray(slots) || slots.length !== 3) {
            throw Error('expected 3 claimed slot targets');
        }
        let doubleClaim = false;
        try { __zgui.takeTemplateSlots(reactiveRow); }
        catch (e) { doubleClaim = e instanceof ReferenceError; }
        if (!doubleClaim) throw Error('second takeTemplateSlots must fail');

        __zgui.replaceText(__zgui.getFirstChild(slots[0]), '#2002-updated');
        // Remove unclaimedRow and staticRow in this turn so their slots recycle cleanly.
        __zgui.removeNode(root, unclaimedRow);
        __zgui.removeNode(root, staticRow);
        globalThis.unclaimedRow = null;
        globalThis.staticRow = null;
        'updated-and-pruned'
    "#,
    );
    assert_eq!(fx.bridge.live_count(), 6);
    assert_eq!(fx.backend.text_content(fx.root), "#2002-updated0");

    // 4. Atomic rollback on value-count mismatch, throwing value getter, strict invalid style, and NodeLimit.
    fx.script(
        r#"
        const boom = new Error('slot array getter boom');
        const badArr = ['#9', 1, null, 'ok', null];
        Object.defineProperty(badArr, '2', { get() { throw boom; } });

        for (const attempt of [
            () => __zgui.instantiateTemplateSlots(rowTpl, ['too-short'], false),
            () => __zgui.instantiateTemplateSlots(rowTpl, badArr, true),
            () => __zgui.instantiateTemplateSlots(rowTpl, ['a', 'b', null, 'cls', 'width: definitely-invalid'], true),
        ]) {
            let caught = false;
            try { attempt(); } catch (_) { caught = true; }
            if (!caught) throw Error('expected instantiateTemplateSlots error');
        }
        // Empty string '' child slot skips text-node allocation just like null/false/undefined,
        // and a mid-instantiation style getter throw after an earlier onClick slot cleans up listeners.
        const listenerTpl = __zgui.compileTemplate({
            n: [{ t: 1, p: -1 }, { t: 7, p: 0 }, { t: 4, p: 0 }],
            e: [0],
            s: [{ i: 2 }, { i: 1, k: 'onClick' }, { i: 1, k: 'style' }],
            u: [2, 1],
        });
        const emptyStrRow = __zgui.instantiateTemplateSlots(
            listenerTpl,
            ['', () => {}, { opacity: 1 }],
            true,
        );
        const emptyStrSlots = __zgui.takeTemplateSlots(emptyStrRow);
        if (__zgui.getFirstChild(emptyStrSlots[0]) != null) {
            throw Error('empty-string child slot must allocate zero text nodes');
        }
        __zgui.insertNode(root, emptyStrRow, null);
        __zgui.removeNode(root, emptyStrRow);

        const badStyleObj = {};
        Object.defineProperty(badStyleObj, 'width', {
            enumerable: true,
            get() { throw new Error('style getter boom'); },
        });
        let midThrowCaught = false;
        try {
            __zgui.instantiateTemplateSlots(listenerTpl, ['x', () => {}, badStyleObj], true);
        } catch (_) {
            midThrowCaught = true;
        }
        if (!midThrowCaught) throw Error('expected throwing style getter to abort instantiateTemplateSlots');

        __zgui.removeNode(root, reactiveRow);
        globalThis.reactiveRow = null;
        'cleaned'
    "#,
    );
    assert_eq!(fx.bridge.live_count(), 0);
    fx.backend.end_frame();
    assert_eq!(fx.document.borrow().len(), baseline);

    // 5. Atomic NodeLimit accounting includes dynamic text child slots (4 elements + 2 texts = 6 > limit 5).
    let mut bounded = super::common::BridgeFixture::strict(99, 5);
    bounded.script(
        r#"
        const tpl = __zgui.compileTemplate({
            n: [{ t: 1, p: -1 }, { t: 4, p: 0 }, { t: 4, p: 0 }, { t: 0, p: 0 }],
            e: [0],
            s: [{ i: 1 }, { i: 2 }],
            u: [1, 2],
        });
        let hitLimit = false;
        try { __zgui.instantiateTemplateSlots(tpl, ['one', 'two'], false); }
        catch (e) { hitLimit = e instanceof TypeError && String(e.message).includes('limit'); }
        if (!hitLimit) throw Error('expected atomic NodeLimit including text child slots');
        'limit-ok'
    "#,
    );
    assert_eq!(bounded.bridge.live_count(), 0);
}
