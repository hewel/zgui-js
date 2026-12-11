use ui_bridge::registry::{BridgeError, NodeRegistry};
use zgui::view::{ElementName, OverlayLayer};

use super::common::{BridgeFixture, NativeDoc};

#[test]
fn portal_content_escapes_its_source_and_keeps_logical_order() {
    let native = NativeDoc::new();
    let baseline = native.count();
    let mut registry = native.registry(1, 1, 100);
    let root = registry.root();
    let band = native.backend.overlay_layer(OverlayLayer::Modal);
    registry.begin_turn();
    let left = registry.create_text("[").unwrap();
    let portal = registry.create_portal(OverlayLayer::Modal).unwrap();
    let floating = registry.create_text("floating").unwrap();
    let right = registry.create_text("]").unwrap();
    registry.insert(portal, floating, None).unwrap();
    registry.insert(root, left, None).unwrap();
    registry.insert(root, portal, None).unwrap();
    registry.insert(root, right, None).unwrap();
    assert_eq!(native.backend.text_content(native.mount), "[]");
    assert_eq!(native.backend.text_content(band), "floating");
    let content = registry.native(portal).unwrap();
    assert_eq!(native.dom.parent(content), Some(band));
    assert_eq!(registry.first_child(root).unwrap(), Some(left));
    assert_eq!(registry.next_sibling(left).unwrap(), Some(portal));
    assert_eq!(registry.next_sibling(portal).unwrap(), Some(right));
    assert_eq!(registry.parent(portal).unwrap(), Some(root));

    let snapshot = registry.snapshot(100);
    let kinds: Vec<&str> = snapshot.nodes.iter().map(|n| n.kind).collect();
    assert_eq!(kinds, ["root", "text", "portal", "text", "text"]);
    assert_eq!(snapshot.nodes[2].native, content);

    registry.insert(root, right, Some(portal)).unwrap();
    registry.insert(root, portal, Some(left)).unwrap();
    assert_eq!(registry.first_child(root).unwrap(), Some(portal));
    assert_eq!(
        registry.insert(portal, root, None),
        Err(BridgeError::RootBoundary)
    );
    assert_eq!(
        registry.insert(left, portal, None),
        Err(BridgeError::TextParent)
    );

    assert!(registry.finish_turn().is_empty());
    native.backend.end_frame();
    assert_eq!(native.dom.parent(content), Some(band));

    registry.dispose();
    native.backend.end_frame();
    assert_eq!(native.count(), baseline);
    assert!(native.backend.children(band).is_empty());
}

#[test]
fn disconnected_unopened_and_same_turn_removed_portals_manage_parking_and_cleanup() {
    let native = NativeDoc::new();
    let baseline = native.count();
    let mut registry = native.registry(2, 1, 100);
    let root = registry.root();
    let band = native.backend.overlay_layer(OverlayLayer::Popover);
    registry.begin_turn();
    let orphan = registry.create_element("box").unwrap();
    let stash = registry.create_element("box").unwrap();
    let portal = registry.create_portal(OverlayLayer::Popover).unwrap();
    let text = registry.create_text("held").unwrap();
    registry.insert(portal, text, None).unwrap();
    registry.insert(orphan, portal, None).unwrap();
    assert!(registry.finish_turn().is_empty());
    native.backend.end_frame();
    assert!(native.backend.children(band).is_empty());
    let content = registry.native(portal).unwrap();
    assert_eq!(native.backend.text_content(content), "held");

    // Mount -> stash -> remount -> remove+reinsert same turn preserves native identity.
    registry.begin_turn();
    registry.insert(root, orphan, None).unwrap();
    assert_eq!(native.backend.text_content(band), "held");
    registry.finish_turn();
    registry.begin_turn();
    registry.insert(stash, orphan, None).unwrap();
    assert!(native.backend.children(band).is_empty());
    registry.finish_turn();
    registry.begin_turn();
    registry.insert(root, orphan, None).unwrap();
    registry.remove(root, orphan).unwrap();
    registry.insert(root, orphan, None).unwrap();
    assert!(registry.finish_turn().is_empty());
    native.backend.end_frame();
    assert_eq!(registry.native(portal).unwrap(), content);
    assert_eq!(native.backend.text_content(band), "held");

    // Same-turn create + mount + remove leaves no native nodes.
    registry.begin_turn();
    let temp = registry.create_portal(OverlayLayer::Toast).unwrap();
    let temp_text = registry.create_text("x").unwrap();
    registry.insert(temp, temp_text, None).unwrap();
    registry.insert(root, temp, None).unwrap();
    registry.remove(root, temp).unwrap();
    assert_eq!(registry.finish_turn(), vec![temp, temp_text]);
    native.backend.end_frame();

    registry.dispose();
    native.backend.end_frame();
    assert_eq!(native.count(), baseline);

    // Node limit enforced on portal creation.
    let mut zero = native.registry(5, 1, 0);
    zero.begin_turn();
    assert_eq!(
        zero.create_portal(OverlayLayer::Modal),
        Err(BridgeError::NodeLimit)
    );
    assert_eq!(native.count(), baseline);
}

