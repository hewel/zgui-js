//! Opening and closing a batch, including when the body of one panics.
//!
//! A batch is opened by taking the document's write token and raising its depth, and closed by
//! lowering the depth and — at zero — doing the work that was deferred: expanding what the changes
//! to each child list imply about the siblings, handing every element the hint its change earned,
//! and asking for the frame that will show the result.
//!
//! All of that is owned by a guard rather than written at the end of a function, because the middle
//! of a batch is exactly where a panic is plausible: a listener runs application code, and
//! application code panics. A guard runs on the way out either way, so the depth cannot be
//! stranded; and when it is leaving *because* of a panic it does not attempt the deferred work at
//! all, because half a batch's records describe a document that is half changed.

use crate::arena::document::Document;
use crate::mutate::edit::session::Claim;

/// The reason a document will accept no more changes.
///
/// A batch whose body panicked left some of its changes applied and some not, and left the records
/// the style engine compares against describing neither state. Every later change is refused rather
/// than compounding it, which turns a silent, permanently frozen interface into a reported failure.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Poisoned;

impl core::fmt::Display for Poisoned {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("the document was poisoned by a batch of changes that panicked")
    }
}

impl core::error::Error for Poisoned {}

/// Poisons a document if the scope it guards unwinds.
///
/// Used for work that is not a batch of changes and cannot be resumed either — a style traversal
/// whose worker panicked leaves per-element bookkeeping in states no later traversal can interpret,
/// and the worker that panicked holds nothing anyone can inspect. Failing loudly on an internal
/// invariant violation is the decision; carrying on is not a recovery path.
pub(crate) struct PoisonOnUnwind<'doc> {
    /// The document to poison.
    pub(crate) document: &'doc Document,
    /// Where the guarded scope was entered, for the report it leaves behind.
    pub(crate) entered_at: &'static core::panic::Location<'static>,
    /// Whether the thread was already unwinding when the scope was entered.
    pub(crate) unwinding: bool,
}

impl Drop for PoisonOnUnwind<'_> {
    fn drop(&mut self) {
        if body_panicked(self.unwinding) && self.document.edit_state().poison() {
            tracing::error!(
                scope = %self.entered_at,
                "work over a document panicked; the document is poisoned and will accept no \
                 further changes"
            );
        }
    }
}

/// Shared state captured when opening a batch scope, whether closure-scoped or imperative.
#[derive(Copy, Clone)]
struct OpenedBatch {
    /// Where the batch was opened, for the report a panicking batch leaves behind.
    opened_at: &'static core::panic::Location<'static>,
    /// Whether the thread was already unwinding when the batch was opened.
    unwinding: bool,
}

/// Opens a batch scope on `document`, marking it touched when `marks_touched` is true.
fn open_batch(
    document: &Document,
    opened_at: &'static core::panic::Location<'static>,
    marks_touched: bool,
) -> Result<OpenedBatch, Poisoned> {
    if document.edit_state().is_poisoned() {
        return Err(Poisoned);
    }
    match document.edit_state().claim() {
        Claim::Fresh | Claim::Nested => {}
        Claim::Contended => panic!(
            "a document accepts changes from one thread at a time, and another thread has a \
             batch open on this one"
        ),
    }
    // SAFETY: the token is held for the whole of this call and no other reference derived from
    // the cell is live, because nothing between the claim above and the store below can run.
    let batch = unsafe { document.edit_state().batch() };
    batch.depth = batch
        .depth
        .checked_add(1)
        .expect("document batch nesting depth overflowed");
    if marks_touched {
        batch.touched = true;
    }
    Ok(OpenedBatch {
        opened_at,
        unwinding: std::thread::panicking(),
    })
}

