//! Which coordinate system a fragment names, across a pass that changes it.

use zgui_bits::Dirty;
use zgui_dom::NodeKey;
use zgui_geom::{Corners, DevicePx, Point, Vec2};
use zgui_layout::fragment::diff::FrameDirty;
use zgui_layout::projection::Frame;

use crate::probe::{box_named, own_fragment};
use crate::support::{Element, Fixture, fragments, lay_out, measurer};

/// One element owes a repaint, and nothing else in the document owes anything.
struct Repainted(Option<NodeKey>);

impl FrameDirty for Repainted {
    fn own(&self, node: Option<NodeKey>) -> Dirty {
        if node.is_some() && node == self.0 {
            Dirty::REPAINT
        } else {
            Dirty::empty()
        }
    }

    fn subtree(&self, node: Option<NodeKey>) -> Dirty {
        self.own(node)
    }

    fn mark(&mut self, _node: Option<NodeKey>, _bits: Dirty) {}

    fn retire(&mut self, _node: Option<NodeKey>, _phase: Dirty) {}
}

/// Only the listed projection owners and their ancestor path carry marks.
struct Projected {
    root: Option<NodeKey>,
    owners: [Option<NodeKey>; 2],
}

impl FrameDirty for Projected {
    fn own(&self, node: Option<NodeKey>) -> Dirty {
        if node.is_some() && self.owners.contains(&node) {
            Dirty::REFRAGMENT | Dirty::REPAINT | Dirty::REHIT
        } else {
            Dirty::empty()
        }
    }

    fn subtree(&self, node: Option<NodeKey>) -> Dirty {
        if node.is_some() && node == self.root {
            Dirty::REFRAGMENT | Dirty::REPAINT | Dirty::REHIT
        } else {
            self.own(node)
        }
    }

    fn mark(&mut self, _node: Option<NodeKey>, _bits: Dirty) {}

    fn retire(&mut self, _node: Option<NodeKey>, _phase: Dirty) {}
}

#[test]
fn projected_size_and_nested_transforms_share_the_presented_hit_geometry() {
    let fixture = Fixture::new(
        Element::new("root").children(vec![Element::new("card").children(vec![
            Element::new("row").children(vec![Element::new("cell")]),
        ])]),
        "root { display: block; width: 260px; height: 200px }
         card { display: block; width: 160px; height: 100px }
         row { display: block; height: 80px; transform: translateX(6px) }
         cell { display: block; height: 80px }",
    );
    let mut store = fixture.box_tree();
    let mut content = measurer();
    let mut frame = lay_out(&mut store, &mut content, 260.0, 200.0);
    let root = box_named(&store, &fixture, "root");
    let card = box_named(&store, &fixture, "card");
    let row = box_named(&store, &fixture, "row");
    let cell = box_named(&store, &fixture, "cell");
    let mut dirty = Projected {
        root: store.node(root).source,
        owners: [store.node(card).source, store.node(row).source],
    };
    let contains = |frame: &crate::support::Frame, store: &zgui_layout::LayoutStore, x, y| {
        frame
            .hit
            .hit(
                Point::new(DevicePx(x), DevicePx(y)),
                &frame.clips,
                &frame.spatial,
            )
            .into_iter()
            .any(|key| store.fragment(key).is_some_and(|frag| frag.box_ == cell))
    };

    store.set_projection(
        card,
        Some(Frame {
            dx: 30.0,
            size: Some((80.0, 40.0)),
            radii: Some(Corners::uniform(Vec2::splat(DevicePx(20.0)))),
            ..Frame::default()
        }),
    );
    store.set_projection(
        row,
        Some(Frame {
            dx: 8.0,
            ..Frame::default()
        }),
    );
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert_eq!(store.layout_of(card).unwrap().size.width, DevicePx(160.0));
    assert_eq!(
        own_fragment(&store, card).border_box.size.width,
        DevicePx(80.0)
    );
    assert_eq!(
        own_fragment(&store, cell).border_box.size.width,
        DevicePx(160.0)
    );
    assert!(contains(&frame, &store, 45.0, 20.0));
    assert!(!contains(&frame, &store, 43.0, 20.0));
    assert!(
        !contains(&frame, &store, 45.0, 0.5),
        "the rounded clip is shared by hits"
    );
    assert!(
        !contains(&frame, &store, 120.0, 20.0),
        "the hidden target cannot be hit"
    );

    // The next frame dirties only the ancestor. A matrix-only carry must not discard the
    // clean row's own residual projection, and an unchanged CSS radius must not overwrite
    // the ancestor's new projected radius.
    dirty.owners[1] = None;
    store.set_projection(
        card,
        Some(Frame {
            dx: 50.0,
            size: Some((80.0, 40.0)),
            radii: Some(Corners::uniform(Vec2::splat(DevicePx(0.0)))),
            ..Frame::default()
        }),
    );
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert!(!contains(&frame, &store, 63.0, 20.0));
    assert!(contains(&frame, &store, 65.0, 0.5));
    assert_eq!(
        own_fragment(&store, cell).ink.origin.x - own_fragment(&store, cell).local_ink.origin.x,
        DevicePx(64.0),
        "paint culling uses the projected position after the ancestor-only update"
    );

    dirty.owners[1] = store.node(row).source;
    store.set_projection(card, None);
    store.set_projection(row, None);
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert!(contains(&frame, &store, 120.0, 20.0));
    assert!(contains(&frame, &store, 10.0, 60.0));
}