#[test]
fn shared_bands_and_nested_portals_isolate_sessions_and_retire_unless_rescued() {
    let native = NativeDoc::new();
    let mount_a = native.dom.create_element(ElementName::new("box"));
    let mount_b = native.dom.create_element(ElementName::new("box"));
    native.dom.insert(native.backend.root_node(), mount_a, None);
    native.dom.insert(native.backend.root_node(), mount_b, None);
    let baseline = native.count();
    let mut first = NodeRegistry::new(native.dom.clone(), mount_a, 1, 1, 100);
    let mut second = NodeRegistry::new(native.dom.clone(), mount_b, 2, 1, 100);
    let band = native.backend.overlay_layer(OverlayLayer::Modal);

    first.begin_turn();
    let p1 = first.create_portal(OverlayLayer::Modal).unwrap();
    let ta = first.create_text("A").unwrap();
    first.insert(p1, ta, None).unwrap();
    first.insert(first.root(), p1, None).unwrap();
    first.finish_turn();

    second.begin_turn();
    let p2 = second.create_portal(OverlayLayer::Modal).unwrap();
    let tb = second.create_text("B").unwrap();
    second.insert(p2, tb, None).unwrap();
    second.insert(second.root(), p2, None).unwrap();
    second.finish_turn();
    assert_eq!(native.backend.text_content(band), "AB");

    first.begin_turn();
    assert_eq!(
        first.insert(first.root(), p2, None),
        Err(BridgeError::WrongSession)
    );
    first.finish_turn();
    first.dispose();
    native.backend.end_frame();
    assert_eq!(native.backend.text_content(band), "B");
    second.dispose();
    native.backend.end_frame();
    assert_eq!(native.count(), baseline);

    for rescued in [false, true] {
        let mut reg = native.registry(6, 1, 100);
        let root = reg.root();
        reg.begin_turn();
        let outer = reg.create_portal(OverlayLayer::Modal).unwrap();
        let inner = reg.create_portal(OverlayLayer::Toast).unwrap();
        let text = reg.create_text("nested").unwrap();
        reg.insert(inner, text, None).unwrap();
        reg.insert(outer, inner, None).unwrap();
        reg.insert(root, outer, None).unwrap();
        reg.finish_turn();
        native.backend.end_frame();
        let inner_native = reg.native(inner).unwrap();
        reg.begin_turn();
        reg.remove(root, outer).unwrap();
        if rescued {
            reg.insert(root, inner, None).unwrap();
        }
        let invalid = reg.finish_turn();
        native.backend.end_frame();
        assert!(invalid.contains(&outer));
        if rescued {
            assert!(!invalid.contains(&inner));
            assert_eq!(reg.native(inner).unwrap(), inner_native);
            assert_eq!(
                native
                    .backend
                    .text_content(native.backend.overlay_layer(OverlayLayer::Toast)),
                "nested"
            );
        } else {
            assert!(invalid.contains(&inner) && invalid.contains(&text));
        }
        reg.dispose();
        native.backend.end_frame();
        assert_eq!(native.count(), baseline);
    }
}

