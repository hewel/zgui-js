//! Changing a document that something has already looked at.
//!
//! Every change goes through one API, and the API is a *batch* rather than a set of setters,
//! because a change is only half of what has to happen. The other half is bookkeeping the style
//! engine cannot do for an embedder: recording what the element was before, telling the ancestors
//! there is work below them, deciding how much of the engine's work the change actually needs
//! redone, and — for a change to a child list — working out which *other* children can no longer
//! match what they matched. Every one of those is easy to leave out and silently does nothing when
//! it is left out, so none of them is optional and none of them is exposed separately.
//!
//! ```
//! use zgui_dom::{Document, EverythingMatters, NodeKind};
//! use zgui_interned::{ClassName, ElementName};
//!
//! let mut document = Document::new();
//! let root = document.append(
//!     document.document_index(),
//!     NodeKind::Element,
//!     ElementName::new("root"),
//! );
//!
//! document
//!     .edit(&EverythingMatters, |edit| {
//!         let row = edit.create_element(ElementName::new("li"));
//!         edit.add_class(row, ClassName::new("row"));
//!         edit.insert_before(root, row, None);
//!     })
//!     .expect("the document has not been poisoned");
//!
//! assert_eq!(document.store().core(root).child_count(), 1);
//! assert!(document.take_redraw_request(), "a change asks for the frame that will show it");
//! ```
//!
//! | Module | Contents |
//! |---|---|
//! | [`session`] | the state a document carries so it can be changed through a shared reference |
//! | [`guard`] | opening and closing a batch, including when its body panics |
//! | [`build`] | creating nodes, and linking them in and out |
//! | [`attrs`] | identifiers, classes and attributes |
//! | [`interaction`] | interaction state, and what a view is watching |
//! | [`content`] | text, semantics and imperative properties |
//! | [`style`] | the declarations an element carries of its own |
//! | [`custom_state`] | the states an author named, and the invalidation they bring |
//! | [`listeners`] | which events a node listens for |

pub mod attrs;
pub mod build;
pub mod content;
pub mod custom_state;
pub mod guard;
pub mod interaction;
pub mod listeners;
pub mod session;
pub mod style;

use crate::arena::document::Document;
use crate::arena::store::DocumentStore;
use crate::mutate::edit::guard::{
    BatchGuard, PassiveBatch, PoisonOnUnwind, Poisoned, RcPassiveBatch,
};
use crate::mutate::edit::session::{Batch, EditState};
use crate::mutate::filter::StyleFilter;

/// An open batch of changes to one document.
///
/// Handed to the body of [`Document::edit`] and never held past it. Each method applies one change
/// and everything that change owes; work that only makes sense once — expanding what a change to a
/// child list implies about the other children, handing out the accumulated hints, asking for a
/// frame — happens when the outermost batch closes.
pub struct Edit<'doc> {
    /// The document being changed.
    document: &'doc Document,
    /// Which changes can affect a computed style, answered from the active rule set.
    filter: &'doc dyn StyleFilter,
}

impl<'doc> Edit<'doc> {
    /// The document this batch is changing.
    pub fn document(&self) -> &'doc Document {
        self.document
    }

    /// The store, exclusively, for the duration of one call.
    ///
    /// Re-derived per call and never held across anything that could open a nested batch, which is
    /// what keeps a nested change from invalidating an outer one's borrow.
    fn store(&mut self) -> &mut DocumentStore {
        let document = self.document;
        // SAFETY: the batch guard holds the document's write token, so no other thread is inside a
        // batch; no reference into the store outlives the call that derives it; and the style
        // traversal, which is the only other reader, may not run while a batch is open.
        unsafe { document.store_exclusive() }
    }

    /// The store and the batch scratch together, for the steps that need both.
    fn parts(&mut self) -> (&mut DocumentStore, &mut Batch) {
        let document = self.document;
        // SAFETY: as `store` and `batch`, and the two references are into separate allocations —
        // the store is owned through a pointer of its own and the scratch lives on the document.
        unsafe { (document.store_exclusive(), document.edit_state().batch()) }
    }

    /// Which interaction-state bits any active selector could match `node` on.
    fn watched_states(&mut self, node: crate::id::node_key::NodeIndex) -> stylo_dom::ElementState {
        let filter = self.filter;
        self.store().states_for(node, filter)
    }
}

