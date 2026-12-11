//! Wide-tree fragment diff and hit-index scaling regression tests.
//!
//! Guards against O(N^2) sibling hit-order probing, dead-weight incremental hit-index writes on
//! cold mount or bulk appends, empty-hit gaps between indexed siblings, and post-scroll hit
//! parity.

mod support;

use std::sync::{Mutex, MutexGuard, PoisonError};

use support::{Element, Fixture, Frame, fragments, lay_out_only, measurer};
use zgui_bits::Dirty;
use zgui_dom::NodeKey;
use zgui_geom::{DevicePx, Point};
use zgui_interned::ElementName;
use zgui_layout::HitIndex;
use zgui_layout::fragment::diff::{Everything, FrameDirty, take_next_indexed_probes};
use zgui_layout::tree::store::LayoutStore;
use zgui_profile::counter;

/// Serializes tests that read process-wide `zgui_profile` counters within this target.
fn exclusive() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks every node dirty for layout/fragments/hit *except* `Dirty::RESTACK`, so incremental
/// births stay on the non-rebuilding path unless churn, `expect_births`, or gap exhaustion
/// triggers a rebuild.
struct Unstacked;

impl FrameDirty for Unstacked {
    fn own(&self, _node: Option<NodeKey>) -> Dirty {
        Dirty::RELAYOUT | Dirty::REFRAGMENT | Dirty::REHIT
    }

    fn subtree(&self, _node: Option<NodeKey>) -> Dirty {
        Dirty::RELAYOUT | Dirty::REFRAGMENT | Dirty::REHIT
    }

    fn mark(&mut self, _node: Option<NodeKey>, _bits: Dirty) {}

    fn retire(&mut self, _node: Option<NodeKey>, _phase: Dirty) {}
}

/// Marks only one container and a specific set of child elements dirty with the given bits
/// (without `Dirty::RESTACK`), leaving untouched siblings clean so `Pass::visit` skips them.
struct ContainerAndChildren {
    container: NodeKey,
    children: Vec<NodeKey>,
    child_bits: Dirty,
}

impl FrameDirty for ContainerAndChildren {
    fn own(&self, node: Option<NodeKey>) -> Dirty {
        match node {
            Some(n) if n == self.container => Dirty::REFRAGMENT,
            Some(n) if self.children.contains(&n) => self.child_bits,
            _ => Dirty::empty(),
        }
    }

    fn subtree(&self, node: Option<NodeKey>) -> Dirty {
        match node {
            Some(n) if n == self.container => Dirty::REFRAGMENT | self.child_bits,
            Some(n) if self.children.contains(&n) => self.child_bits,
            _ => Dirty::empty(),
        }
    }

    fn mark(&mut self, _node: Option<NodeKey>, _bits: Dirty) {}

    fn retire(&mut self, _node: Option<NodeKey>, _phase: Dirty) {}
}

/// Marks only one scrolled container with `Dirty::SCROLL`.
struct Scrolled {
    node: NodeKey,
}

impl FrameDirty for Scrolled {
    fn own(&self, node: Option<NodeKey>) -> Dirty {
        if node == Some(self.node) {
            Dirty::SCROLL
        } else {
            Dirty::empty()
        }
    }

    fn subtree(&self, node: Option<NodeKey>) -> Dirty {
        if node == Some(self.node) {
            Dirty::SCROLL
        } else {
            Dirty::empty()
        }
    }

    fn mark(&mut self, _node: Option<NodeKey>, _bits: Dirty) {}

    fn retire(&mut self, _node: Option<NodeKey>, _phase: Dirty) {}
}

fn flat_tree(count: usize) -> (Fixture, LayoutStore) {
    let rows: Vec<Element> = (0..count).map(|_| Element::new("row")).collect();
    let mut fixture = Fixture::new(
        Element::new("root").children(vec![Element::new("list").children(rows)]),
        "root, list { display: block; width: 400px }
         row { display: block; height: 20px }
         zero_advance { display: block; height: 20px; margin-bottom: -20px }",
    );
    let store = fixture.box_tree();
    // Retire initial `Dirty::REBUILD_BOX` obligations from `Fixture::new` so later
    // `edit_and_sync_boxes` calls splice only newly inserted rows instead of falling back
    // to a full `boxtree::build`.
    let _ = zgui_layout::boxtree::retire(&mut fixture.document, fixture.root);
    (fixture, store)
}

