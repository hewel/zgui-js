//! The node-tree seam, over a real document.

mod attrs;
mod build;
mod nodes;
mod query;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rustc_hash::FxHashMap;
use zgui_dom::{Document, EverythingMatters, NodeIndex, NodeKey, StyleFilter};
use zgui_interned::{AttrName, ElementName};
use zgui_view::{DocumentId, NodeId, TransformOverride};
use zgui_vocab::projection::Projection;

use crate::handlers::{Handler, Handlers};
use crate::id;
use crate::observations::Observations;

pub use crate::dom::build::Roots;

/// A [`Dom`](zgui_view::Dom) over a real document.
///
/// Every change it makes goes through the document's own batch API, which is what keeps the style
/// engine's invalidation protocol intact: a change records what the element looked like before,
/// tells the ancestors there is work below them, and asks for the frame that will show it. There
/// is no path through this crate that writes a node any other way.
///
/// # How the document is shared
///
/// A view calls into this through a shared reference, from anywhere, including from inside a
/// listener that is itself running inside a change. So the document is behind a shared cell that
/// every one of these methods borrows *immutably* — nested immutable borrows are ordinary, and a
/// change joins whatever batch is already open rather than starting a second one.
///
/// The frame's own stages are the exception, and they are the reason the cell is there: a restyle
/// and the end-of-frame recycle both need the document exclusively, and both run at a point where
/// no view is building and no listener is dispatching. [`DocumentDom::document`] is the shared
/// borrow; whoever drives frames holds the cell and takes the exclusive one itself.
///
/// ```
/// use std::cell::RefCell;
/// use std::rc::Rc;
/// use zgui_dom::Document;
/// use zgui_interned::ElementName;
/// use zgui_view::Dom;
/// use zgui_view_dom::DocumentDom;
///
/// let document = Rc::new(RefCell::new(Document::new()));
/// let dom = DocumentDom::new(Rc::clone(&document));
///
/// let row = dom.create_element(ElementName::new("row"));
/// let text = dom.create_text("hello");
/// dom.insert(row, text, None);
/// dom.insert(dom.root(row), row, None);
///
/// assert_eq!(dom.parent(text), Some(row));
/// assert_eq!(document.borrow().store().core(dom.index_of(row)).child_count(), 1);
/// ```
pub struct DocumentDom {
    /// The document being driven.
    document: Rc<RefCell<Document>>,
    /// Which document this is, as the view layer numbers them.
    id: DocumentId,
    /// Which changes can affect a computed style, answered by the installed rule set.
    filter: RefCell<Rc<dyn StyleFilter>>,
    /// The window's root element and the four overlay layers under its overlay root.
    roots: Roots,
    /// The handlers behind the registrations the document holds.
    handlers: Rc<RefCell<Handlers>>,
    /// Who is watching which of a node's measurements.
    observations: Rc<RefCell<Observations>>,
    /// How many batches of changes have been made to the document.
    revision: Rc<Cell<u64>>,
    /// The element names whose content comes from outside the document.
    ///
    /// An element created under one of these names is born with the replaced flag, which is what
    /// makes its box a replaced box before any content exists for it. The list is the backend's
    /// because the vocabulary is: the document neither knows nor cares what an `image` is.
    replaced_tags: RefCell<Vec<ElementName>>,
    /// The element names whose attribute changes reach the attribute hook.
    ///
    /// Every replaced name, and the names added with
    /// [`watch_attributes_of`](DocumentDom::watch_attributes_of).
    watched_tags: RefCell<Vec<ElementName>>,
    /// Who is told when an attribute of a watched element changes.
    ///
    /// The document stores the attribute either way; this is how the owner of the *content* — an
    /// image loader, an embedded renderer's host — hears that `src` moved without polling every
    /// node every frame. It fires only for elements whose name is in `watched_tags`, after the
    /// write has landed, outside the edit batch.
    attribute_hook: RefCell<Option<AttributeHook>>,
    /// Active imperative 2D transform overrides, keyed by generation-checked node key.
    transform_overrides: RefCell<FxHashMap<NodeKey, TransformOverride>>,
    /// Nodes whose imperative transform override changed since the last frame drained them.
    pending_transform_overrides: RefCell<Vec<NodeKey>>,
    projections: crate::ext::projection::Projections,
    /// Monotonic token counter for active imperative passive batches.
    next_batch_token: Cell<u64>,
    /// Open imperative passive batches paired via `begin_write_batch`/`end_write_batch`.
    ///
    /// Each entry retains its own shared `RefCell` borrow across open-to-close so closing on drop
    /// never performs a fallible `self.document.borrow()`.
    active_batches: RefCell<Vec<(core::num::NonZeroU64, zgui_dom::RcPassiveBatch)>>,
}