impl Document {
    /// Applies a batch of changes, maintaining everything the style engine needs to invalidate.
    ///
    /// Takes a shared reference, so a listener may change the document from inside a dispatch that
    /// is itself running inside a batch: a nested call joins the batch already open rather than
    /// starting a second one, and the work owed at the close of a batch runs once, when the
    /// outermost call returns.
    ///
    /// `filter` answers whether a given change can affect any computed style at all. A change it
    /// rejects is applied without recording anything and without entering the style engine. Pass
    /// [`EverythingMatters`](crate::EverythingMatters) when there is no rule set to answer from.
    ///
    /// # Errors
    ///
    /// Returns [`Poisoned`] if an earlier batch on this document panicked. Such a document is left
    /// half-changed, with records describing neither the old state nor the new, and no later change
    /// can repair it.
    ///
    /// # Panics
    ///
    /// Panics if another thread has a batch open on this document.
    #[track_caller]
    pub fn edit<R>(
        &self,
        filter: &dyn StyleFilter,
        body: impl FnOnce(&mut Edit<'_>) -> R,
    ) -> Result<R, Poisoned> {
        let guard = BatchGuard::open(self, core::panic::Location::caller())?;
        let mut edit = Edit {
            document: self,
            filter,
        };
        let outcome =
            zgui_profile::alloc_tag::scope(zgui_profile::alloc_tag::Tag::Dom, || body(&mut edit));
        drop(guard);
        Ok(outcome)
    }

    /// Coalesces any nested [`Document::edit`] calls inside `body` into a single batch close.
    ///
    /// Unlike [`Document::edit`], a `body` that never opens an inner edit causes no invalidation
    /// work and requests no redraw, and an unwind before any inner edit does not poison the
    /// document.
    ///
    /// # Errors
    ///
    /// Returns [`Poisoned`] if an earlier mutating batch on this document panicked.
    ///
    /// # Panics
    ///
    /// Panics if another thread holds the document's write token.
    #[track_caller]
    pub fn batch_writes<R>(&self, body: impl FnOnce() -> R) -> Result<R, Poisoned> {
        let guard = BatchGuard::open_passive(self, core::panic::Location::caller())?;
        let outcome = body();
        drop(guard);
        Ok(outcome)
    }

    /// Opens an imperative passive write-batch guard borrowed from this document.
    ///
    /// Shares exact coalescing, redraw, and poison-on-unwind semantics with
    /// [`Document::batch_writes`], closing automatically when the returned [`PassiveBatch`] drops.
    ///
    /// # Errors
    ///
    /// Returns [`Poisoned`] if an earlier mutating batch on this document panicked.
    ///
    /// # Panics
    ///
    /// Panics if another thread holds the document's write token.
    #[track_caller]
    pub fn begin_passive_batch(&self) -> Result<PassiveBatch<'_>, Poisoned> {
        PassiveBatch::open(self, core::panic::Location::caller())
    }

    /// Opens an owned passive write-batch guard over an `Rc<RefCell<Document>>`.
    ///
    /// Retains a shared `RefCell` borrow for the lifetime of the returned [`RcPassiveBatch`] so
    /// closing on drop cannot fail with a borrow conflict or abort during unwind.
    ///
    /// # Errors
    ///
    /// Returns [`Poisoned`] if an earlier mutating batch on this document panicked.
    ///
    /// # Panics
    ///
    /// Panics if `document` is currently mutably borrowed or another thread holds its write token.
    #[track_caller]
    pub fn begin_rc_passive_batch(
        document: std::rc::Rc<std::cell::RefCell<Self>>,
    ) -> Result<RcPassiveBatch, Poisoned> {
        RcPassiveBatch::open(document, core::panic::Location::caller())
    }

