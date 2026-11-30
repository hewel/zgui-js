//! One [`ReplacedContent`] source for the document, multiplexing every owner of outside content.
//!
//! The document takes exactly one intrinsic-sizing source, and more than one thing in a window
//! owns content the document cannot see: decoded images are one owner, embedded surfaces another.
//! Each owner writes the intrinsics of *its* nodes into its own [`IntrinsicTable`]; the mux is the
//! one object installed on the document, and it answers with the first table that knows the node.
//!
//! Presence is the tie-break, not the value: a node belongs to whichever owner filed it, even
//! while that owner's honest answer is still [`Intrinsic::default()`] — an image before its
//! decode lands is *known and unsized*, which is a different thing from unknown.
//!
//! Everything here is `Send + Sync` because the trait demands it: intrinsics are read from layout
//! workers. Writes happen between frames, so the locks are never contended for long.

pub use zgui_dom::host::replaced::{IntrinsicTable, ReplacedMux};

#[cfg(test)]
use zgui_dom::host::replaced::{Intrinsic, ReplacedContent, ReplacedId};


#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use zgui_arena::{DomainId, Generation};
    use zgui_dom::NodeKey;

    use super::*;

    fn id(n: u32) -> ReplacedId {
        ReplacedId::new(NodeKey::new(n, Generation::FIRST, DomainId::FIRST))
    }

    #[test]
    fn the_first_table_that_knows_the_node_answers() {
        let images = IntrinsicTable::new();
        let surfaces = IntrinsicTable::new();
        let mux = ReplacedMux::new(vec![Arc::clone(&images), Arc::clone(&surfaces)]);

        let filed = Intrinsic {
            ratio: Some(2.0),
            ..Intrinsic::default()
        };
        surfaces.set(id(1), filed);
        assert_eq!(mux.intrinsic(id(1)).ratio, Some(2.0));
        assert_eq!(mux.intrinsic(id(2)), Intrinsic::default());
    }

    #[test]
    fn filing_nothing_is_still_a_claim_and_removal_withdraws_it() {
        let images = IntrinsicTable::new();
        images.set(id(3), Intrinsic::default());
        assert_eq!(images.get(id(3)), Some(Intrinsic::default()));
        images.remove(id(3));
        assert_eq!(images.get(id(3)), None);
    }
}