/// Closes a batch scope opened by [`open_batch`], running deferred close work or poisoning on
/// unwind.
///
/// The document's single-writer token is released strictly when `batch.depth` transitions to zero
/// so out-of-order closes or an imperative batch outliving a lexical `batch_writes` closure never
/// drop ownership while nested scopes remain active.
fn close_batch(document: &Document, opened: OpenedBatch) {
    let state = document.edit_state();
    assert!(
        state.is_open(),
        "a document batch must be closed by the thread holding its write token"
    );
    let (closing, touched) = {
        // SAFETY: `state.is_open()` above confirmed this thread holds the write token, and
        // the borrow is confined to this block, so nothing else derived from the cell is live
        // while it exists.
        let batch = unsafe { state.batch() };
        debug_assert!(batch.depth > 0, "closing a document batch at zero depth");
        batch.depth = batch.depth.saturating_sub(1);
        let closing = batch.depth == 0;
        let touched = if closing {
            core::mem::take(&mut batch.touched)
        } else {
            batch.touched
        };
        (closing, touched)
    };

    if body_panicked(opened.unwinding) {
        // Whatever the depth: a body that unwound after mutating the document left its changes
        // half applied and its records describing neither state, and a caller that catches the
        // unwind inside the batch that encloses it would otherwise close that batch over the
        // wreckage. Only the first call reports it, so a panic through several levels logs
        // once. A passive scope that never saw an edit leaves the document untouched.
        if touched && state.poison() {
            tracing::error!(
                batch = %opened.opened_at,
                "a batch of document changes panicked; the document is poisoned and will \
                 accept no further changes"
            );
        }
        if closing {
            state.release();
        }
        return;
    }

    if closing && touched && !state.is_poisoned() {
        document.close_batch();
    }
    if closing {
        state.release();
    }
}

/// RAII guard representing an open passive mutation batch borrowed from a [`Document`].
///
/// Returned by [`Document::begin_passive_batch`]. Shares exact coalescing, redraw, and
/// poison-on-unwind semantics with [`Document::batch_writes`], closing automatically on [`Drop`].
///
/// Bound to the originating document and intentionally neither [`Send`] nor [`Sync`], because a
/// document's single-writer token is affine to the thread that opened the batch.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<zgui_dom::PassiveBatch<'_>>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<zgui_dom::PassiveBatch<'_>>();
/// ```
#[must_use = "dropping PassiveBatch closes the passive write batch"]
pub struct PassiveBatch<'doc> {
    guard: BatchGuard<'doc>,
    _not_send_sync: core::marker::PhantomData<*const ()>,
}

impl core::fmt::Debug for PassiveBatch<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("PassiveBatch")
            .field("opened_at", &self.guard.opened.opened_at)
            .finish()
    }
}

impl<'doc> PassiveBatch<'doc> {
    /// Opens an imperative passive batch scope on `document`.
    pub(crate) fn open(
        document: &'doc Document,
        opened_at: &'static core::panic::Location<'static>,
    ) -> Result<Self, Poisoned> {
        let guard = BatchGuard::open_passive(document, opened_at)?;
        Ok(Self {
            guard,
            _not_send_sync: core::marker::PhantomData,
        })
    }
}

/// Owning raw `Rc` pointer keeping a `RefCell<Document>` alive for [`RcPassiveBatch`].
///
/// Declared after the `Ref<'static, Document>` field in [`RcPassiveBatch`] so Rust's guaranteed
/// field drop order always releases the `RefCell` borrow before decrementing the `Rc` count.
struct RcCellOwner(*const std::cell::RefCell<Document>);

impl Drop for RcCellOwner {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `Rc::into_raw` in `RcPassiveBatch::open`, and the
        // `Ref<'static, Document>` borrowing `*self.0` lives in an earlier field of
        // `RcPassiveBatch` and has already been dropped before this `Drop` runs.
        unsafe { drop(std::rc::Rc::from_raw(self.0)) };
    }
}

/// Owned RAII guard keeping a passive mutation batch open on an `Rc<RefCell<Document>>`.
///
/// Returned by [`Document::begin_rc_passive_batch`]. Retains a shared `RefCell` borrow of the
/// document from open to close so dropping the guard never performs a fallible `RefCell::borrow()`
/// and cannot strand the batch or abort during unwind if external code attempts a mutable borrow.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<zgui_dom::RcPassiveBatch>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<zgui_dom::RcPassiveBatch>();
/// ```
#[must_use = "dropping RcPassiveBatch closes the passive write batch"]
pub struct RcPassiveBatch {
    /// Shared open-batch bookkeeping.
    opened: OpenedBatch,
    /// Shared `RefCell` borrow held from open to close; dropped BEFORE `_owner`.
    document: std::cell::Ref<'static, Document>,
    /// Owning strong reference to the heap-allocated `RefCell<Document>`; dropped LAST.
    _owner: RcCellOwner,
}

