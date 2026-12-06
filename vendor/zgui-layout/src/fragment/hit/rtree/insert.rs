//! Putting one entry in, and the splits that follow when a node fills up.

use smallvec::SmallVec;
use zgui_geom::{Device, DevicePx, Rect};

use crate::fragment::FragKey;
use crate::fragment::hit::rtree::home::Homes;
use crate::fragment::hit::rtree::node::{ChildIndices, Kind, NODE_INLINE, Node, split};
use crate::fragment::hit::rtree::{MAX_ENTRIES, RTree, area, envelope_of};

/// Inserts into one subtree, returning a new sibling if that subtree had to split.
///
/// Every node the descent passes through takes the new rectangle into its envelope on the way down,
/// so the hierarchy above the entry contains it before the entry is written.
pub(crate) fn into(
    tree: &mut RTree,
    at: usize,
    key: FragKey,
    bounds: Rect<DevicePx, Device>,
    homes: &mut Homes,
) -> Option<usize> {
    tree.nodes[at].envelope = tree.nodes[at].envelope.union(bounds);
    if tree.nodes[at].is_leaf() {
        return into_leaf(tree, at, key, bounds, homes);
    }
    let chosen = choose(tree, at, bounds);
    let sibling = into(tree, chosen, key, bounds, homes)?;
    adopt(tree, at, sibling);
    let full = tree.nodes[at]
        .children()
        .is_some_and(|children| children.len() > MAX_ENTRIES);
    if !full {
        return None;
    }
    Some(divide_children(tree, at))
}

/// Writes one entry into a leaf, dividing it when it overflows.
fn into_leaf(
    tree: &mut RTree,
    at: usize,
    key: FragKey,
    bounds: Rect<DevicePx, Device>,
    homes: &mut Homes,
) -> Option<usize> {
    let entries = tree.nodes[at]
        .leaf_entries_mut()
        .expect("into_leaf called on a leaf node");
    entries.push((key, bounds));
    let overflowed = entries.len() > MAX_ENTRIES;
    tree.file(key, at, homes);
    if !overflowed {
        return None;
    }
    let Kind::Leaf(taken) = core::mem::take(&mut tree.nodes[at].kind) else {
        unreachable!("into_leaf called on a leaf node");
    };
    let (kept, moved) = split(taken, |entry| entry.1);
    tree.nodes[at].envelope = envelope_of(kept.iter().map(|entry| entry.1));
    tree.nodes[at].kind = Kind::Leaf(kept);
    let envelope = envelope_of(moved.iter().map(|entry| entry.1));
    let sibling = tree.nodes.len();
    // The entries that left have a new home, and an entry filed under the wrong leaf is one that
    // can never be found again by name — which is a rectangle answering hits for ever.
    for &(moved_key, _) in &moved {
        tree.file(moved_key, sibling, homes);
    }
    let pushed = tree.push(Node::leaves(moved, envelope));
    debug_assert_eq!(pushed, sibling);
    Some(sibling)
}

/// Hangs a new sibling below one node.
fn adopt(tree: &mut RTree, at: usize, sibling: usize) {
    tree.nodes[sibling].parent = Some(at);
    if let Kind::Internal(children) = &mut tree.nodes[at].kind {
        children.push(sibling);
    }
}

/// Divides an overfull interior node, returning the half that left.
fn divide_children(tree: &mut RTree, at: usize) -> usize {
    let Kind::Internal(taken) = core::mem::take(&mut tree.nodes[at].kind) else {
        unreachable!("an internal node has children");
    };
    let envelopes: SmallVec<[(usize, Rect<DevicePx, Device>); NODE_INLINE]> = taken
        .into_iter()
        .map(|index| (index, tree.nodes[index].envelope))
        .collect();
    let (kept, moved) = split(envelopes, |entry| entry.1);
    tree.nodes[at].envelope = envelope_of(kept.iter().map(|entry| entry.1));
    tree.nodes[at].kind = Kind::Internal(kept.into_iter().map(|entry| entry.0).collect());
    let envelope = envelope_of(moved.iter().map(|entry| entry.1));
    let moved_children: ChildIndices = moved.into_iter().map(|entry| entry.0).collect();
    let sibling = tree.nodes.len();
    for &child in &moved_children {
        tree.nodes[child].parent = Some(sibling);
    }
    let pushed = tree.push(Node::internal(moved_children, envelope));
    debug_assert_eq!(pushed, sibling);
    sibling
}

/// The child whose rectangle grows least by taking `bounds`.
fn choose(tree: &RTree, at: usize, bounds: Rect<DevicePx, Device>) -> usize {
    let children = tree.nodes[at]
        .children()
        .expect("an internal node has children");
    let mut best = children[0];
    let mut best_growth = f32::INFINITY;
    let mut best_area = f32::INFINITY;
    for &child in children {
        let envelope = tree.nodes[child].envelope;
        let held = area(envelope);
        let growth = area(envelope.union(bounds)) - held;
        if growth < best_growth || (growth == best_growth && held < best_area) {
            best = child;
            best_growth = growth;
            best_area = held;
        }
    }
    best
}