#[test]
fn js_portal_seam_validates_layers_stop_state_and_fault_cleanup() {
    let mut fx = BridgeFixture::new(80, 100);
    let baseline = fx.document.borrow().len();
    let band = fx.backend.overlay_layer(OverlayLayer::Toast);
    fx.script(r#"
        const portal = __zgui.createPortal('toast');
        const text = __zgui.createTextNode('held');
        __zgui.insertNode(portal, text, null);
        __zgui.insertNode(root, portal, null);
        if (__zgui.getParentNode(portal) !== root || __zgui.getFirstChild(root) !== portal || __zgui.getParentNode(text) !== portal)
            throw Error('logical portal tree mismatch');
        let bad = false;
        try { __zgui.createPortal('bogus'); } catch (e) { bad = e instanceof TypeError; }
        if (!bad) throw Error('unsupported layer accepted');
        'mounted'
    "#);
    let snapshot = fx.bridge.snapshot(100);
    assert_eq!(
        snapshot.nodes.iter().map(|n| n.kind).collect::<Vec<_>>(),
        ["root", "portal", "text"]
    );
    assert_eq!(fx.dom.parent(snapshot.nodes[1].native), Some(band));
    assert!(snapshot.nodes.iter().all(|n| n.native != band));

    fx.bridge.begin_stop();
    fx.script("let ok=false; try{__zgui.createPortal('toast');}catch(e){ok=e instanceof ReferenceError;} if(!ok) throw Error('stop'); 'ok'");
    fx.bridge.dispose();
    fx.backend.end_frame();
    assert_eq!(fx.document.borrow().len(), baseline);

    let mut faulted = BridgeFixture::new(81, 100);
    let f_base = faulted.document.borrow().len();
    let f_band = faulted.backend.overlay_layer(OverlayLayer::Toast);
    assert!(faulted.try_script("const p=__zgui.createPortal('toast'); __zgui.insertNode(p,__zgui.createTextNode('x'),null); __zgui.insertNode(root,p,null); throw Error('abort');").is_err());
    faulted.backend.end_frame();
    assert_eq!(faulted.backend.text_content(f_band), "");
    assert_eq!(faulted.document.borrow().len(), f_base);
}

#[test]
fn retiring_last_portal_does_not_dirty_content_mount_root() {
    let native = NativeDoc::new();
    let baseline = native.count();
    let mut registry = native.registry(9, 1, 100);
    let root = registry.root();

    // Mount a display:none overlay holder and an active portal inside it, matching DropdownMenu.
    registry.begin_turn();
    let holder = registry.create_element("box").unwrap();
    let portal = registry.create_portal(OverlayLayer::Popover).unwrap();
    let item = registry.create_text("Export CSV").unwrap();
    registry.insert(portal, item, None).unwrap();
    registry.insert(holder, portal, None).unwrap();
    registry.insert(root, holder, None).unwrap();
    assert!(registry.finish_turn().is_empty());
    native.backend.end_frame();

    let mount_idx = native.backend.index_of(native.mount);
    {
        let mut doc = native.document.borrow_mut();
        zgui_dom::dirty::walk::walk(
            doc.store_mut(),
            mount_idx,
            zgui_dom::Dirty::all(),
            &mut |_, _| {},
        );
    }

    // Unmount the last portal from `holder`: `portal_parking` must retire through an overlay layer
    // rather than transiently inserting/detaching under `native.mount` (which would force O(N)
    // BoxTree/layout invalidation across large content documents).
    registry.begin_turn();
    registry.remove(holder, portal).unwrap();
    assert_eq!(registry.finish_turn(), vec![portal, item]);

    let (mount_own_dirty, _) = native
        .document
        .borrow()
        .store()
        .core(mount_idx)
        .dirty()
        .get();
    assert!(
        mount_own_dirty.is_empty(),
        "retiring portal_parking must not mark content mount root dirty: own={mount_own_dirty:?}"
    );

    // Mount two sibling portals across layers and unmount both in the same turn: neither
    // retirement nor `OverlayLayer::Toast` co-residency may dirty `native.mount` or leak nodes.
    registry.begin_turn();
    let p_pop = registry.create_portal(OverlayLayer::Popover).unwrap();
    let p_toast = registry.create_portal(OverlayLayer::Toast).unwrap();
    let t_pop = registry.create_text("Menu").unwrap();
    let t_toast = registry.create_text("Saved").unwrap();
    registry.insert(p_pop, t_pop, None).unwrap();
    registry.insert(p_toast, t_toast, None).unwrap();
    registry.insert(holder, p_pop, None).unwrap();
    registry.insert(holder, p_toast, None).unwrap();
    assert!(registry.finish_turn().is_empty());
    native.backend.end_frame();
    {
        let mut doc = native.document.borrow_mut();
        zgui_dom::dirty::walk::walk(
            doc.store_mut(),
            mount_idx,
            zgui_dom::Dirty::all(),
            &mut |_, _| {},
        );
    }
    registry.begin_turn();
    registry.remove(holder, p_pop).unwrap();
    registry.remove(holder, p_toast).unwrap();
    assert_eq!(registry.finish_turn(), vec![p_pop, t_pop, p_toast, t_toast]);
    let (mount_dirty_pair, _) = native
        .document
        .borrow()
        .store()
        .core(mount_idx)
        .dirty()
        .get();
    assert!(
        mount_dirty_pair.is_empty(),
        "same-turn sibling portal retirement must not dirty content mount root: own={mount_dirty_pair:?}"
    );

    native.backend.end_frame();
    registry.dispose();
    native.backend.end_frame();
    assert_eq!(native.count(), baseline);
}