fn list_element(fixture: &Fixture) -> zgui_dom::NodeIndex {
    fixture
        .document
        .store()
        .core(fixture.root)
        .first_child()
        .expect("list element")
}

fn list_box(store: &LayoutStore) -> zgui_layout::BoxKey {
    let root = store.root().expect("root box");
    store.node(root).children[0]
}

/// Verifies that every indexed fragment's `HitOrder` increases strictly in CSS paint order.
fn assert_hit_follows_paint(store: &LayoutStore, frame: &Frame) {
    assert!(frame.hit.is_consistent(), "hit forest/entry count mismatch");
    let root = store.root().expect("root box");
    let mut previous = None;
    for key in zgui_layout::fragment::stacking::paint_order(store, root) {
        for &frag in store.fragments_of_box(key) {
            let Some(order) = frame.hit.order_of(frag) else {
                continue;
            };
            if let Some(last) = previous {
                assert!(
                    order > last,
                    "hit order regressed or collided: {order} after {last} for box {key:?}"
                );
            }
            previous = Some(order);
        }
    }
}

#[test]
fn cold_build_1k_5k_10k_bypasses_incremental_writes_and_preserves_hit_order() {
    let _guard = exclusive();
    for &n in &[1_000usize, 5_000, 10_000] {
        let (_fixture, mut store) = flat_tree(n);
        let mut content = measurer();
        lay_out_only(&mut store, &mut content, 400.0, 800.0);
        let root = store.root().expect("root");
        let mut frame = Frame::new();

        let _ = take_next_indexed_probes();
        let before = counter::snapshot();
        fragments(&mut frame, &mut store, root, &mut Everything);
        let delta = before.delta(&counter::snapshot());
        let probes = take_next_indexed_probes();

        assert_eq!(
            delta.hit_index_rebuilds, 1,
            "cold build at N={n} must run one bulk rebuild"
        );
        assert_eq!(
            delta.hit_entries_updated, 0,
            "cold build at N={n} must bypass dead-weight incremental hit writes before rebuild"
        );
        assert_eq!(
            probes, 0,
            "cold build at N={n} must skip sibling hit-order probes while rebuild is latched"
        );
        assert_eq!(frame.hit.len(), n + 2);
        assert_hit_follows_paint(&store, &frame);

        let list = list_box(&store);
        let children = &store.node(list).children;
        for &row_index in &[0, n / 2, n - 1] {
            let row_frag = store.fragments_of_box(children[row_index])[0];
            let y = row_index as f32 * 20.0 + 10.0;
            let hits = frame.hit.hit(
                Point::new(DevicePx(50.0), DevicePx(y)),
                &frame.clips,
                &frame.spatial,
            );
            assert_eq!(
                hits.first().copied(),
                Some(row_frag),
                "topmost hit mismatch for row {row_index} at N={n}"
            );
        }
    }
}

#[test]
fn bulk_tail_append_latches_rebuild_with_zero_incremental_writes_and_probes() {
    let _guard = exclusive();
    let n = 10_000usize;
    let append_count = 5_000usize;
    let (mut fixture, mut store) = flat_tree(n);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    let list_el = list_element(&fixture);
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for _ in 0..append_count {
            let row = edit.create_element(ElementName::new("row"));
            edit.insert_before(list_el, row, None);
        }
    });
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");

    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let delta = before.delta(&counter::snapshot());
    let probes = take_next_indexed_probes();

    assert_eq!(
        delta.hit_index_rebuilds, 1,
        "bulk append above CHURN_FRACTION must trigger one bulk rebuild"
    );
    assert_eq!(
        delta.hit_entries_updated, 0,
        "bulk append latched by expect_births must bypass incremental writes"
    );
    assert_eq!(probes, 0, "rebuild-latched pass must skip sibling probes");
    assert_eq!(frame.hit.len(), n + append_count + 2);
    assert_hit_follows_paint(&store, &frame);
}