/// What [`DocumentDom::set_attribute_hook`] installs.
///
/// The arguments are the node's document-side key, the attribute, and the value it was set to —
/// [`None`] for a removal. The hook runs while no edit batch is open, so it may read the document,
/// but it must not re-enter the backend to write: it fires from inside whatever wrote the
/// attribute, and the conventional shape is to queue what was heard and act on it at the frame.
pub type AttributeHook = Rc<dyn Fn(NodeKey, AttrName, Option<&str>)>;

impl DocumentDom {
    /// Builds a backend over `document`, creating the tree shape every window has.
    ///
    /// That shape is a root element and, under it, an overlay root holding one node per overlay
    /// layer in ascending order. They are created here rather than on demand because the framework's
    /// own style sheet is written against them: the layer nodes are what carry the ordering between
    /// a menu, a dialog and a toast, and a layer created when its first portal appears would order
    /// them by whichever opened first.
    pub fn new(document: Rc<RefCell<Document>>) -> Self {
        let (id, roots) = {
            let borrowed = document.borrow();
            let id = DocumentId::new(borrowed.store().document().get())
                .expect("a document identifier fits in both numberings");
            let roots = Roots::create(&borrowed);
            (id, roots)
        };
        Self {
            document,
            id,
            filter: RefCell::new(Rc::new(EverythingMatters)),
            roots,
            handlers: Rc::new(RefCell::new(Handlers::new())),
            observations: Rc::new(RefCell::new(Observations::new())),
            revision: Rc::new(Cell::new(0)),
            replaced_tags: RefCell::new(vec![
                ElementName::new("image"),
                ElementName::new("surface"),
            ]),
            watched_tags: RefCell::new(vec![
                ElementName::new("image"),
                ElementName::new("surface"),
            ]),
            attribute_hook: RefCell::new(None),
            transform_overrides: RefCell::new(FxHashMap::default()),
            pending_transform_overrides: RefCell::new(Vec::new()),
            projections: crate::ext::projection::Projections::default(),
            next_batch_token: Cell::new(0),
            active_batches: RefCell::new(Vec::new()),
        }
    }

    /// Adds `name` to the element names whose content comes from outside the document.
    ///
    /// Affects elements created afterwards; the framework's own replaced names are present from
    /// the start.
    pub fn add_replaced_tag(&self, name: ElementName) {
        let mut tags = self.replaced_tags.borrow_mut();
        if !tags.contains(&name) {
            tags.push(name);
        }
        drop(tags);
        self.watch_attributes_of(name);
    }

    /// Adds `name` to the element names whose attribute changes reach the attribute hook.
    ///
    /// Replaced names are watched from the start. This adds a name whose content stays in the
    /// document, such as an editable element with an attribute that changes how it shows its text.
    pub fn watch_attributes_of(&self, name: ElementName) {
        let mut tags = self.watched_tags.borrow_mut();
        if !tags.contains(&name) {
            tags.push(name);
        }
    }

    /// Installs the listener for attribute changes on watched elements.
    ///
    /// One slot, because one consumer owns the question: the runtime multiplexes from there. See
    /// [`AttributeHook`] for what the hook may and may not do.
    pub fn set_attribute_hook(&self, hook: AttributeHook) {
        *self.attribute_hook.borrow_mut() = Some(hook);
    }

    /// Whether `name` is one of the replaced element names.
    pub(crate) fn is_replaced_tag(&self, name: &ElementName) -> bool {
        self.replaced_tags.borrow().contains(name)
    }

    /// Fires the attribute hook for `index`, if one is installed and the element is watched.
    ///
    /// Called after the edit batch that wrote the attribute has closed, so the hook reads the
    /// document as it will be styled and laid out.
    pub(crate) fn note_attribute(&self, index: NodeIndex, name: AttrName, value: Option<&str>) {
        let Some(hook) = self.attribute_hook.borrow().clone() else {
            return;
        };
        let key = {
            let document = self.document.borrow();
            let record = document.store().core(index);
            let local = record.local_name().to_interned();
            if !self.watched_tags.borrow().contains(&local) {
                return;
            }
            document.store().key_of(index)
        };
        hook(key, name, value);
    }