#[test]
fn faded_content_does_not_intercept_pointer_hits_except_for_live_shared_subtrees() {
    let fixture = Fixture::new(
        Element::new("root").children(vec![
            Element::new("under"),
            Element::new("slot").children(vec![
                Element::new("regular").children(vec![Element::new("button")]),
                Element::new("shared").children(vec![
                    Element::new("live"),
                    Element::new("pass"),
                ]),
            ]),
        ]),
        "root { display: block; width: 120px; height: 120px; position: relative }
         under { display: block; width: 120px; height: 120px }
         slot { display: block; position: absolute; inset: 0 }
         regular, button, live, pass { display: block; height: 40px }
         shared { display: block; transform: translateX(10px) }
         button { pointer-events: auto }
         pass { pointer-events: none }",
    );
    let mut store = fixture.box_tree();
    let mut frame = lay_out(&mut store, &mut measurer(), 120.0, 120.0);
    let root = box_named(&store, &fixture, "root");
    let under = box_named(&store, &fixture, "under");
    let slot = box_named(&store, &fixture, "slot");
    let button = box_named(&store, &fixture, "button");
    let shared = box_named(&store, &fixture, "shared");
    let live = box_named(&store, &fixture, "live");
    let pass = box_named(&store, &fixture, "pass");
    let mut dirty = Projected {
        root: store.node(root).source,
        owners: [store.node(slot).source, store.node(shared).source],
    };
    let target = |frame: &crate::support::Frame, store: &zgui_layout::LayoutStore, y| {
        frame
            .hit
            .hit(
                Point::new(DevicePx(20.0), DevicePx(y)),
                &frame.clips,
                &frame.spatial,
            )
            .first()
            .and_then(|key| store.fragment(*key))
            .map(|frag| frag.box_)
    };
    assert_eq!(target(&frame, &store, 20.0), Some(button));
    assert_eq!(target(&frame, &store, 60.0), Some(live));

    store.set_projection(
        slot,
        Some(Frame {
            suppress_hit: true,
            ..Frame::default()
        }),
    );
    store.set_projection(
        shared,
        Some(Frame {
            live_shared: true,
            ..Frame::default()
        }),
    );
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert_eq!(target(&frame, &store, 20.0), Some(under));
    assert_eq!(target(&frame, &store, 60.0), Some(live));
    assert_eq!(target(&frame, &store, 100.0), Some(shared));
    assert!(own_fragment(&store, button).projection_suppresses_hit());
    assert!(!own_fragment(&store, pass).projection_suppresses_hit());

    // Giving the exception back must hide the same clean grandchildren without restacking.
    store.set_projection(shared, None);
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert_eq!(target(&frame, &store, 60.0), Some(under));

    // Settling restores hits in place, including descendants that never became dirty themselves.
    store.set_projection(slot, None);
    fragments(&mut frame, &mut store, root, &mut dirty);
    assert_eq!(target(&frame, &store, 20.0), Some(button));
    assert_eq!(target(&frame, &store, 60.0), Some(live));
}