#[test]
fn incremental_tail_append_and_mid_insert_stay_linear_at_10k() {
    let _guard = exclusive();
    let n = 10_000usize;
    let (mut fixture, mut store) = flat_tree(n);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    // 1. Incremental tail append (15 rows fit within gap halving and below churn limit -> 0 rebuilds).
    let list_el = list_element(&fixture);
    let tail_add = 15usize;
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for _ in 0..tail_add {
            let row = edit.create_element(ElementName::new("row"));
            edit.insert_before(list_el, row, None);
        }
    });
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");

    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let tail_delta = before.delta(&counter::snapshot());
    let tail_probes = take_next_indexed_probes();

    assert_eq!(
        tail_delta.hit_index_rebuilds, 0,
        "incremental tail append within gap budget must not rebuild"
    );
    assert!(
        tail_probes <= 20_000,
        "incremental tail append probed {tail_probes} siblings (expected <= 20_000)"
    );
    assert_eq!(frame.hit.len(), n + tail_add + 2);
    assert_hit_follows_paint(&store, &frame);

    // 2. Incremental mid-insert of 15 rows before index 5,000 (15 < 20-bit ORDER_STRIDE halving -> 0 rebuilds).
    let mid_add = 15usize;
    let anchor = {
        let mut cursor = fixture
            .document
            .store()
            .core(list_el)
            .first_child()
            .expect("first row");
        for _ in 0..5_000 {
            cursor = fixture
                .document
                .store()
                .core(cursor)
                .next_sibling()
                .expect("mid row");
        }
        cursor
    };
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for _ in 0..mid_add {
            let row = edit.create_element(ElementName::new("row"));
            edit.insert_before(list_el, row, Some(anchor));
        }
    });
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");

    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let mid_delta = before.delta(&counter::snapshot());
    let mid_probes = take_next_indexed_probes();

    assert_eq!(
        mid_delta.hit_index_rebuilds, 0,
        "incremental mid-insert within ORDER_STRIDE gap must not rebuild"
    );
    assert!(
        mid_probes <= 20_000,
        "incremental mid-insert probed {mid_probes} siblings (expected <= 20_000)"
    );
    assert_eq!(frame.hit.len(), n + tail_add + mid_add + 2);
    assert_hit_follows_paint(&store, &frame);

    let list = list_box(&store);
    let children = &store.node(list).children;
    let before_mid_order = frame
        .hit
        .order_of(store.fragments_of_box(children[4_999])[0])
        .expect("row before mid");
    let first_inserted_order = frame
        .hit
        .order_of(store.fragments_of_box(children[5_000])[0])
        .expect("first inserted row");
    let last_inserted_order = frame
        .hit
        .order_of(store.fragments_of_box(children[5_000 + mid_add - 1])[0])
        .expect("last inserted row");
    let after_mid_order = frame
        .hit
        .order_of(store.fragments_of_box(children[5_000 + mid_add])[0])
        .expect("shifted anchor row");
    assert!(before_mid_order < first_inserted_order);
    assert!(first_inserted_order < last_inserted_order);
    assert!(last_inserted_order < after_mid_order);

    // 3. Mid-insert of 500 rows (below expect_births threshold, exhausts 20-bit gap mid-pass):
    // must latch rebuild once gap closes, stay <= 20_000 probes, and preserve exact paint order.
    let burst_add = 500usize;
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for _ in 0..burst_add {
            let row = edit.create_element(ElementName::new("row"));
            edit.insert_before(list_el, row, Some(anchor));
        }
    });
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");

    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let burst_delta = before.delta(&counter::snapshot());
    let burst_probes = take_next_indexed_probes();

    assert_eq!(burst_delta.hit_index_rebuilds, 1);
    assert!(
        burst_probes <= 20_000,
        "burst mid-insert probed {burst_probes} siblings (expected <= 20_000)"
    );
    assert_eq!(frame.hit.len(), n + tail_add + mid_add + burst_add + 2);
    assert_hit_follows_paint(&store, &frame);
}