    /// Runs `body`, poisoning this document if it unwinds.
    ///
    /// For work that is not a batch of changes and cannot be resumed either: a style traversal
    /// whose worker panics leaves per-element bookkeeping in a state no later traversal can
    /// interpret, so the document is poisoned and the panic is allowed to continue outwards rather
    /// than being turned into a document that looks usable and is not.
    ///
    /// # Errors
    ///
    /// Returns [`Poisoned`] without running `body` if the document is poisoned already.
    #[track_caller]
    pub fn guarded<R>(&self, body: impl FnOnce() -> R) -> Result<R, Poisoned> {
        if self.is_poisoned() {
            return Err(Poisoned);
        }
        let guard = PoisonOnUnwind {
            document: self,
            entered_at: core::panic::Location::caller(),
            unwinding: std::thread::panicking(),
        };
        let outcome = body();
        drop(guard);
        Ok(outcome)
    }

    /// Whether a batch of changes is open on this thread.
    ///
    /// A change made while this is true joins that batch: its end-of-batch work runs once, when the
    /// outermost call returns.
    pub fn is_editing(&self) -> bool {
        self.edit_state().is_open()
    }

    /// Whether an earlier batch of changes panicked and left this document unusable.
    pub fn is_poisoned(&self) -> bool {
        self.edit_state().is_poisoned()
    }

    /// Records that a change is waiting for a frame, honouring the in-frame deferral protocol.
    pub fn request_redraw(&self) {
        self.edit_state().request_redraw();
    }

    /// Whether a change is waiting for a frame that nothing has produced yet.
    pub fn redraw_requested(&self) -> bool {
        self.edit_state().redraw_requested()
    }

    /// Takes the pending redraw request, reporting whether there was one.
    ///
    /// Called by whatever drives frames, which asks the platform for one only when this says a
    /// change is waiting.
    pub fn take_redraw_request(&self) -> bool {
        self.edit_state().take_redraw_request()
    }

    /// Records that a frame is being produced.
    ///
    /// While a frame is in flight a change records that *another* frame is owed rather than asking
    /// for one, so a frame whose own stages change the document costs one extra frame in total
    /// rather than one per stage that changed something.
    pub fn begin_frame(&self) {
        self.edit_state().begin_frame();
    }

    /// Records that the frame in flight is about to service everything changed so far.
    ///
    /// A frame drains its events, fires its timers and flushes its reactive graph before it styles
    /// anything, so every document change made in those stages is shown by the very frame that made
    /// it. Without this the flag they set was still standing at the end of that frame, and every
    /// interaction cost a second frame that damaged nothing and presented an identical surface.
    ///
    /// Called once, by the frame, at the moment the stages that consume changes begin. A change
    /// made after it — an observation handler writing a signal, a scroll dispatched from the laid
    /// out geometry — sets the flag again and is honoured, which is the whole reason this is a
    /// point in the frame rather than a rule about who is asking.
    pub fn changes_serviced(&self) {
        self.edit_state().changes_serviced();
    }

    /// Records that the frame has ended, and reports whether anything changed during it.
    pub fn end_frame(&self) -> bool {
        self.edit_state().end_frame()
    }

    /// Owes `node` and everything below it a new shaping, as a text change does.
    ///
    /// For a change the cascade did not make, taken by the frame between its stages: an element
    /// whose text moved off a paint slot it shared has its paragraphs dropped and shaped again,
    /// and the fragment pass rebuilds a box's lines only for a node that owes it work. Every
    /// descendant is marked because the lines hang off boxes sourced from the text nodes inside,
    /// and each box is entered by its own node. Outside a batch on purpose: the frame that calls
    /// it is already running, so no frame is asked for and nothing is snapshotted.
    pub fn reshape_subtree(&mut self, node: crate::id::node_key::NodeIndex) {
        let mut stack = vec![node];
        while let Some(at) = stack.pop() {
            crate::dirty::propagate::mark(self.store_mut(), at, zgui_bits::Dirty::RESHAPE);
            let mut child = self.store().core(at).first_child();
            while let Some(index) = child {
                stack.push(index);
                child = self.store().core(index).next_sibling();
            }
        }
    }