/// A card with a row and a cell below it, under `card`'s declarations.
fn card(declarations: &str) -> Fixture {
    Fixture::new(
        Element::new("root").children(vec![Element::new("card").children(vec![
            Element::new("row").children(vec![Element::new("cell")]),
        ])]),
        &format!(
            "root {{ display: block; width: 200px }}
             card {{ display: block; {declarations} }}
             row {{ display: block; height: 20px }}
             cell {{ display: block; height: 10px }}"
        ),
    )
}

#[test]
fn a_box_that_gives_its_coordinate_system_back_hands_its_clean_children_the_one_above() {
    // An identity transform establishes a coordinate system and moves nothing, so the card's
    // matrix is the identity before and after the transform goes. The row and the cell owe
    // nothing and did not move. Only the name of the system they are drawn in changes.
    let fixture = card("transform: translate(0px, 0px)");
    let mut store = fixture.box_tree();
    let mut content = measurer();
    let mut frame = lay_out(&mut store, &mut content, 200.0, 200.0);

    let root = box_named(&store, &fixture, "root");
    let held = box_named(&store, &fixture, "card");
    let above = own_fragment(&store, root).transform;
    assert_ne!(
        own_fragment(&store, held).transform,
        above,
        "the transformed card draws in a system of its own"
    );

    let flat = card("");
    let flat_store = flat.box_tree();
    let style = flat_store
        .node(box_named(&flat_store, &flat, "card"))
        .style
        .clone();
    store.set_style(held, &style);
    let mut dirty = Repainted(store.node(held).source);
    fragments(&mut frame, &mut store, root, &mut dirty);
    // The frame boundary, where a system given back stops resolving.
    frame.spatial.recycle();

    assert_eq!(own_fragment(&store, held).transform, above);
    for name in ["row", "cell"] {
        let fragment = own_fragment(&store, box_named(&store, &fixture, name));
        assert_eq!(
            fragment.transform, above,
            "`{name}` names the system the card gave back"
        );
        assert!(
            fragment
                .transform
                .is_some_and(|space| frame.spatial.contains(space)),
            "`{name}` names a system that no longer resolves"
        );
    }
}

#[test]
fn a_box_that_takes_a_coordinate_system_hands_it_to_its_clean_children() {
    // The scale moves the card's matrix and leaves the row and the cell where they are in it. A
    // pass that only carried them onto the new matrix would leave them naming the system above
    // the card, which draws them without its scale.
    let fixture = card("");
    let mut store = fixture.box_tree();
    let mut content = measurer();
    let mut frame = lay_out(&mut store, &mut content, 200.0, 200.0);

    let root = box_named(&store, &fixture, "root");
    let held = box_named(&store, &fixture, "card");
    let scaled = card("transform: scale(2)");
    let scaled_store = scaled.box_tree();
    let style = scaled_store
        .node(box_named(&scaled_store, &scaled, "card"))
        .style
        .clone();
    store.set_style(held, &style);
    let mut dirty = Repainted(store.node(held).source);
    fragments(&mut frame, &mut store, root, &mut dirty);

    let own = own_fragment(&store, held).transform;
    assert_ne!(own, own_fragment(&store, root).transform);
    for name in ["row", "cell"] {
        let fragment = own_fragment(&store, box_named(&store, &fixture, name));
        assert_eq!(
            fragment.transform, own,
            "`{name}` is drawn outside the card's scale"
        );
    }
}