#[test]
fn empty_hit_subtrees_between_old_siblings_stay_linear_and_preserve_order() {
    let _guard = exclusive();
    // 10,000 flat rows; evict rows 500..1,500 from the hit index (1,000 <= 9,002 / 4 so no
    // rebuild triggers) and refresh them with `Dirty::REFRAGMENT` only so their stored
    // `subtree_order` becomes `(HitOrder::MAX, 0)`. Then insert 10 new rows at index 500 so the
    // forward-only cursor scans across all 1,000 empty-hit subtrees once to find row 1,500.
    let n = 10_000usize;
    let empty_gap = 1_000usize;
    let (mut fixture, mut store) = flat_tree(n);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    let root_key = store.node(root).source.expect("root source");
    let list = list_box(&store);
    let list_key = store.node(list).source.expect("list source");
    let mut gap_keys = Vec::with_capacity(empty_gap + 1);
    gap_keys.push(list_key);
    for &child in &store.node(list).children[500..500 + empty_gap] {
        for &frag in store.fragments_of_box(child) {
            frame.hit.remove(frag);
        }
        gap_keys.push(store.node(child).source.expect("gap row source"));
    }
    assert!(
        !frame.hit.should_rebuild(),
        "removing {empty_gap} entries from {n} must stay below CHURN_FRACTION"
    );
    let mut clear_order = ContainerAndChildren {
        container: root_key,
        children: gap_keys,
        child_bits: Dirty::REFRAGMENT,
    };
    fragments(&mut frame, &mut store, root, &mut clear_order);
    assert_eq!(frame.hit.len(), n + 2 - empty_gap);

    let list_el = list_element(&fixture);
    let gap_anchor = {
        let mut cursor = fixture
            .document
            .store()
            .core(list_el)
            .first_child()
            .expect("first child");
        for _ in 0..500 {
            cursor = fixture
                .document
                .store()
                .core(cursor)
                .next_sibling()
                .expect("gap start");
        }
        cursor
    };
    let inserted = 10usize;
    let new_indices = fixture.edit_and_sync_boxes(&mut store, |edit| {
        let mut created = Vec::with_capacity(inserted);
        for _ in 0..inserted {
            let row = edit.create_element(ElementName::new("zero_advance"));
            edit.insert_before(list_el, row, Some(gap_anchor));
            created.push(row);
        }
        created
    });
    let mut dirty_children = Vec::with_capacity(inserted + 1);
    dirty_children.push(list_key);
    for &idx in &new_indices {
        dirty_children.push(fixture.document.store().key_of(idx));
    }
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");

    let mut dirty = ContainerAndChildren {
        container: root_key,
        children: dirty_children,
        child_bits: Dirty::RELAYOUT | Dirty::REFRAGMENT | Dirty::REHIT,
    };
    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut dirty);
    let delta = before.delta(&counter::snapshot());
    let probes = take_next_indexed_probes();

    assert_eq!(
        delta.hit_index_rebuilds, 0,
        "inserting 10 rows before a {empty_gap}-sibling empty-hit gap must stay incremental"
    );
    assert!(
        probes <= 20_000,
        "empty-hit gap probed {probes} siblings (expected <= 20_000)"
    );
    assert_eq!(frame.hit.len(), n + 2 - empty_gap + inserted);
    assert_hit_follows_paint(&store, &frame);

    let list = list_box(&store);
    let children = &store.node(list).children;
    let lead_last = frame
        .hit
        .order_of(store.fragments_of_box(children[499])[0])
        .expect("last leading row");
    let inserted_first = frame
        .hit
        .order_of(store.fragments_of_box(children[500])[0])
        .expect("first inserted row");
    let inserted_last = frame
        .hit
        .order_of(store.fragments_of_box(children[500 + inserted - 1])[0])
        .expect("last inserted row");
    let trail_first = frame
        .hit
        .order_of(store.fragments_of_box(children[500 + inserted + empty_gap])[0])
        .expect("first trailing indexed row after the empty-hit gap");
    assert!(lead_last < inserted_first);
    assert!(inserted_first < inserted_last);
    assert!(inserted_last < trail_first);

    // Verify the topmost newly inserted row (the last one stacked at y = 500 * 20) answers hits.
    let last_new_frag = store.fragments_of_box(children[500 + inserted - 1])[0];
    let hit = frame.hit.hit(
        Point::new(DevicePx(50.0), DevicePx(500.0 * 20.0 + 10.0)),
        &frame.clips,
        &frame.spatial,
    );
    assert_eq!(hit.first().copied(), Some(last_new_frag));
}