    /// Retires every obligation in `phase`, as the stage that serviced it would have.
    ///
    /// Each stage of a frame retires what it consumed as a side effect of doing its work, and the
    /// record of *which children owed it* is rewritten on the way back up. A stage that is not
    /// running leaves both behind, and the next walk over the document then prices in every
    /// element the last one touched — the cost is invisible in what the walk *serviced* and shows
    /// up only in what it probed.
    ///
    /// So this exists for the two callers that have to retire without servicing: a frame whose
    /// later stages are switched off, and a test that runs some of them. It is not a way to
    /// discard work — anything retired here simply does not happen.
    ///
    /// ```
    /// use zgui_bits::Dirty;
    /// use zgui_dom::{Document, EverythingMatters, NodeKind};
    /// use zgui_interned::ElementName;
    /// use zgui_vocab::UiState;
    ///
    /// let mut document = Document::new();
    /// let root = document
    ///     .edit(&EverythingMatters, |edit| {
    ///         let node = edit.create_element(ElementName::new("root"));
    ///         edit.insert_before(document.document_index(), node, None);
    ///         node
    ///     })
    ///     .expect("not poisoned");
    /// document
    ///     .edit(&EverythingMatters, |edit| {
    ///         edit.set_state(root, UiState::HOVER, true);
    ///     })
    ///     .expect("not poisoned");
    /// assert!(!document.store().core(root).dirty().own().is_clean());
    ///
    /// document.retire(Dirty::all());
    /// assert!(document.store().core(root).dirty().own().is_clean());
    /// ```
    pub fn retire(&mut self, phase: zgui_bits::Dirty) {
        let root = self.document_index();
        crate::dirty::walk::walk(self.store_mut(), root, phase, &mut |_store, _node| {});
    }

    /// Takes the pre-change records the next restyle is to consume, leaving the document empty.
    ///
    /// Taken rather than borrowed so that the restyle owns them for its duration: a change made
    /// while a restyle is running belongs to the *next* restyle, and starts a fresh set here rather
    /// than being added to the set already in flight.
    pub fn take_snapshots(&mut self) -> crate::mutate::snapshot::SnapshotStore {
        // SAFETY: an exclusive borrow of the document rules out any other reference into the cell.
        core::mem::take(&mut unsafe { self.edit_state().batch() }.snapshots)
    }

    /// Takes the roots of the subtrees removed since this was last called, or since the frame
    /// ended if that was later.
    ///
    /// The area a removed subtree occupied has to be repainted, and nothing downstream can work out
    /// where it was: what compares output between frames only sees output that still exists. These
    /// are the nodes to read it from, and their columns survive until the frame's recycling pass —
    /// so read them, and everything below them, before calling
    /// [`end_frame`](crate::arena::end_frame), which is where the records go.
    ///
    /// A root that was taken out and put back during the same frame is named here too. It has not
    /// moved anywhere its own damage does not already cover, so repainting where it was costs a
    /// rectangle that is about to be painted anyway; leaving it out would need this to know which
    /// removals the rest of the frame went on to undo.
    pub fn take_removed(&mut self) -> Vec<crate::id::node_key::NodeIndex> {
        // SAFETY: an exclusive borrow of the document rules out any other reference into the cell.
        core::mem::take(&mut unsafe { self.edit_state().batch() }.removed)
    }

    /// How many elements have a pre-change record waiting.
    pub fn pending_snapshots(&self) -> usize {
        // SAFETY: a shared borrow, and the returned value is copied out before anything else can
        // derive a reference from the cell.
        unsafe { self.edit_state().batch() }.snapshots.len()
    }

    /// The state this document carries so that it can be changed through a shared reference.
    pub(crate) fn edit_state(&self) -> &EditState {
        &self.edit
    }