impl core::fmt::Debug for RcPassiveBatch {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("RcPassiveBatch")
            .field("opened_at", &self.opened.opened_at)
            .finish()
    }
}

impl RcPassiveBatch {
    /// Opens an owned passive batch scope over `document`, retaining a shared borrow until drop.
    pub(crate) fn open(
        document: std::rc::Rc<std::cell::RefCell<Document>>,
        opened_at: &'static core::panic::Location<'static>,
    ) -> Result<Self, Poisoned> {
        let owner = RcCellOwner(std::rc::Rc::into_raw(document));
        // SAFETY: `owner.0` points to the heap-allocated `RefCell<Document>` owned by `owner`.
        // If `borrow()` panics or `open_batch` fails/panics, local drop order drops `doc_ref`
        // before `owner`. In `Self`, `document` is declared before `_owner`, so field drop order
        // always releases the `Ref` before `RcCellOwner::drop` reclaims the `Rc`.
        let doc_ref: std::cell::Ref<'static, Document> = unsafe { &*owner.0 }.borrow();
        let opened = open_batch(&doc_ref, opened_at, false)?;
        Ok(Self {
            opened,
            document: doc_ref,
            _owner: owner,
        })
    }
}

impl Drop for RcPassiveBatch {
    fn drop(&mut self) {
        close_batch(&self.document, self.opened);
    }
}

/// Holds a batch open and closes it however the body leaves.
pub(crate) struct BatchGuard<'doc> {
    /// The document the batch is open on.
    document: &'doc Document,
    /// Shared open-batch bookkeeping.
    opened: OpenedBatch,
    /// Keeps batch guards thread-affine (`!Send`, `!Sync`).
    _not_send_sync: core::marker::PhantomData<*const ()>,
}

/// Whether the body of a guard panicked.
///
/// A guard opened while the thread unwinds from an earlier panic runs its body as part of that
/// unwinding, a cleanup that edits the document for example. Such a body that returns is complete.
/// The thread can also be in its thread-local teardown there, where a report cannot be written.
fn body_panicked(unwinding_at_open: bool) -> bool {
    std::thread::panicking() && !unwinding_at_open
}

impl<'doc> BatchGuard<'doc> {
    /// Opens a batch on `document`, joining one that is already open on this thread.
    ///
    /// # Panics
    ///
    /// Panics if another thread holds the document's write token. A document accepts changes from
    /// one thread at a time; two threads changing one document concurrently would race on the
    /// batch's scratch, and failing here is what makes the shared-reference API sound rather than
    /// merely convenient.
    pub(crate) fn open(
        document: &'doc Document,
        opened_at: &'static core::panic::Location<'static>,
    ) -> Result<Self, Poisoned> {
        Self::open_inner(document, opened_at, true)
    }

    /// Opens a passive outer batch scope on `document`.
    ///
    /// Unlike [`Self::open`], this does not mark the batch as touched, so closing without any
    /// nested [`Document::edit`](crate::Document::edit) causes no invalidation work and no redraw
    /// request.
    pub(crate) fn open_passive(
        document: &'doc Document,
        opened_at: &'static core::panic::Location<'static>,
    ) -> Result<Self, Poisoned> {
        Self::open_inner(document, opened_at, false)
    }

    fn open_inner(
        document: &'doc Document,
        opened_at: &'static core::panic::Location<'static>,
        marks_touched: bool,
    ) -> Result<Self, Poisoned> {
        let opened = open_batch(document, opened_at, marks_touched)?;
        Ok(Self {
            document,
            opened,
            _not_send_sync: core::marker::PhantomData,
        })
    }
}

impl Drop for BatchGuard<'_> {
    fn drop(&mut self) {
        close_batch(self.document, self.opened);
    }
}