#[test]
fn post_scroll_first_click_matches_fresh_rebuild_oracle() {
    let _guard = exclusive();
    let n = 1_000usize;
    let rows: Vec<Element> = (0..n).map(|_| Element::new("row")).collect();
    let mut fixture = Fixture::new(
        Element::new("root").children(rows),
        "root { display: block; width: 400px; height: 200px; overflow-y: scroll }
         row { display: block; height: 20px }",
    );
    let mut store = fixture.box_tree();
    let _ = zgui_layout::boxtree::retire(&mut fixture.document, fixture.root);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 200.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    // Scroll down 4,000px (200 rows) and immediately query first-click hits with no extra pass.
    let root_node = store.node(root).source.expect("root source");
    let scrolled_to = frame.scroll.scroll_to(
        &store,
        root_node,
        Point::new(DevicePx(0.0), DevicePx(4_000.0)),
    );
    assert_eq!(scrolled_to.y.0, 4_000.0);
    let mut dirty = Scrolled { node: root_node };
    fragments(&mut frame, &mut store, root, &mut dirty);

    let mut oracle = HitIndex::new();
    oracle.rebuild(&mut store, 1.0);

    let root_frag = store.fragments_of_box(root)[0];
    let children = &store.node(root).children;
    for &(viewport_y, expected_row) in &[(10.0, 200), (50.0, 202), (110.0, 205), (190.0, 209)] {
        let click = Point::new(DevicePx(50.0), DevicePx(viewport_y));
        let actual = frame.hit.hit(click, &frame.clips, &frame.spatial);
        let expected = oracle.hit(click, &frame.clips, &frame.spatial);
        assert_eq!(
            actual, expected,
            "post-scroll first click at y={viewport_y} diverged from fresh rebuild oracle"
        );
        let row_frag = store.fragments_of_box(children[expected_row])[0];
        assert_eq!(
            actual.as_slice(),
            &[row_frag, root_frag],
            "post-scroll first click at y={viewport_y} did not hit row {expected_row}"
        );
    }

    // Append 500 rows while scrolled and verify post-append first-click hit parity too.
    let root_el = fixture.root;
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for _ in 0..500 {
            let row = edit.create_element(ElementName::new("row"));
            edit.insert_before(root_el, row, None);
        }
    });
    lay_out_only(&mut store, &mut content, 400.0, 200.0);
    let root = store.root().expect("root");
    fragments(&mut frame, &mut store, root, &mut Unstacked);

    let mut oracle_after = HitIndex::new();
    oracle_after.rebuild(&mut store, 1.0);
    for &viewport_y in &[10.0, 70.0, 150.0, 190.0] {
        let click = Point::new(DevicePx(50.0), DevicePx(viewport_y));
        assert_eq!(
            frame.hit.hit(click, &frame.clips, &frame.spatial),
            oracle_after.hit(click, &frame.clips, &frame.spatial),
            "post-scroll append first click at y={viewport_y} diverged from oracle"
        );
    }
}

#[test]
fn same_parent_overlapping_sibling_reorder_relabels_hit_order_without_restack_dirty() {
    let _guard = exclusive();
    // Two overlapping siblings (`zero_advance` gives 20px height with -20px bottom margin, so both
    // cover y in 0..20). Initially [A, B] paints B on top of A; splicing [B, A] without
    // `Dirty::RESTACK` must detect the `subtree_order` inversion and flip the topmost hit to A.
    let mut fixture = Fixture::new(
        Element::new("root").children(vec![Element::new("list").children(vec![
            Element::new("zero_advance"),
            Element::new("zero_advance"),
        ])]),
        "root, list { display: block; width: 400px }
         zero_advance { display: block; height: 20px; margin-bottom: -20px }",
    );
    let mut store = fixture.box_tree();
    let _ = zgui_layout::boxtree::retire(&mut fixture.document, fixture.root);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 200.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    let list = list_box(&store);
    let box_a = store.node(list).children[0];
    let box_b = store.node(list).children[1];
    let frag_a = store.fragments_of_box(box_a)[0];
    let frag_b = store.fragments_of_box(box_b)[0];
    let probe = Point::new(DevicePx(50.0), DevicePx(10.0));
    assert_eq!(
        frame
            .hit
            .hit(probe, &frame.clips, &frame.spatial)
            .first()
            .copied(),
        Some(frag_b),
        "B starts second in paint order and must win overlapping hit before reorder"
    );

    let list_el = list_element(&fixture);
    let first_el = fixture
        .document
        .store()
        .core(list_el)
        .first_child()
        .expect("first child");
    let second_el = fixture
        .document
        .store()
        .core(first_el)
        .next_sibling()
        .expect("second child");
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        edit.insert_before(list_el, second_el, Some(first_el));
    });
    assert_eq!(
        store.node(list).children,
        vec![box_b, box_a],
        "children::splice must keep existing BoxKeys while reversing sibling order"
    );

    lay_out_only(&mut store, &mut content, 400.0, 200.0);
    let root = store.root().expect("root");
    let before = counter::snapshot();
    let generation = frame.hit.generation();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let delta = before.delta(&counter::snapshot());

    assert_eq!(delta.hit_index_rebuilds, 0);
    assert!(
        frame.hit.generation() > generation,
        "stationary pointers must re-query"
    );
    assert_hit_follows_paint(&store, &frame);
    assert_eq!(
        frame
            .hit
            .hit(probe, &frame.clips, &frame.spatial)
            .first()
            .copied(),
        Some(frag_a),
        "A is now second in paint order and must win overlapping hit after reorder"
    );

    // Explicit stacking changes still go through the full rebuild path, even on a
    // permutation that otherwise fits in the existing order space.
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        edit.insert_before(list_el, first_el, Some(second_el));
    });
    lay_out_only(&mut store, &mut content, 400.0, 200.0);
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Everything);
    assert_eq!(before.delta(&counter::snapshot()).hit_index_rebuilds, 1);
    assert_eq!(
        frame.hit.hit(probe, &frame.clips, &frame.spatial).first(),
        Some(&frag_b)
    );
}