    /// Does the work one batch deferred to its close.
    ///
    /// The order is fixed: what a change to a child list implies about the other children is worked
    /// out first, because that is what decides which siblings need a hint; then every element is
    /// handed the hint it earned; then the frame that will show the result is asked for.
    pub(crate) fn close_batch(&self) {
        {
            // SAFETY: the write token is held by the guard calling this, and the two references are
            // into separate allocations. Both end with this block.
            let (store, batch) = unsafe { (self.store_exclusive(), self.edit_state().batch()) };
            batch.structure.close(store, &mut batch.hints);
            batch.hints.apply(store);
        }
        self.edit_state().request_redraw();
    }
}

#[cfg(test)]
mod tests {
    use zgui_interned::ElementName;

    use crate::arena::document::Document;
    use crate::mutate::filter::EverythingMatters;
    use crate::node::kind::NodeKind;

    #[test]
    fn a_nested_batch_joins_the_open_one_and_the_close_happens_once() {
        let mut document = Document::new();
        document.append(
            document.document_index(),
            NodeKind::Element,
            ElementName::new("root"),
        );
        document.take_redraw_request();

        document
            .edit(&EverythingMatters, |outer| {
                let document = outer.document();
                document
                    .edit(&EverythingMatters, |_| {
                        assert!(
                            !document.redraw_requested(),
                            "a nested batch closing would have asked for a frame of its own"
                        );
                    })
                    .expect("not poisoned");
                assert!(!document.redraw_requested());
            })
            .expect("not poisoned");
        assert!(document.take_redraw_request());
        assert!(!document.take_redraw_request());
    }

