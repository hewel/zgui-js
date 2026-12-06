//! One node of the hierarchy, and how a full one is divided.

use smallvec::{SmallVec, smallvec};
use zgui_geom::{Device, DevicePx, Rect};

use crate::fragment::FragKey;
use crate::fragment::hit::rtree::{MAX_ENTRIES, MIN_ENTRIES};

/// Inline slot count per node: [`MAX_ENTRIES`] plus one transient overflow slot for the entry
/// pushed immediately before a split so leaves and internal nodes never spill to the heap.
pub(crate) const NODE_INLINE: usize = MAX_ENTRIES + 1;

/// Inline storage for a leaf node's entries.
pub(crate) type LeafEntries = SmallVec<[(FragKey, Rect<DevicePx, Device>); NODE_INLINE]>;

/// Inline storage for an internal node's child indices.
pub(crate) type ChildIndices = SmallVec<[usize; NODE_INLINE]>;

/// The payload of one node: either leaf entries or interior child indices.
#[derive(Debug)]
pub(crate) enum Kind {
    /// A leaf holding fragment entries directly.
    Leaf(LeafEntries),
    /// An interior node holding child node indices.
    Internal(ChildIndices),
}

impl Default for Kind {
    fn default() -> Self {
        Self::Leaf(SmallVec::new())
    }
}

/// One node: either a leaf holding entries, or an interior node holding other nodes.
///
/// The link to the node above is stored as well as the links down, because an entry is found by
/// name rather than by searching for its rectangle: knowing which leaf holds it is only half an
/// answer, and the envelopes on the way back to the root are the other half.
#[derive(Debug, Default)]
pub(crate) struct Node {
    /// The rectangle containing everything below this node.
    pub(crate) envelope: Rect<DevicePx, Device>,
    /// Leaf entries or interior child indices, stored inline to avoid per-node heap allocations.
    pub(crate) kind: Kind,
    /// The node this one hangs below, which the root has none of.
    pub(crate) parent: Option<usize>,
}

impl Node {
    /// A leaf holding one entry.
    pub(crate) fn leaf(key: FragKey, bounds: Rect<DevicePx, Device>) -> Self {
        Self {
            envelope: bounds,
            kind: Kind::Leaf(smallvec![(key, bounds)]),
            parent: None,
        }
    }

    /// An interior node over the given children.
    pub(crate) fn internal(children: ChildIndices, envelope: Rect<DevicePx, Device>) -> Self {
        Self {
            envelope,
            kind: Kind::Internal(children),
            parent: None,
        }
    }

    /// A leaf holding the given entries.
    pub(crate) fn leaves(entries: LeafEntries, envelope: Rect<DevicePx, Device>) -> Self {
        Self {
            envelope,
            kind: Kind::Leaf(entries),
            parent: None,
        }
    }

    /// Whether this node is a leaf.
    pub(crate) fn is_leaf(&self) -> bool {
        matches!(self.kind, Kind::Leaf(_))
    }

    /// The leaf's entries, if this node is a leaf.
    pub(crate) fn leaf_entries(&self) -> Option<&[(FragKey, Rect<DevicePx, Device>)]> {
        match &self.kind {
            Kind::Leaf(entries) => Some(entries),
            Kind::Internal(_) => None,
        }
    }

    /// Mutable access to the leaf's entries, if this node is a leaf.
    pub(crate) fn leaf_entries_mut(&mut self) -> Option<&mut LeafEntries> {
        match &mut self.kind {
            Kind::Leaf(entries) => Some(entries),
            Kind::Internal(_) => None,
        }
    }

    /// The interior node's child indices, if this node is internal.
    pub(crate) fn children(&self) -> Option<&[usize]> {
        match &self.kind {
            Kind::Leaf(_) => None,
            Kind::Internal(children) => Some(children),
        }
    }

    /// Where in this leaf one entry sits, if it is here at all.
    pub(crate) fn slot_of(&self, key: FragKey) -> Option<usize> {
        match &self.kind {
            Kind::Leaf(entries) => entries.iter().position(|entry| entry.0 == key),
            Kind::Internal(_) => None,
        }
    }

    /// Whether the node holds nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        match &self.kind {
            Kind::Leaf(entries) => entries.is_empty(),
            Kind::Internal(children) => children.is_empty(),
        }
    }
}