#[test]
fn disjoint_row_permutation_then_birth_and_transform_match_cold_hits() {
    let _guard = exclusive();
    const ROWS: usize = 32;
    let rows = (0..ROWS)
        .map(|i| {
            Element::new("row").children((0..i % 3 + 1).map(|_| Element::new("piece")).collect())
        })
        .collect();
    let mut fixture = Fixture::new(
        Element::new("root").children(vec![Element::new("list").children(rows)]),
        "root, list, row, piece { display: block }
         row { height: 24px }
         piece { width: 60px; height: 6px }
         .overlap { transform: translateY(-36px) }",
    );
    let mut store = fixture.box_tree();
    let _ = zgui_layout::boxtree::retire(&mut fixture.document, fixture.root);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 900.0);
    let root = store.root().expect("root");
    let list = list_box(&store);
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);
    let old_boxes = store.node(list).children.clone();
    let list_el = list_element(&fixture);
    let mut next = fixture.document.store().core(list_el).first_child();
    let mut row_elements = Vec::new();
    while let Some(row) = next {
        row_elements.push(row);
        next = fixture.document.store().core(row).next_sibling();
    }
    let list_node = fixture.document.store().key_of(list_el);
    let mut list_dirty = ContainerAndChildren {
        container: list_node,
        children: Vec::new(),
        child_bits: Dirty::empty(),
    };
    let probe = |at| Point::new(DevicePx(10.0), DevicePx(at));
    let assert_cold_hits = |fixture: &Fixture, store: &LayoutStore, frame: &Frame| {
        assert_hit_follows_paint(store, frame);
        let mut cold = fixture.box_tree();
        lay_out_only(&mut cold, &mut measurer(), 400.0, 900.0);
        let mut oracle = Frame::new();
        let root = cold.root().expect("cold root");
        fragments(&mut oracle, &mut cold, root, &mut Everything);
        let hits = |store: &LayoutStore, frame: &Frame, at| {
            frame
                .hit
                .hit(probe(at), &frame.clips, &frame.spatial)
                .into_iter()
                .map(|frag| zgui_layout::fragment::hit::element_of(store, frag))
                .collect::<Vec<_>>()
        };
        for y in (0..(ROWS + 1) * 24).step_by(6) {
            let y = y as f32 + 3.0;
            assert_eq!(
                hits(store, frame, y),
                hits(&cold, &oracle, y),
                "hit order at y={y}"
            );
        }
    };

    // Keep a prefix and suffix so the span has indexed neighbours at both ends.
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for &row in row_elements[2..ROWS - 1].iter().rev() {
            edit.insert_before(list_el, row, Some(row_elements[1]));
        }
    });
    let mut expected = old_boxes.clone();
    expected[1..ROWS - 1].reverse();
    assert_eq!(store.node(list).children, expected);
    lay_out_only(&mut store, &mut content, 400.0, 900.0);
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut list_dirty);
    assert_eq!(
        before.delta(&counter::snapshot()).hit_index_rebuilds,
        0,
        "permutation"
    );
    assert_cold_hits(&fixture, &store, &frame);

    // New paint order at the top: [prefix, B, newborn, A, ...]. A later transform
    // brings A over B, so the ranking of previously disjoint rows now decides the hit.
    let row_a = row_elements[ROWS - 3];
    let row_b = row_elements[ROWS - 2];
    let newborn = fixture.edit_and_sync_boxes(&mut store, |edit| {
        let row = edit.create_element(ElementName::new("row"));
        edit.insert_before(list_el, row, Some(row_a));
        row
    });
    lay_out_only(&mut store, &mut content, 400.0, 900.0);
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut list_dirty);
    assert_eq!(
        before.delta(&counter::snapshot()).hit_index_rebuilds,
        0,
        "birth between relabelled rows"
    );
    assert_cold_hits(&fixture, &store, &frame);

    let key_a = fixture.document.store().key_of(row_a);
    let key_b = fixture.document.store().key_of(row_b);
    let key_newborn = fixture.document.store().key_of(newborn);
    fixture.edit_restyle_and_patch(&mut store, |edit| {
        edit.add_class(row_a, zgui_interned::ClassName::new("overlap"));
    });
    list_dirty.children.push(key_a);
    list_dirty.child_bits = Dirty::REFRAGMENT | Dirty::REHIT;
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut list_dirty);
    assert_eq!(
        before.delta(&counter::snapshot()).hit_index_rebuilds,
        0,
        "transform tick"
    );
    for (y, behind) in [(39.0, key_b), (51.0, key_newborn)] {
        let hits = frame.hit.hit(probe(y), &frame.clips, &frame.spatial);
        let mut rows = hits
            .into_iter()
            .filter_map(|frag| store.fragment(frag)?.node)
            .filter(|node| [key_a, key_b, key_newborn].contains(node));
        assert_eq!(
            rows.next(),
            Some(key_a),
            "later-painted translated row wins at y={y}"
        );
        assert_eq!(
            rows.next(),
            Some(behind),
            "earlier sibling is still under it at y={y}"
        );
    }
    assert_cold_hits(&fixture, &store, &frame);
}