    #[test]
    fn a_batch_that_panics_poisons_the_document_and_the_next_one_says_so() {
        let document = Document::new();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            document.edit(&EverythingMatters, |_| panic!("a listener panicked"))
        }));
        assert!(outcome.is_err());

        assert!(document.is_poisoned());
        assert_eq!(
            document.edit(&EverythingMatters, |_| ()),
            Err(crate::mutate::edit::guard::Poisoned),
            "a document that silently accepted changes after this would never update again"
        );
    }

    #[test]
    fn the_batch_depth_is_recoverable_after_a_panic() {
        // The failure this guards against is not the panic; it is the counter left non-zero, after
        // which every later batch joins one that never closes and no end-of-batch work ever runs.
        let document = Document::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            document.edit(&EverythingMatters, |_| panic!("a listener panicked"))
        }));
        assert!(!document.is_editing(), "the write token was given back");
    }

    #[test]
    fn passive_batch_requests_no_redraw_when_nothing_was_edited() {
        let mut document = Document::new();
        document.append(
            document.document_index(),
            NodeKind::Element,
            ElementName::new("root"),
        );
        document.take_redraw_request();

        let value = document.batch_writes(|| 42usize).expect("not poisoned");
        assert_eq!(value, 42);
        assert!(
            !document.redraw_requested(),
            "a read-only passive batch must not ask for a redraw"
        );
    }

    #[test]
    fn passive_batch_coalesces_inner_edits_until_outermost_close() {
        let mut document = Document::new();
        let root = document.append(
            document.document_index(),
            NodeKind::Element,
            ElementName::new("root"),
        );
        document.take_redraw_request();

        document
            .batch_writes(|| {
                document
                    .edit(&EverythingMatters, |edit| {
                        let first = edit.create_element(ElementName::new("row"));
                        edit.insert_before(root, first, None);
                    })
                    .expect("not poisoned");
                assert!(
                    !document.redraw_requested(),
                    "inner edit inside a passive batch must defer close_batch until the outer scope closes"
                );
                document
                    .edit(&EverythingMatters, |edit| {
                        let second = edit.create_element(ElementName::new("row"));
                        edit.insert_before(root, second, None);
                    })
                    .expect("not poisoned");
                assert!(!document.redraw_requested());
            })
            .expect("not poisoned");

        assert!(
            document.take_redraw_request(),
            "closing a touched passive batch must emit one redraw request"
        );
        assert!(!document.take_redraw_request());
        assert_eq!(document.store().core(root).child_count(), 2);
    }

    #[test]
    fn passive_batch_does_not_poison_on_unwind_before_any_edit() {
        let document = Document::new();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = document.batch_writes::<()>(|| panic!("read-only panic"));
        }));
        assert!(outcome.is_err());
        assert!(!document.is_poisoned());
        assert!(!document.is_editing());
    }

    #[test]
    fn imperative_passive_batch_matches_coalescing_redraw_and_unwind_semantics() {
        let mut document = Document::new();
        let root = document.append(
            document.document_index(),
            NodeKind::Element,
            ElementName::new("root"),
        );
        document.take_redraw_request();

        // Untouched imperative batch closes on drop and requests no redraw.
        {
            let _batch = document.begin_passive_batch().expect("not poisoned");
            assert!(document.is_editing());
        }
        assert!(!document.is_editing());
        assert!(!document.redraw_requested());

        // Early return (`?`) drops the guard cleanly and flushes touched edits once.
        let early_return = (|| -> Result<(), ()> {
            let _batch = document.begin_passive_batch().expect("not poisoned");
            document
                .edit(&EverythingMatters, |edit| {
                    let node = edit.create_element(ElementName::new("row"));
                    edit.insert_before(root, node, None);
                })
                .expect("not poisoned");
            assert!(!document.redraw_requested());
            Err(())
        })();
        assert_eq!(early_return, Err(()));
        assert!(!document.is_editing());
        assert!(document.take_redraw_request());
        assert!(!document.take_redraw_request());

        // Untouched unwind closes on drop without a wrapper and does not poison the document.
        let untouched_unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _batch = document.begin_passive_batch().expect("not poisoned");
            panic!("untouched panic");
        }));
        assert!(untouched_unwind.is_err());
        assert!(!document.is_poisoned());
        assert!(!document.is_editing());
        assert!(!document.redraw_requested());

        // Touched imperative batch coalesces nested passive/edit scopes into one redraw.
        let outer = document.begin_passive_batch().expect("not poisoned");
        let inner = document.begin_passive_batch().expect("not poisoned");
        document
            .edit(&EverythingMatters, |edit| {
                let first = edit.create_element(ElementName::new("row"));
                edit.insert_before(root, first, None);
            })
            .expect("not poisoned");
        drop(inner);
        assert!(
            !document.redraw_requested(),
            "dropping an inner passive batch must not flush before the outermost scope closes"
        );
        document
            .batch_writes(|| {
                document
                    .edit(&EverythingMatters, |edit| {
                        let second = edit.create_element(ElementName::new("row"));
                        edit.insert_before(root, second, None);
                    })
                    .expect("not poisoned");
            })
            .expect("not poisoned");
        assert!(!document.redraw_requested());
        drop(outer);
        assert!(!document.is_editing());
        assert!(document.take_redraw_request());
        assert!(!document.take_redraw_request());
        assert_eq!(document.store().core(root).child_count(), 3);

        // Touched unwind closes on drop without a wrapper, poisons the doc, and releases the token.
        let touched_unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _batch = document.begin_passive_batch().expect("not poisoned");
            document
                .edit(&EverythingMatters, |edit| {
                    let third = edit.create_element(ElementName::new("row"));
                    edit.insert_before(root, third, None);
                })
                .expect("not poisoned");
            panic!("touched panic after edit");
        }));
        assert!(touched_unwind.is_err());
        assert!(document.is_poisoned());
        assert!(!document.is_editing());
        assert!(!document.redraw_requested());
        assert_eq!(
            document.begin_passive_batch().unwrap_err(),
            crate::mutate::edit::guard::Poisoned
        );
    }

    #[test]
    fn opening_order_close_and_escaped_batch_keep_write_token_until_depth_zero() {
        // Move a Document by value before opening batches to ensure no stale stack address matters.
        let mut document = Document::new();
        let root = document.append(
            document.document_index(),
            NodeKind::Element,
            ElementName::new("root"),
        );
        let document = Box::new(document);
        document.take_redraw_request();

        // Closing in opening order (outer before inner) must NOT release the write token early.
        let outer = document.begin_passive_batch().expect("not poisoned");
        let inner = document.begin_passive_batch().expect("not poisoned");
        document
            .edit(&EverythingMatters, |edit| {
                let first = edit.create_element(ElementName::new("row"));
                edit.insert_before(root, first, None);
            })
            .expect("not poisoned");
        drop(outer);
        assert!(
            document.is_editing(),
            "write token must stay held while inner batch remains open"
        );
        assert!(
            !document.redraw_requested(),
            "outer close while depth > 0 must not flush"
        );
        // Another thread must still observe contention while `inner` holds depth == 1.
        std::thread::scope(|scope| {
            let doc = &*document;
            let contended = scope
                .spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = doc.begin_passive_batch();
                    }))
                    .is_err()
                })
                .join()
                .expect("worker thread ran");
            assert!(contended, "second thread must be rejected while depth > 0");
        });
        drop(inner);
        assert!(!document.is_editing());
        assert!(document.take_redraw_request());
        assert!(!document.take_redraw_request());

        // An imperative batch opened inside `batch_writes` and returned out of the closure keeps
        // ownership and defers close_batch until the escaped guard drops.
        let escaped = document
            .batch_writes(|| {
                let batch = document.begin_passive_batch().expect("not poisoned");
                document
                    .edit(&EverythingMatters, |edit| {
                        let second = edit.create_element(ElementName::new("row"));
                        edit.insert_before(root, second, None);
                    })
                    .expect("not poisoned");
                batch
            })
            .expect("not poisoned");
        assert!(document.is_editing());
        assert!(!document.redraw_requested());
        std::thread::scope(|scope| {
            let doc = &*document;
            let contended = scope
                .spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = doc.edit(&EverythingMatters, |_| {});
                    }))
                    .is_err()
                })
                .join()
                .expect("worker thread ran");
            assert!(
                contended,
                "escaped imperative batch must still hold write token across threads"
            );
        });
        drop(escaped);
        assert!(!document.is_editing());
        assert!(document.take_redraw_request());
        assert!(!document.take_redraw_request());
        assert_eq!(document.store().core(root).child_count(), 2);
    }

    #[test]
    fn rc_passive_batch_holds_shared_borrow_and_closes_infallibly_on_drop_and_unwind() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let document = Rc::new(RefCell::new(Document::new()));
        let doc_index = document.borrow().document_index();
        let root =
            document
                .borrow_mut()
                .append(doc_index, NodeKind::Element, ElementName::new("root"));
        document.borrow().take_redraw_request();

        // While open, shared borrows work and mutable borrows are rejected immediately at the
        // offending borrow_mut call rather than failing inside Drop.
        {
            let batch = Document::begin_rc_passive_batch(Rc::clone(&document)).expect("open");
            assert!(document.try_borrow_mut().is_err());
            assert!(document.borrow().is_editing());
            document
                .borrow()
                .edit(&EverythingMatters, |edit| {
                    let row = edit.create_element(ElementName::new("row"));
                    edit.insert_before(root, row, None);
                })
                .expect("not poisoned");
            assert!(!document.borrow().redraw_requested());
            drop(batch);
        }
        assert!(document.try_borrow_mut().is_ok());
        assert!(!document.borrow().is_editing());
        assert!(document.borrow().take_redraw_request());

        // Touched unwind drops the guard cleanly, poisons the document, and releases both the
        // write token and the RefCell borrow.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _batch = Document::begin_rc_passive_batch(Rc::clone(&document)).expect("open");
            document
                .borrow()
                .edit(&EverythingMatters, |edit| {
                    let row = edit.create_element(ElementName::new("row"));
                    edit.insert_before(root, row, None);
                })
                .expect("not poisoned");
            panic!("rc passive batch unwind");
        }));
        assert!(unwound.is_err());
        assert!(document.try_borrow_mut().is_ok());
        assert!(document.borrow().is_poisoned());
        assert!(!document.borrow().is_editing());
        assert_eq!(
            Document::begin_rc_passive_batch(Rc::clone(&document)).unwrap_err(),
            crate::mutate::edit::guard::Poisoned
        );
    }
}