    /// How many batches of changes this document has taken.
    ///
    /// Monotonic, and only ever compared with itself: two readings that are equal mean nothing a
    /// view wrote has changed in between, which is what a tool checks before rebuilding anything
    /// expensive out of the tree. It counts batches rather than nodes, so it moves for a class
    /// somebody toggled as well as for a row somebody added — over-counting costs a comparison
    /// that finds nothing, where under-counting would show a stale tree.
    pub fn revision(&self) -> u64 {
        self.revision.get()
    }

    /// Which document this drives, as the view layer numbers documents.
    pub fn document_id(&self) -> DocumentId {
        self.id
    }

    /// The document, borrowed for as long as the returned guard lives.
    pub fn document(&self) -> std::cell::Ref<'_, Document> {
        self.document.borrow()
    }

    /// Installs the answer to "can a change of this kind affect any computed style".
    ///
    /// Until a rule set says otherwise the answer is always yes, which is correct and slow: every
    /// class toggle and every state bit enters the style engine. Installing the rule set's own
    /// filter is what turns the changes no selector mentions into changes that cost nothing.
    pub fn set_style_filter(&self, filter: Rc<dyn StyleFilter>) {
        *self.filter.borrow_mut() = filter;
    }

    /// The handler `id` names, for whoever is dispatching an event to it.
    pub fn handler(&self, id: zgui_dom::side::listeners::ListenerId) -> Option<Handler> {
        self.handlers.borrow().get(id)
    }

    /// How many handlers this backend is holding.
    pub fn handler_count(&self) -> usize {
        self.handlers.borrow().len()
    }

    /// How many measurements are being watched, across every node.
    pub fn observation_count(&self) -> usize {
        self.observations.borrow().len()
    }

    /// Every node something is watching, each named once.
    pub fn observed_nodes(&self) -> Vec<NodeId> {
        self.observations.borrow().nodes()
    }

    /// Hands a settled measurement to everything watching it.
    ///
    /// Called once per changed measurement after layout has settled and before anything is
    /// painted, so a view that repositions itself from what it observes is painted in its final
    /// place in the same frame.
    pub fn deliver(&self, node: NodeId, value: zgui_view::ObservedValue) {
        // Not borrowed across the call: a sink writes a signal, and a signal write can reach code
        // that registers an observation of its own.
        let sinks = self.observations.borrow().prepare_delivery(node, value);
        for sink in sinks {
            sink.deliver(value);
        }
    }

    #[doc = "Measurements with registrations awaiting their next sample."]
    pub fn pending_observations(&self, node: NodeId) -> zgui_dom::side::observed::ObservedMask {
        self.observations.borrow().pending_mask(node)
    }

    #[doc = "Requests a fresh sample for each current registration."]
    pub fn invalidate_observations(&self) {
        self.observations.borrow().invalidate();
    }

    /// The document's own name for `node`.
    ///
    /// # Panics
    ///
    /// Panics if `node` is not a live node of this document.
    pub fn index_of(&self, node: NodeId) -> NodeIndex {
        debug_assert!(
            node.belongs_to(self.id),
            "a handle minted by another window was applied to this one"
        );
        id::resolve(&self.document.borrow(), node)
    }

    /// The same, for a caller that has to cope with a node that has already gone.
    ///
    /// Most of what a view does to an element is meaningless if the element is not there, and
    /// [`DocumentDom::index_of`]'s panic says so. Releasing something the element *held* is the
    /// exception: a guard is dropped when the scope that installed it is disposed of, and a
    /// subtree's nodes are removed before its scopes are, so by then the node is expected to be
    /// gone. Answering `None` is what lets a release path skip the document and still run the half
    /// of its work that does not live there.
    pub fn live_index_of(&self, node: NodeId) -> Option<NodeIndex> {
        debug_assert!(
            node.belongs_to(self.id),
            "a handle minted by another window was applied to this one"
        );
        let document = self.document.borrow();
        id::to_document(node).and_then(|key| document.store().index_of(key))
    }

    /// Runs `body` as a batch of changes on the document.
    ///
    /// # Panics
    ///
    /// Panics if the document has been poisoned by a change that unwound. There is no recovery
    /// from that and no useful thing to do with a document that describes neither its old state
    /// nor its new one, so it is reported where it happened rather than carried further.
    pub(crate) fn edit<R>(&self, body: impl FnOnce(&mut zgui_dom::Edit<'_>) -> R) -> R {
        // Counted here because this is the funnel: structure, text, attributes, classes and inline
        // style all reach the document through one of these, so a reader comparing the number
        // against the one it last saw knows whether anything a view wrote has changed at all.
        self.revision.set(self.revision.get().wrapping_add(1));
        let filter = Rc::clone(&self.filter.borrow());
        self.document
            .borrow()
            .edit(filter.as_ref(), body)
            .expect("the document has not been poisoned")
    }

    /// Runs `body` with one batch open on the document for its whole length.
    ///
    /// Each change a view makes is a batch of its own, and a batch that closes works out what the
    /// change implies for style. A flush that builds a thousand rows makes tens of thousands of
    /// changes. Inside this call each of them joins the one open batch, so that work runs once,
    /// when `body` returns.
    ///
    /// A poisoned document accepts no batch, so `body` then runs without one.
    pub fn batch<R>(&self, body: impl FnOnce() -> R) -> R {
        let filter = Rc::clone(&self.filter.borrow());
        self.run_with_poison_fallback(body, |run| {
            self.document.borrow().edit(filter.as_ref(), |_| run())
        })
    }

    /// Runs `body` inside a passive document batch that closes and requests a redraw only when
    /// at least one nested edit runs.
    ///
    /// A poisoned document accepts no batch, so `body` then runs without one.
    pub fn batch_writes<R>(&self, body: impl FnOnce() -> R) -> R {
        self.run_with_poison_fallback(body, |run| self.document.borrow().batch_writes(run))
    }

    /// Opens an imperative passive document batch paired with [`DocumentDom::end_write_batch`].
    ///
    /// Returns [`None`] when the document is poisoned so callers turn the RAII guard into a no-op,
    /// matching [`DocumentDom::batch_writes`].
    #[track_caller]
    pub fn begin_write_batch(&self) -> Option<core::num::NonZeroU64> {
        let batch = Document::begin_rc_passive_batch(Rc::clone(&self.document)).ok()?;
        let next = self.next_batch_token.get().wrapping_add(1).max(1);
        self.next_batch_token.set(next);
        let token = core::num::NonZeroU64::new(next).expect("batch token is non-zero");
        self.active_batches.borrow_mut().push((token, batch));
        Some(token)
    }

    /// Closes the imperative passive document batch identified by `token`.
    pub fn end_write_batch(&self, token: core::num::NonZeroU64) {
        let batch = {
            let mut batches = self.active_batches.borrow_mut();
            if batches.last().is_some_and(|(id, _)| *id == token) {
                batches.pop().map(|(_, batch)| batch)
            } else {
                batches
                    .iter()
                    .rposition(|(id, _)| *id == token)
                    .map(|index| batches.swap_remove(index).1)
            }
        };
        drop(batch);
    }

    fn run_with_poison_fallback<R>(
        &self,
        body: impl FnOnce() -> R,
        open: impl FnOnce(&mut dyn FnMut() -> Option<R>) -> Result<Option<R>, zgui_dom::Poisoned>,
    ) -> R {
        let mut body = Some(body);
        let mut invoke = || body.take().map(|run| run());
        match open(&mut invoke) {
            Ok(Some(outcome)) => outcome,
            _ => body
                .take()
                .map(|run| run())
                .expect("the body ran at most once"),
        }
    }

    /// Runs `body` as a batch of changes on the document, unless the document is poisoned.
    ///
    /// For the changes a teardown makes: taking a node out and taking a listener off. A batch
    /// that panicked has already been reported, and the scopes it leaves behind still dispose of
    /// their views on the way out. Each of those removals finds a document that accepts nothing,
    /// and a second panic from inside a cleanup aborts the process before the first report is
    /// read. A teardown on a poisoned document therefore changes nothing and returns None.
    pub(crate) fn edit_unless_poisoned<R>(
        &self,
        body: impl FnOnce(&mut zgui_dom::Edit<'_>) -> R,
    ) -> Option<R> {
        let document = self.document.borrow();
        if document.is_poisoned() {
            return None;
        }
        self.revision.set(self.revision.get().wrapping_add(1));
        let filter = Rc::clone(&self.filter.borrow());
        document.edit(filter.as_ref(), body).ok()
    }

    /// The handlers, for the methods that add and remove them.
    pub(crate) fn handlers(&self) -> &RefCell<Handlers> {
        &self.handlers
    }

    /// The observers, shared so a deregistration can reach them without keeping the whole backend
    /// alive.
    pub(crate) fn observations_shared(&self) -> Rc<RefCell<Observations>> {
        Rc::clone(&self.observations)
    }

    /// The document, weakly, for the same reason.
    pub(crate) fn document_weak(&self) -> std::rc::Weak<RefCell<Document>> {
        Rc::downgrade(&self.document)
    }

    /// The revision counter, weakly, so observation deregistration bumps it without keeping the
    /// backend alive.
    pub(crate) fn revision_weak(&self) -> std::rc::Weak<Cell<u64>> {
        Rc::downgrade(&self.revision)
    }

    /// The observers, for the methods that add and remove them.
    pub(crate) fn observations(&self) -> &RefCell<Observations> {
        &self.observations
    }

    /// Ends the frame: drops what was taken out of the document during it, and forgets everything
    /// this backend was holding on its behalf.
    ///
    /// The two halves are one call because they are one obligation. A node taken out of the
    /// document keeps its record for the rest of the frame, so its listeners' handlers and its
    /// observers' channels are still reachable and still correct; the moment the record goes, both
    /// become entries that name nothing. Ending the frame without this leaks one handler per
    /// listener and one channel per observer of every view that has ever unmounted.
    ///
    /// # Panics
    ///
    /// Panics if a view is mid-build or a listener is mid-dispatch, which is what taking the
    /// document exclusively while either is in flight would mean. Call it where the frame ends.
    pub fn end_frame(&self) {
        let mut document = self.document.borrow_mut();
        zgui_dom::arena::end_frame(&mut document);
        self.handlers.borrow_mut().retain_live(&document);
        self.observations.borrow_mut().retain_live(&document);
        self.projections.retain_live(&document);
        let store = document.store();
        self.transform_overrides
            .borrow_mut()
            .retain(|key, _| store.index_of(*key).is_some());
        self.pending_transform_overrides
            .borrow_mut()
            .retain(|key| store.index_of(*key).is_some());
    }

    /// Writes or clears an imperative transform override without invalidating styles or layout.
    pub(crate) fn write_transform_override(&self, node: NodeId, value: Option<TransformOverride>) {
        let Some(index) = self.live_index_of(node) else {
            return;
        };
        let key = self.document.borrow().store().key_of(index);
        let changed = {
            let mut overrides = self.transform_overrides.borrow_mut();
            match value {
                Some(next) => overrides.insert(key, next) != Some(next),
                None => overrides.remove(&key).is_some(),
            }
        };
        if changed {
            let mut pending = self.pending_transform_overrides.borrow_mut();
            if !pending.contains(&key) {
                pending.push(key);
            }
            self.revision.set(self.revision.get().wrapping_add(1));
            self.document.borrow().request_redraw();
        }
    }

    pub(crate) fn write_projection(&self, node: NodeId, options: Option<Projection>) {
        let Some(index) = self.live_index_of(node) else {
            return;
        };
        let document = self.document.borrow();
        if self.projections.set(&document, index, options) {
            self.revision.set(self.revision.get().wrapping_add(1));
            document.request_redraw();
        }
    }

    /// Revision of projection settings and registered nodes' attachment to the document.
    pub fn projection_revision(&self) -> u64 {
        self.projections.revision(&self.document)
    }

    /// Snapshot of attached projection registrations in node-key order.
    pub fn projections(&self) -> Vec<(NodeKey, Projection)> {
        self.projections.snapshot(&self.document)
    }

    /// Drains nodes whose imperative transform override changed since the previous frame.
    pub fn take_pending_transform_overrides(&self) -> Vec<NodeKey> {
        core::mem::take(&mut *self.pending_transform_overrides.borrow_mut())
    }

    /// Current imperative transform override on `key`, if any.
    pub fn transform_override(&self, key: NodeKey) -> Option<TransformOverride> {
        self.transform_overrides.borrow().get(&key).copied()
    }

    /// Every active imperative transform override, sorted by [`NodeKey`] for binary search.
    pub fn sorted_transform_overrides(&self) -> Vec<(NodeKey, TransformOverride)> {
        let map = self.transform_overrides.borrow();
        if map.is_empty() {
            return Vec::new();
        }
        let mut entries: Vec<(NodeKey, TransformOverride)> =
            map.iter().map(|(&k, &v)| (k, v)).collect();
        entries.sort_unstable_by_key(|(k, _)| *k);
        entries
    }

    /// The window's root and its overlay layers.
    pub(crate) fn roots(&self) -> &Roots {
        &self.roots
    }

    /// The window's root element.
    ///
    /// Everything a view builds goes under this. It exists before any view does, because a view
    /// can only ever attach a listener to a node it created and outside-press dismissal needs one
    /// on a node it did not.
    pub fn root_node(&self) -> NodeId {
        self.roots.root()
    }

    /// The node portalled content on `layer` goes into.
    pub fn overlay_layer(&self, layer: zgui_view::OverlayLayer) -> NodeId {
        self.roots.layer(layer)
    }
}