#[test]
fn shrink_only_bulk_delete_pre_latches_hit_rebuild_with_zero_incremental_writes() {
    let _guard = exclusive();
    // 3,000 rows -> 3,002 indexed fragments. Deleting 750 rows retires 750 fragments:
    // 750 <= 3,002 / 4 (750) at entry, yet post-removal 750 > (3,002 - 750) / 4 (563) crosses
    // `CHURN_FRACTION`. `expect_retirements` must pre-latch the rebuild before `Pass::visit`
    // carries the 2,250 surviving shifted siblings.
    let n = 3_000usize;
    let delete_count = 750usize;
    let (mut fixture, mut store) = flat_tree(n);
    let mut content = measurer();
    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");
    let mut frame = Frame::new();
    fragments(&mut frame, &mut store, root, &mut Everything);

    let list_el = list_element(&fixture);
    let victims: Vec<zgui_dom::NodeIndex> = {
        let mut out = Vec::with_capacity(delete_count);
        let mut cursor = fixture.document.store().core(list_el).first_child();
        while let Some(node) = cursor {
            if out.len() == delete_count {
                break;
            }
            out.push(node);
            cursor = fixture.document.store().core(node).next_sibling();
        }
        out
    };
    fixture.edit_and_sync_boxes(&mut store, |edit| {
        for victim in victims {
            edit.remove(victim);
        }
    });

    lay_out_only(&mut store, &mut content, 400.0, 800.0);
    let root = store.root().expect("root");
    let _ = take_next_indexed_probes();
    let before = counter::snapshot();
    fragments(&mut frame, &mut store, root, &mut Unstacked);
    let delta = before.delta(&counter::snapshot());
    let probes = take_next_indexed_probes();

    assert_eq!(
        delta.hit_index_rebuilds, 1,
        "shrink-only delete crossing post-removal CHURN_FRACTION must run one bulk rebuild"
    );
    assert_eq!(
        delta.hit_entries_updated, 0,
        "expect_retirements must pre-latch before Pass::visit carries surviving siblings"
    );
    assert_eq!(
        probes, 0,
        "rebuild-latched shrink pass must skip sibling probes"
    );
    assert_eq!(frame.hit.len(), n - delete_count + 2);
    assert_hit_follows_paint(&store, &frame);
}