/// Divides a full node's contents into two groups.
///
/// The rule is the linear one: take the two members furthest apart on whichever axis they are most
/// spread along as the seeds, then give every other member to whichever group its rectangle
/// enlarges less. It is chosen over the quadratic rule deliberately — the quadratic one considers
/// every pair and buys a slightly tighter tree, and with eight entries per node the difference is
/// not measurable while the cost is.
///
/// Neither group is ever left below [`MIN_ENTRIES`]: a split that put one member on one side and
/// the rest on the other would make the tree a list.
pub(crate) fn split<T>(
    mut members: SmallVec<[T; NODE_INLINE]>,
    bounds_of: impl Fn(&T) -> Rect<DevicePx, Device>,
) -> (SmallVec<[T; NODE_INLINE]>, SmallVec<[T; NODE_INLINE]>) {
    let (first, second) = seeds(&members, &bounds_of);
    let moved_member = members.remove(first.max(second));
    let kept_member = members.remove(first.min(second));

    let mut kept_envelope = bounds_of(&kept_member);
    let mut moved_envelope = bounds_of(&moved_member);
    let mut kept = SmallVec::new();
    kept.push(kept_member);
    let mut moved = SmallVec::new();
    moved.push(moved_member);

    let total = members.len() + 2;
    for member in members {
        let bounds = bounds_of(&member);
        let kept_growth = area(kept_envelope.union(bounds)) - area(kept_envelope);
        let moved_growth = area(moved_envelope.union(bounds)) - area(moved_envelope);
        let remaining = total - kept.len() - moved.len();
        let to_kept = if kept.len() + remaining == MIN_ENTRIES {
            true
        } else if moved.len() + remaining == MIN_ENTRIES {
            false
        } else {
            kept_growth <= moved_growth
        };
        if to_kept {
            kept_envelope = kept_envelope.union(bounds);
            kept.push(member);
        } else {
            moved_envelope = moved_envelope.union(bounds);
            moved.push(member);
        }
    }
    (kept, moved)
}

/// The rectangle containing every one of `rects`, or the empty rectangle if there are none.
pub(crate) fn envelope_of(
    rects: impl IntoIterator<Item = Rect<DevicePx, Device>>,
) -> Rect<DevicePx, Device> {
    let mut held: Option<Rect<DevicePx, Device>> = None;
    for rect in rects {
        held = Some(match held {
            Some(union) => union.union(rect),
            None => rect,
        });
    }
    held.unwrap_or(Rect::ZERO)
}

/// A rectangle's area, which is what "grows least" is measured in.
pub(crate) fn area(rect: Rect<DevicePx, Device>) -> f32 {
    (rect.size.width.0.max(0.0)) * (rect.size.height.0.max(0.0))
}

/// The two members that start the groups: the pair furthest apart along one axis.
fn seeds<T>(members: &[T], bounds_of: &impl Fn(&T) -> Rect<DevicePx, Device>) -> (usize, usize) {
    let mut best = (0usize, 1usize);
    let mut best_distance = f32::NEG_INFINITY;
    for (index, member) in members.iter().enumerate() {
        for (other_index, other) in members.iter().enumerate().skip(index + 1) {
            let one = bounds_of(member);
            let two = bounds_of(other);
            let horizontal = (one.origin.x.0 - two.origin.x.0).abs();
            let vertical = (one.origin.y.0 - two.origin.y.0).abs();
            let distance = horizontal + vertical;
            if distance > best_distance {
                best_distance = distance;
                best = (index, other_index);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use zgui_arena::{ArenaKind, DocumentId, DomainId, Generation, Key};
    use zgui_geom::{DevicePx, Point, Rect, Size};

    use super::{ChildIndices, LeafEntries, NODE_INLINE, Node};
    use crate::fragment::hit::rtree::MAX_ENTRIES;

    #[test]
    fn node_stays_compact_and_inline_through_presplit_overflow() {
        let size = size_of::<Node>();
        assert!(
            size <= 288,
            "inline STR R-tree Node grew unexpectedly to {size} bytes"
        );

        let domain = DomainId::new(DocumentId::FIRST, ArenaKind::new(2).expect("valid arena"));
        let rect = Rect::new(
            Point::new(DevicePx(0.0), DevicePx(0.0)),
            Size::new(DevicePx(10.0), DevicePx(10.0)),
        );
        let mut entries = LeafEntries::new();
        let mut children = ChildIndices::new();
        for index in 0..NODE_INLINE {
            let key = Key::new(index as u32 + 1, Generation::FIRST, domain);
            entries.push((key, rect));
            children.push(index);
        }
        assert_eq!(entries.len(), MAX_ENTRIES + 1);
        assert!(
            !entries.spilled(),
            "leaf entries spilled to heap before split at len {}",
            entries.len()
        );
        assert!(
            !children.spilled(),
            "child indices spilled to heap before split at len {}",
            children.len()
        );
    }
}
