//! The engine seam a view asks its geometry, its focus and its timers through.
//!
//! Everything here answers **as of the last completed frame**, and that is not a limitation to be
//! worked around. Reading layout in the middle of a build cannot be made both correct and cheap; a
//! framework that pretends otherwise is a framework that lays out twice per component. A view that
//! has to react to geometry as it changes registers an observation instead, and the frame delivers
//! it after layout has settled and before anything is painted.
//!
//! Commands go the other way. A handler asking for focus, for a scroll, or for a pointer capture
//! is running while the document is mid-change, so nothing may take effect where it is asked for.
//! Requests are appended here and carried out by the frame that follows.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use zgui_dom::{Document, NodeKey};
use zgui_geom::{Device, DevicePx, Edges, Point, Rect, Size};
use zgui_layout::LayoutStore;
use zgui_reactive::{LocalStorage, Signal};
use zgui_view::host::{FocusMove, FocusTrapId, FocusTrapOptions, FrameRequestId, Repeat, TimerId};
use zgui_view::{
    DocumentId, DocumentSelectionSnapshot, LayoutMetrics, NodeId, ScrollBehavior, ScrollPosition,
    ScrollTarget, ViewHost,
};
use zgui_vocab::Timestamp;

mod entering;

pub use crate::host::entering::{ATTEMPTS, Entering, Owed};

use crate::frame_callbacks::FrameCallbacks;
use crate::timer::Timers;
use crate::wake::RuntimeWaker;

/// Something a view asked for that the next frame carries out.
///
/// It is a queue rather than an immediate effect because every one of these can be issued from
/// inside an event handler, and an event handler runs inside an open batch of changes to the
/// document. Applying a focus move there would re-enter a change that has not finished.
///
/// The debug form of [`Command::SetValue`] gives the length of the text and not the text, because
/// the text can be a password.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum Command {
    /// Move focus to this node, or take focus away when there is none.
    Focus(Option<NodeId>),
    /// Move focus to this node and scroll it into view if focus succeeded.
    FocusReveal(NodeId),
    /// Scroll this container.
    Scroll {
        /// The node to scroll.
        node: NodeId,
        /// Where to scroll it to.
        target: ScrollTarget,
        /// Whether to animate getting there.
        behavior: ScrollBehavior,
    },
    /// Route the pointer's subsequent events to this node until its button is released or its
    /// contact lifts.
    CapturePointer(NodeId, zgui_vocab::PointerId),
    /// Install this style sheet at the author origin, or replace it when the name is taken.
    InstallStylesheet {
        /// What the sheet is installed under.
        name: String,
        /// Its text.
        css: String,
    },
    /// Remove the style sheet installed under this name.
    RemoveStylesheet {
        /// What it was installed under.
        name: String,
    },
    /// Stop, or let go of, the window's own scrolling, leaving it exactly where it is.
    FreezeScrolling(bool),
    /// End this node's capture of the pointer early. With no pointer, end every capture the node
    /// holds.
    ReleasePointer(NodeId, Option<zgui_vocab::PointerId>),
    /// Put this node's own editing model's selection here.
    ///
    /// Recording the range is not enough on its own. An editable element's caret lives in its
    /// editing model, which is what the next keystroke replaces text at, so a selection written
    /// from a view has to reach the model as well as the record of it — otherwise selecting a
    /// field's contents and typing over them leaves the old text where it was.
    Select {
        /// The node whose selection this is.
        node: NodeId,
        /// The range, in offsets into that node's own text.
        range: Range<usize>,
    },
    /// Put this node's own editing model's text here.
    ///
    /// The value of a field an application owns. It reaches the model rather than the document
    /// because the model is what holds the caret, the undo stack and any composition, and text
    /// written past it would leave all three describing text that is no longer there.
    SetValue {
        /// The node whose value this is.
        node: NodeId,
        /// The text it should hold.
        text: String,
    },
    /// Dispatch an event on this node through the ordinary capture, target and bubble path.
    Synthesize {
        /// The node to aim it at.
        node: NodeId,
        /// Which event.
        event: zgui_vocab::EventKind,
    },
    /// Dispatch an event on this node, carrying lock-key state and an optional shared
    /// [`GestureGrant`](zgui_view::GestureGrant) from `activate_now`.
    SynthesizeWithContext {
        /// The node to aim it at.
        node: NodeId,
        /// Which event.
        event: zgui_vocab::EventKind,
        /// Lock keys (`CAPS_LOCK`, `NUM_LOCK`) inherited from the initiating press.
        lock_keys: zgui_vocab::Modifiers,
        /// Shared single-use physical press grant, if any.
        grant: Option<zgui_view::GestureGrant>,
    },
    /// Set the active read-only cross-block document selection inside `container`.
    SetDocumentSelection {
        /// The opt-in document selection container.
        container: NodeId,
        /// Anchor `(text_node, utf8_byte_offset)`.
        anchor: (NodeId, usize),
        /// Focus `(text_node, utf8_byte_offset)`.
        focus: (NodeId, usize),
    },
    /// Clear the active read-only cross-block document selection.
    ClearDocumentSelection,
    /// Select all selectable read-only text inside `container`.
    SelectDocumentAll(NodeId),
}

impl core::fmt::Debug for Command {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Focus(node) => formatter.debug_tuple("Focus").field(node).finish(),
            Self::FocusReveal(node) => formatter.debug_tuple("FocusReveal").field(node).finish(),
            Self::Scroll {
                node,
                target,
                behavior,
            } => formatter
                .debug_struct("Scroll")
                .field("node", node)
                .field("target", target)
                .field("behavior", behavior)
                .finish(),
            Self::CapturePointer(node, pointer) => formatter
                .debug_tuple("CapturePointer")
                .field(node)
                .field(pointer)
                .finish(),
            Self::InstallStylesheet { name, css } => formatter
                .debug_struct("InstallStylesheet")
                .field("name", name)
                .field("css", css)
                .finish(),
            Self::RemoveStylesheet { name } => formatter
                .debug_struct("RemoveStylesheet")
                .field("name", name)
                .finish(),
            Self::FreezeScrolling(frozen) => formatter
                .debug_tuple("FreezeScrolling")
                .field(frozen)
                .finish(),
            Self::ReleasePointer(node, pointer) => formatter
                .debug_tuple("ReleasePointer")
                .field(node)
                .field(pointer)
                .finish(),
            Self::Select { node, range } => formatter
                .debug_struct("Select")
                .field("node", node)
                .field("range", range)
                .finish(),
            Self::SetValue { node, text } => formatter
                .debug_struct("SetValue")
                .field("node", node)
                .field("text", &Redacted(text.len()))
                .finish(),
            Self::Synthesize { node, event } => formatter
                .debug_struct("Synthesize")
                .field("node", node)
                .field("event", event)
                .finish(),
            Self::SynthesizeWithContext {
                node,
                event,
                lock_keys,
                ..
            } => formatter
                .debug_struct("SynthesizeWithContext")
                .field("node", node)
                .field("event", event)
                .field("lock_keys", lock_keys)
                .finish(),
            Self::SetDocumentSelection {
                container,
                anchor,
                focus,
            } => formatter
                .debug_struct("SetDocumentSelection")
                .field("container", container)
                .field("anchor", anchor)
                .field("focus", focus)
                .finish(),
            Self::ClearDocumentSelection => formatter.write_str("ClearDocumentSelection"),
            Self::SelectDocumentAll(container) => {
                formatter.debug_tuple("SelectDocumentAll").field(container).finish()
            }
        }
    }
}

/// Text in a debug form, given as its length in bytes.
pub(crate) struct Redacted(pub(crate) usize);

impl core::fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "<{} bytes>", self.0)
    }
}

pub(crate) struct QueuedCommand {
    pub(crate) command: Command,
    pub(crate) restore_from: Option<NodeKey>,
}

/// The production [`ViewHost`]: the running engines, seen from a view.
///
/// One per window, shared with the window's frame loop. Everything it reads is behind a shared
/// cell because a view can ask a question from anywhere — including from inside an observation
/// delivery, which happens in the middle of a frame — and everything it writes is a command the
/// frame drains.
pub struct RuntimeHost {
    /// Which window this is.
    document_id: DocumentId,
    /// The document.
    document: Rc<RefCell<Document>>,
    /// The boxes, their results and their fragments, as of the last completed frame.
    layout: Rc<RefCell<LayoutStore>>,
    /// Where each scroll container is scrolled to.
    scroll: Rc<RefCell<zgui_scroll::Scroller>>,
    /// The scheduled callbacks of every window.
    timers: Rc<RefCell<Timers>>,
    /// This window's pending frame callbacks.
    ///
    /// Per window rather than shared like the timer heap, because a frame callback is only ever
    /// run by the frame of the window it was registered in, and a pending one is what makes that
    /// window count as animating.
    frame_callbacks: RefCell<FrameCallbacks>,
    /// What the next frame has been asked to do.
    commands: RefCell<Vec<QueuedCommand>>,
    /// Which node holds focus, as a reactive value.
    ///
    /// Created once, with the window, under the window's own scope. Minting it inside whichever
    /// scope happened to ask first would make every other holder's copy die when that one caller
    /// unmounted, which is a panic in code that did nothing wrong.
    focused: Signal<Option<NodeId>, LocalStorage>,
    /// Where the focus signal is written from.
    focused_writer: zgui_reactive::RwSignal<Option<NodeId>, LocalStorage>,
    /// How many animations and transitions were running on each element as of the last completed
    /// frame.
    ///
    /// Published by the frame rather than read from the style engine on demand, for the reason
    /// every other geometry answer here is: the engine is mid-change while a view is asking, and
    /// an answer taken from it there is an answer about a frame that has not happened.
    animations: RefCell<rustc_hash::FxHashMap<NodeKey, usize>>,
    /// The matrices the last composed frame's fragments are drawn under.
    ///
    /// Held beside the fragments they belong to for the same reason: a fragment records its
    /// rectangle in its own untransformed space and names its matrix by an index, so where a box
    /// *is* is only answerable from the two together.
    placements: RefCell<zgui_scene::Placements>,
    /// The text of every style sheet a view has installed, by name.
    ///
    /// Kept here so that installing a sheet that is already installed with the same text issues no
    /// command and therefore asks for no frame. A component installs its own sheet from every
    /// instance's body, and a list of two hundred rows would otherwise wake the loop two hundred
    /// times to replace a sheet with itself.
    sheets: RefCell<rustc_hash::FxHashMap<String, String>>,
    /// What is selected in each editable node.
    ///
    /// Held here rather than in the document because a selection is state about the document and
    /// not part of it: it survives a restyle, it is not inherited, and nothing below the runtime
    /// may keep a second copy of it.
    selections: crate::selection::Selections,
    /// The latest unmasked text for each editable node written via `set_value` or the editing model.
    values: RefCell<rustc_hash::FxHashMap<NodeKey, String>>,
    /// The active read-only cross-block document selection snapshot, if any.
    doc_selection: RefCell<Option<DocumentSelectionSnapshot>>,
    /// The traps installed, innermost last.
    ///
    /// The stack itself is the input system's, not a second one kept here: which subtree confines
    /// traversal, and where focus goes back to when a trap is removed, are questions about focus,
    /// and answering them twice is how a dialog comes to restore focus to one place while the
    /// traversal it confined believed another.
    traps: RefCell<zgui_input::focus::FocusTraps>,
    /// The elements registered to hear keys nothing in the window has focus for.
    ///
    /// Keys rather than view identities, because what reads this is the routing that resolves a
    /// plan against the document, and a registration for a node that has since been removed
    /// resolves to no listener rather than to whichever node took its place.
    shortcuts: RefCell<Vec<NodeKey>>,
    /// The traps that have asked for the focus and are still waiting for it.
    ///
    /// See [`entering`]: a trap goes up while the surface it confines is being built, which is
    /// before that surface has a single box, and the focus it asks for has nowhere to land until
    /// the frame has laid it out.
    entering: RefCell<Entering>,
    /// Where a request for a frame goes.
    ///
    /// Issuing a command means the next frame has work to do, and there is no guarantee that
    /// anything else is going to ask for that frame: a command issued from a resolved future or
    /// from a callback the platform raised outside a frame has nobody behind it. Routing through
    /// the same waker the reactive layer uses gets both cases right at once — folded into the
    /// frame's single request when one is running, and a platform ping when none is.
    waker: Arc<RuntimeWaker>,
    /// Where the clock comes from.
    clock: Arc<dyn zgui_platform::Clock>,
    /// How many device pixels one CSS pixel is on this window's surface.
    ///
    /// Written by the frame that learns of a change rather than read from the surface on demand,
    /// for the reason every other answer here is published rather than pulled: a view asking
    /// mid-frame would get the number the frame is in the middle of changing to.
    scale: std::cell::Cell<f32>,
    /// Shared live blur registration slot read by the owning [`Window`](crate::Window).
    blur: Rc<crate::window::blur::BlurSlot>,
}

impl RuntimeHost {
    /// Builds the host for one window.
    ///
    /// Call inside the window's own reactive scope: the focus signal is created here and must
    /// belong to the window rather than to whatever built the first view.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        document_id: DocumentId,
        document: Rc<RefCell<Document>>,
        layout: Rc<RefCell<LayoutStore>>,
        scroll: Rc<RefCell<zgui_scroll::Scroller>>,
        timers: Rc<RefCell<Timers>>,
        waker: Arc<RuntimeWaker>,
        clock: Arc<dyn zgui_platform::Clock>,
    ) -> Self {
        let focused_writer = zgui_reactive::RwSignal::new_local(None);
        Self {
            document_id,
            document,
            layout,
            scroll,
            timers,
            frame_callbacks: RefCell::new(FrameCallbacks::new()),
            commands: RefCell::new(Vec::new()),
            animations: RefCell::default(),
            placements: RefCell::new(zgui_scene::Placements::new()),
            sheets: RefCell::default(),
            selections: crate::selection::Selections::new(),
            values: RefCell::default(),
            doc_selection: RefCell::new(None),
            focused: focused_writer.into(),
            focused_writer,
            traps: RefCell::new(zgui_input::focus::FocusTraps::default()),
            shortcuts: RefCell::default(),
            entering: RefCell::default(),
            blur: Rc::new(crate::window::blur::BlurSlot::new(Arc::clone(&waker))),
            waker,
            clock,
            scale: std::cell::Cell::new(1.0),
        }
    }

    /// Returns the live blur registration slot shared with the owning window.
    #[must_use]
    pub fn blur_slot(&self) -> Rc<crate::window::blur::BlurSlot> {
        Rc::clone(&self.blur)
    }

    /// Publishes how many device pixels one CSS pixel is, for the frames that follow.
    pub fn set_scale(&self, scale: f32) {
        self.scale.set(scale);
    }

    /// Whether a frame callback is pending, which makes this window count as animating.
    pub fn has_frame_callbacks(&self) -> bool {
        !self.frame_callbacks.borrow().is_empty()
    }

    /// When the first pending frame callback was registered, for the deadline merge.
    pub(crate) fn frame_callbacks_since(&self) -> Option<web_time::Instant> {
        self.frame_callbacks.borrow().pending_since()
    }

    /// Takes the pending frame callbacks, for the frame that runs them.
    ///
    /// Drained before anything runs, so a callback that registers again from its own body lands
    /// in the emptied store and waits for the next frame.
    pub(crate) fn take_frame_callbacks(&self) -> Vec<Rc<dyn Fn(Timestamp)>> {
        self.frame_callbacks.borrow_mut().take()
    }

    /// Appends a command for the next frame to carry out.
    pub fn issue(&self, command: Command) {
        self.issue_queued(QueuedCommand { command, restore_from: None });
    }

    fn issue_queued(&self, command: QueuedCommand) {
        self.commands.borrow_mut().push(command);
        // A command means something changed, so the frame that carries it out has to be asked for.
        // Inside a frame that request is folded into the one the frame's last phase makes.
        use zgui_reactive::FrameWaker;
        self.waker.wake();
    }

    /// Records what is selected in a node, in the offsets its own text is measured in.
    ///
    /// The editing model's route in: it has just changed the document and knows exactly what is
    /// selected, so the range is written as it stands rather than clamped against a length read
    /// back out of the tree it is in the middle of changing.
    pub fn write_selection(&self, node: NodeKey, range: Range<usize>) {
        let length = range.end;
        self.selections.set(node, range, length);
    }

    /// Records the latest unmasked text held by an editable node.
    pub fn write_value(&self, node: NodeKey, text: String) {
        self.values.borrow_mut().insert(node, text);
    }

    /// Publishes the active read-only document selection snapshot from the window.
    pub(crate) fn write_document_selection(&self, snapshot: Option<DocumentSelectionSnapshot>) {
        *self.doc_selection.borrow_mut() = snapshot;
    }

    /// What is selected in a node, by the document's own name for it.
    ///
    /// The counterpart of [`RuntimeHost::write_selection`], for the frame rather than for a view: a
    /// field that is focused again has to put its caret back where it was left, and the record is
    /// the only thing that remembers.
    pub fn selection_of(&self, node: NodeKey) -> Option<Range<usize>> {
        self.selections.of(node)
    }

    /// Takes everything asked for since the last call.
    pub fn take_commands(&self) -> Vec<Command> {
        self.take_scoped_commands().into_iter().map(|queued| queued.command).collect()
    }

    pub(crate) fn take_scoped_commands(&self) -> Vec<QueuedCommand> {
        core::mem::take(&mut *self.commands.borrow_mut())
    }

    pub(crate) fn has_pending_stylesheets(&self) -> bool {
        self.commands.borrow().iter().any(|queued| {
            matches!(queued.command, Command::InstallStylesheet { .. } | Command::RemoveStylesheet { .. })
        })
    }

    /// Publishes which node holds focus, so anything reading it updates.
    pub fn publish_focus(&self, node: Option<NodeKey>) {
        use zgui_reactive::prelude::Set;
        self.focused_writer
            .set(node.map(zgui_view_dom::id::to_view));
    }

    /// Publishes how many animations each element is running, as of the frame that just styled.
    ///
    /// Called once per frame with every element the style engine holds animations for. An element
    /// that is absent is running none, so the map is replaced rather than merged.
    pub fn publish_animations(&self, counts: rustc_hash::FxHashMap<NodeKey, usize>) {
        *self.animations.borrow_mut() = counts;
    }

    /// Publishes where this frame's coordinate systems ended up.
    ///
    /// A fragment names the coordinate system it is drawn in and keeps its rectangle in that
    /// system's own coordinates, so the two have to come with each other for either to mean
    /// anything: geometry answered from matrices that belong to a different frame is geometry
    /// about a picture nobody saw.
    ///
    /// What is kept here is the tree's *answers* rather than a copy of the tree. A name is
    /// structural and means the same coordinate system in every frame, so nothing has to be copied
    /// to keep a name from a frame ago meaningful — what changes between frames is where the
    /// coordinate system is, which is one matrix per coordinate system and not one per distinct
    /// matrix in the document. A thousand identical rows resolve to one.
    ///
    /// Every coordinate system that resolves to something other than what it did is listed into
    /// `moved`, when a caller asks for them. This is the only moment at which both answers exist,
    /// and a reader that filed something under a name — a rectangle handed to an assistive
    /// technology, which lives outside this process and cannot re-read it — has no other way to
    /// find out that what it filed no longer describes the screen: the name it holds is the same
    /// name, and nothing about the element it names has changed.
    ///
    /// Asking costs one comparison per coordinate system per frame, so it is the caller's decision
    /// and not this one's. Everything inside the process reads a matrix when it wants one and is
    /// never stale; the only reader that cannot is one that was *sent* a rectangle, and until a
    /// frame has sent one there is nothing to correct.
    pub fn publish_placements(
        &self,
        spatial: &zgui_scene::SpatialTree,
        moved: Option<&mut Vec<zgui_scene::SpatialId>>,
    ) {
        let mut placements = self.placements.borrow_mut();
        match moved {
            Some(moved) => placements.take_noting_moves(spatial, &mut |id| moved.push(id)),
            None => placements.take(spatial),
        }
    }

    /// Where the coordinate systems the last composed frame's fragments name ended up.
    ///
    /// The frame's own path to them, for the geometry it delivers to whoever is watching a node: it
    /// must be answered from the same matrices a view asking later is answered from, or an observer
    /// and a direct reader would disagree about where the same box is.
    pub(crate) fn placements(&self) -> std::cell::Ref<'_, zgui_scene::Placements> {
        self.placements.borrow()
    }

    /// The elements registered to hear a key nothing in the window has focus for.
    ///
    /// Read once per unfocused key press by the routing that resolves the plan, and empty on every
    /// window that has not asked for one — which is the ordinary case, and is why this allocates
    /// nothing until something registers.
    pub fn window_shortcuts(&self) -> Vec<NodeKey> {
        self.shortcuts.borrow().clone()
    }

    /// The innermost installed focus trap whose root is live and not effectively inert, if any.
    ///
    /// Traps over subtrees that have left the document are uninstalled on the way past. This is
    /// the one place anything asks which trap is in force, so it is the one place that can notice.
    pub fn active_trap(&self) -> Option<(NodeId, FocusTrapOptions)> {
        self.drop_stranded_traps();
        let document = self.document.borrow();
        self.traps
            .borrow()
            .topmost_active(document.store())
            .map(|trap| {
                let mut options = FocusTrapOptions::MODAL;
                options.wrap = trap.options.wrap;
                options.auto_focus = trap.options.auto_focus;
                options.restore = trap.options.restore;
                (zgui_view_dom::id::to_view(trap.root), options)
            })
    }

    /// Uninstalls every trap whose surface has left the document, and puts focus back for them.
    ///
    /// A surface takes its trap down as it goes, and that is how one ends. This is for the surface
    /// that went without doing so: what it leaves behind confines the keyboard to a subtree that
    /// no longer exists, which is a window where no key moves focus anywhere, ever again. Focus is
    /// restored exactly as it would have been by an orderly removal, and only to a node that is
    /// itself still there and not effectively inert.
    fn drop_stranded_traps(&self) {
        let stranded = {
            let document = self.document.borrow();
            let mut traps = self.traps.borrow_mut();
            let stranded = traps.drop_stranded(document.store());
            stranded
                .into_iter()
                .map(|trap| {
                    let restore = trap.restore_to.filter(|node| {
                        document.store().index_of(*node).is_some()
                            && !document.store().is_effectively_inert(*node)
                    });
                    (trap.id, trap.options.restore, trap.root, restore)
                })
                .collect::<Vec<_>>()
        };
        for (id, restore, root, node) in stranded {
            self.entering
                .borrow_mut()
                .forget(FocusTrapId::new(id.get()));
            if restore && !self.focus_left(root) {
                self.issue_queued(QueuedCommand {
                    command: Command::Focus(node.map(zgui_view_dom::id::to_view)),
                    restore_from: Some(root),
                });
            }
        }
    }

    /// Whether focus stands, or is on its way, to a node of the document outside the subtree of
    /// `root`.
    ///
    /// A focus request issued in the same turn and not yet carried out counts as where focus goes:
    /// an entry of a menu that opens a tab asks for the tab's focus before the menu finishes going,
    /// and the request lands after the menu's trap has come down.
    pub(crate) fn focus_left(&self, root: NodeKey) -> bool {
        use zgui_reactive::prelude::GetUntracked;
        let asked = self
            .commands
            .borrow()
            .iter()
            .rev()
            .find_map(|queued| match &queued.command {
                Command::Focus(node) => Some(*node),
                Command::FocusReveal(node) => Some(Some(*node)),
                _ => None,
            });
        // A window that is closing has no focus left to keep.
        let Some(focused) = asked
            .unwrap_or_else(|| self.focused.try_get_untracked().flatten())
            .and_then(|node| self.key_of(node))
        else {
            return false;
        };
        let document = self.document.borrow();
        let store = document.store();
        let Some(top) = document.root_index().map(|index| store.key_of(index)) else {
            return false;
        };
        let chain = zgui_input::HitChain::to_root(store, focused);
        chain.contains(top) && !chain.contains(root)
    }

    /// Whether any self-focusing trap is still waiting to be entered.
    pub fn owes_focus(&self) -> bool {
        !self.entering.borrow().is_empty()
    }

    /// Asks for the focus every self-focusing trap is owed, now that there is a layout to find it
    /// in.
    ///
    /// Called by the frame after layout. Each ask is skipped when the trap it came from has since
    /// been removed, and when the focus is already inside the subtree — a surface whose own content
    /// took the caret as it appeared has already been entered, and moving to its first element
    /// would drag the caret off whatever that content chose.
    pub fn enter_owed_traps(&self) {
        // Taken into a local first: the loop below borrows the same cell again to carry an ask
        // over, and a borrow held across the iteration would be the second one.
        let asks = self.entering.borrow_mut().take();
        for owed in asks {
            if !self
                .traps
                .borrow()
                .holds(zgui_input::FocusTrapId::new(owed.trap.get()))
            {
                continue;
            }
            let root_inert = self
                .key_of(owed.root)
                .is_none_or(|key| self.document.borrow().store().is_effectively_inert(key));
            if root_inert {
                continue;
            }
            let inside = {
                use zgui_reactive::prelude::GetUntracked;
                self.focused.get_untracked().is_some_and(|node| {
                    self.contains(owed.root, node)
                        && self
                            .key_of(node)
                            .is_some_and(|key| !self.document.borrow().store().is_effectively_inert(key))
                })
            };
            if inside {
                continue;
            }
            if self.focus_move(owed.root, FocusMove::First).is_some() {
                continue;
            }
            // Nothing inside it can be focused *yet*: a surface that floats beside its trigger is
            // laid out hidden once so that it can be measured before it is placed. The ask is
            // carried to the next frame, and that frame is asked for here because the measurement
            // may be the only other thing that wanted one.
            if self.entering.borrow_mut().carry(owed) {
                use zgui_reactive::FrameWaker;
                self.waker.wake();
            }
        }
    }

    /// How many bytes of text a node's subtree holds, or zero when it names no live node.
    fn text_length(&self, key: NodeKey) -> usize {
        if let Some(value) = self.values.borrow().get(&key) {
            return value.len();
        }
        let document = self.document.borrow();
        match document.store().index_of(key) {
            Some(index) => crate::selection::text_length(document.store(), index),
            None => 0,
        }
    }

    /// The document's own name for a view's handle, when it still names a live node.
    fn key_of(&self, node: NodeId) -> Option<NodeKey> {
        let document = self.document.borrow();
        let key = zgui_view_dom::id::to_document(node)?;
        document.store().index_of(key).map(|_| key)
    }
}

impl ViewHost for RuntimeHost {
    fn border_box(&self, node: NodeId) -> Option<Rect<DevicePx, Device>> {
        let key = self.key_of(node)?;
        let layout = self.layout.borrow();
        let first = *layout.boxes_of(key).first()?;
        layout
            .layout_of(first)
            .map(|resolved| resolved.border_box())
    }

    fn window_box(&self, node: NodeId) -> Option<Rect<DevicePx, Device>> {
        let key = self.key_of(node)?;
        let layout = self.layout.borrow();
        let first = *layout.boxes_of(key).first()?;
        zgui_layout::fragment::transform::placed::window_box(
            &layout,
            first,
            &self.placements.borrow(),
        )
    }

    fn layout_metrics(&self, node: NodeId) -> Option<LayoutMetrics> {
        let key = self.key_of(node)?;
        let document = self.document.borrow();
        let store = document.store();
        let root_key = store.key_of(document.root_index()?);
        if key != root_key && !zgui_input::HitChain::to_root(store, key).contains(root_key) {
            return None;
        }
        let index = store.index_of(key)?;
        let layout = self.layout.borrow();
        let scale = self.scale.get();

        let Some(&box_key) = layout.boxes_of(key).first() else {
            // A styled attached element that generates no layout box (`display: none` or
            // `display: contents`) reports zeroed geometry with its computed display/position,
            // whereas an unstyled node before its first frame answers `None`.
            let style = document.node(index).primary_style()?;
            if layout.root().is_none() {
                return None;
            }
            let display = css_display_keyword(style.get_box().display);
            let position = css_position_keyword(style.get_box().position);
            return Some(LayoutMetrics {
                border_box: Rect::default(),
                content_box: Rect::default(),
                padding: Edges::default(),
                border: Edges::default(),
                margin: style_margins_device(&style, scale),
                content_size: Size::default(),
                scroll_overflow_x: false,
                scroll_overflow_y: false,
                text_truncated: false,
                visible: false,
                display,
                position,
            });
        };

        let layout_node = layout.get(box_key)?;
        let resolved = layout.layout_of(box_key);
        let placed_box = zgui_layout::fragment::transform::placed::window_box(
            &layout,
            box_key,
            &self.placements.borrow(),
        );
        let border_box = match (placed_box, resolved) {
            (Some(placed), _) => placed,
            (None, Some(res)) => res.border_box(),
            (None, None) => return None,
        };

        let style = &layout_node.style;
        let (padding, border, margin, scrollbar_size, local_border_size) =
            if let Some(res) = resolved {
                (
                    res.padding,
                    res.border,
                    res.margin,
                    res.scrollbar_size,
                    res.border_box().size,
                )
            } else {
                let (pad, brd, local_size) = layout
                    .fragments_of_box(box_key)
                    .first()
                    .and_then(|frag_key| layout.fragment(*frag_key))
                    .map_or(
                        (Edges::default(), Edges::default(), border_box.size),
                        |frag| (frag.padding, frag.border, frag.border_box.size),
                    );
                (
                    pad,
                    brd,
                    style_margins_device(style, scale),
                    Size::default(),
                    local_size,
                )
            };

        let content_box = Rect::new(
            Point::new(
                DevicePx(border_box.origin.x.0 + border.left.0 + padding.left.0),
                DevicePx(border_box.origin.y.0 + border.top.0 + padding.top.0),
            ),
            Size::new(
                DevicePx(
                    (border_box.size.width.0
                        - border.left.0
                        - border.right.0
                        - padding.left.0
                        - padding.right.0
                        - scrollbar_size.width.0)
                        .max(0.0),
                ),
                DevicePx(
                    (border_box.size.height.0
                        - border.top.0
                        - border.bottom.0
                        - padding.top.0
                        - padding.bottom.0
                        - scrollbar_size.height.0)
                        .max(0.0),
                ),
            ),
        );
        // `border_box` reflects ancestor CSS transforms (`placed_box`), whereas Parley text lines
        // and Taffy child boxes live in untransformed local layout space.
        let local_content_size = Size::new(
            DevicePx(
                (local_border_size.width.0
                    - border.left.0
                    - border.right.0
                    - padding.left.0
                    - padding.right.0
                    - scrollbar_size.width.0)
                    .max(0.0),
            ),
            DevicePx(
                (local_border_size.height.0
                    - border.top.0
                    - border.bottom.0
                    - padding.top.0
                    - padding.bottom.0
                    - scrollbar_size.height.0)
                    .max(0.0),
            ),
        );

        let scroll_region = zgui_layout::scroll_region::region_of(&layout, box_key);
        let content_size = if let Some(region) = scroll_region {
            region.content
        } else {
            let (union_w, union_h) = box_content_union_extent(&layout, box_key, 0);
            let base = resolved.map_or(local_content_size, |res| res.content_size);
            Size::new(
                DevicePx(base.width.0.max(local_content_size.width.0).max(union_w)),
                DevicePx(base.height.0.max(local_content_size.height.0).max(union_h)),
            )
        };

        let scroll_epsilon = zgui_layout::scroll_region::bar::EPSILON;
        let scroll_overflow_x = scroll_region.is_some_and(|region| {
            region.scrolls_x && region.content.width.0 > region.scrollport.size.width.0 + scroll_epsilon
        });
        let scroll_overflow_y = scroll_region.is_some_and(|region| {
            region.scrolls_y
                && region.content.height.0 > region.scrollport.size.height.0 + scroll_epsilon
        });

        let text_truncated = box_text_truncated(&layout, box_key, local_content_size, scale);
        let visible = style.get_inherited_box().visibility
            == zgui_css::values::size::VisibilityValue::Visible
            && border_box.size.width.0 > 0.0
            && border_box.size.height.0 > 0.0;

        let display = document
            .node(index)
            .primary_style()
            .map_or_else(
                || css_display_keyword(style.get_box().display),
                | authored | css_display_keyword(authored.get_box().display),
            );
        let position = css_position_keyword(style.get_box().position);

        Some(LayoutMetrics {
            border_box,
            content_box,
            padding,
            border,
            margin,
            content_size,
            scroll_overflow_x,
            scroll_overflow_y,
            text_truncated,
            visible,
            display,
            position,
        })
    }

    fn is_rtl(&self, node: NodeId) -> bool {
        let document = self.document.borrow();
        zgui_view_dom::id::to_document(node)
            .and_then(|key| document.store().index_of(key))
            .and_then(|index| document.node(index).primary_style())
            .is_some_and(|style| {
                style.get_inherited_box().direction == zgui_css::values::text::Direction::Rtl
            })
    }

    fn scale(&self) -> f32 {
        self.scale.get()
    }

    fn scroll_position(&self, node: NodeId) -> ScrollPosition {
        let Some(key) = self.key_of(node) else {
            return ScrollPosition::default();
        };
        let layout = self.layout.borrow();
        let Some(first) = layout.boxes_of(key).first().copied() else {
            return ScrollPosition::default();
        };
        let offset = self.scroll.borrow().offset_of(key);
        let Some(region) = zgui_layout::scroll_region::region_of(&layout, first) else {
            return ScrollPosition::default();
        };
        ScrollPosition {
            offset,
            content_size: region.content,
            scrollport: region.scrollport.size,
        }
    }

    fn scroll_to(&self, node: NodeId, target: ScrollTarget, behavior: ScrollBehavior) {
        self.issue(Command::Scroll {
            node,
            target,
            behavior,
        });
    }

    fn freeze_scrolling(&self, frozen: bool) {
        self.issue(Command::FreezeScrolling(frozen));
    }

    fn focus(&self, node: NodeId) {
        self.issue(Command::Focus(Some(node)));
    }

    fn focus_with_reveal(&self, node: NodeId, reveal: bool) {
        if reveal {
            self.issue(Command::FocusReveal(node));
        } else {
            self.issue(Command::Focus(Some(node)));
        }
    }

    fn focused(&self) -> Signal<Option<NodeId>, LocalStorage> {
        self.focused
    }

    fn contains(&self, ancestor: NodeId, other: NodeId) -> bool {
        let (Some(ancestor), Some(other)) = (self.key_of(ancestor), self.key_of(other)) else {
            return false;
        };
        if ancestor == other {
            return true;
        }
        let document = self.document.borrow();
        zgui_input::HitChain::to_root(document.store(), other).contains(ancestor)
    }

    fn focusables(&self, root: NodeId) -> Vec<NodeId> {
        let Some(root) = self.key_of(root) else {
            return Vec::new();
        };
        let document = self.document.borrow();
        let layout = self.layout.borrow();
        zgui_input::focus::order::focusables(document.store(), Some(&layout), root)
            .into_iter()
            .map(zgui_view_dom::id::to_view)
            .collect()
    }

    fn focus_move(&self, root: NodeId, direction: FocusMove) -> Option<NodeId> {
        let sequence = self.focusables(root);
        let keys: Vec<NodeKey> = sequence
            .iter()
            .filter_map(|node| self.key_of(*node))
            .collect();
        let current = {
            use zgui_reactive::prelude::GetUntracked;
            self.focused
                .get_untracked()
                .and_then(|node| self.key_of(node))
        };
        let wrap = self.active_trap().is_some_and(|(_, options)| options.wrap);
        let moved = zgui_input::focus::order::step(&keys, current, translate(direction), wrap)?;
        let node = zgui_view_dom::id::to_view(moved);
        self.issue(Command::Focus(Some(node)));
        Some(node)
    }

    fn push_focus_trap(&self, root: NodeId, options: FocusTrapOptions) -> FocusTrapId {
        let Some(key) = self.key_of(root) else {
            // A trap over a node that no longer exists confines nothing. Installing it would leave
            // a stack entry whose subtree no traversal can reach, which is a window that cannot be
            // tabbed at all until it is removed again.
            return FocusTrapId::new(0);
        };
        // Where focus is *now*, so that removing the trap can put it back. Read here rather than at
        // removal for the reason the whole mechanism exists: by then focus is inside the dialog.
        let held = {
            use zgui_reactive::prelude::GetUntracked;
            self.focused
                .get_untracked()
                .and_then(|node| self.key_of(node))
        };
        let id = self.traps.borrow_mut().push(
            key,
            zgui_input::TrapOptions {
                wrap: options.wrap,
                auto_focus: options.auto_focus,
                restore: options.restore,
            },
            held,
        );
        let id = FocusTrapId::new(id.get());
        if options.auto_focus && !self.document.borrow().store().is_effectively_inert(key) {
            // Recorded rather than done. The surface this trap confines was mounted moments ago
            // and has not been laid out, so it has no boxes and nothing inside it can be focused
            // yet; the frame pays this after layout. See [`Entering`].
            self.entering.borrow_mut().owe(id, root);
            // Nothing else in this frame necessarily wants one, and a menu that opened without a
            // frame to enter it in is a menu the keyboard never reaches.
            use zgui_reactive::FrameWaker;
            self.waker.wake();
        }
        id
    }

    fn add_window_shortcut(&self, node: NodeId) {
        let Some(key) = self.key_of(node) else {
            return;
        };
        let mut shortcuts = self.shortcuts.borrow_mut();
        if !shortcuts.contains(&key) {
            shortcuts.push(key);
        }
    }

    fn remove_window_shortcut(&self, node: NodeId) {
        let Some(key) = self.key_of(node) else {
            return;
        };
        self.shortcuts.borrow_mut().retain(|held| *held != key);
    }

    fn pop_focus_trap(&self, id: FocusTrapId) {
        self.entering.borrow_mut().forget(id);
        let (removed, topmost) = {
            let mut traps = self.traps.borrow_mut();
            let id = zgui_input::FocusTrapId::new(id.get());
            let topmost = traps.is_topmost(id);
            (traps.pop(id), topmost)
        };
        let Some(trap) = removed else {
            return;
        };
        // A trap under a newer one leaves focus where the newer one holds it, and hands it the
        // place it restores to.
        if !trap.options.restore || !topmost {
            return;
        }
        // Focus that moved out of the surface while it went, to a tab a menu entry opened or to
        // the control a press outside landed on, stays where it went.
        if self.focus_left(trap.root) {
            return;
        }
        // Focus goes back to whatever opened the dialog, unless that target is now inert.
        let restore_target = trap
            .restore_to
            .filter(|node| !self.document.borrow().store().is_effectively_inert(*node));
        self.issue_queued(QueuedCommand {
            command: Command::Focus(restore_target.map(zgui_view_dom::id::to_view)),
            restore_from: Some(trap.root),
        });
    }

    fn is_text_entry(&self, node: NodeId) -> bool {
        let Some(key) = self.key_of(node) else {
            return false;
        };
        let document = self.document.borrow();
        crate::editing::Editors::holds_text(&document, key)
    }

    fn selection(&self, node: NodeId) -> Option<Range<usize>> {
        self.selections.of(self.key_of(node)?)
    }

    fn set_selection(&self, node: NodeId, range: Range<usize>) {
        let Some(key) = self.key_of(node) else {
            return;
        };
        let length = self.text_length(key);
        self.selections.set(key, range.clone(), length);
        // The model has to hear about it too, because the caret it types at is its own. Issued
        // rather than written: the model is the window's, and this is called from inside handlers
        // that run in the middle of a frame.
        //
        // The command carries the range as asked. A value written in the same frame reaches the
        // model first, and the model clamps the range against that text when the command lands.
        //
        // What is selected changed, so the frame that shows it is owed. Nothing is marked on the
        // document here: this is called from inside handlers, which run inside an open batch of
        // changes, and the frame that follows is where a caret and a highlight are drawn.
        self.issue(Command::Select { node, range });
    }

    fn select_all(&self, node: NodeId) {
        let Some(key) = self.key_of(node) else {
            return;
        };
        let length = self.text_length(key);
        self.selections.set(key, 0..length, length);
        // To the end of the model's text, which the model finds when the command lands: the
        // document's length counts the bullets of a secure field.
        self.issue(Command::Select {
            node,
            range: 0..usize::MAX,
        });
    }

    fn editable_text(&self, node: NodeId) -> Option<String> {
        let key = self.key_of(node)?;
        if let Some(value) = self.values.borrow().get(&key) {
            return Some(value.clone());
        }
        let document = self.document.borrow();
        let index = document.store().index_of(key)?;
        Some(crate::selection::text_of(document.store(), index))
    }

    fn document_selection(&self) -> Option<DocumentSelectionSnapshot> {
        self.doc_selection.borrow().clone()
    }

    fn set_document_selection(
        &self,
        container: NodeId,
        anchor: (NodeId, usize),
        focus: (NodeId, usize),
    ) {
        if self.key_of(container).is_none()
            || self.key_of(anchor.0).is_none()
            || self.key_of(focus.0).is_none()
        {
            return;
        }
        self.issue(Command::SetDocumentSelection {
            container,
            anchor,
            focus,
        });
    }

    fn clear_document_selection(&self) {
        *self.doc_selection.borrow_mut() = None;
        self.issue(Command::ClearDocumentSelection);
    }

    fn select_document_all(&self, container: NodeId) {
        if self.key_of(container).is_none() {
            return;
        }
        self.issue(Command::SelectDocumentAll(container));
    }

    fn node_text(&self, node: NodeId) -> Option<String> {
        let key = self.key_of(node)?;
        let document = self.document.borrow();
        let index = document.store().index_of(key)?;
        zgui_dom::text::text_of(document.store(), index).map(str::to_owned)
    }

    fn set_value(&self, node: NodeId, text: &str) {
        let Some(key) = self.key_of(node) else {
            return;
        };
        self.values.borrow_mut().insert(key, text.to_owned());
        // Nothing is decided here, not even whether the text differs from what the field holds:
        // the text of an editable element is the editing model's, the model is the window's, and
        // this is called from effects and handlers that run in the middle of a frame. The model
        // answers in the frame this asks for, and it is the model that leaves the caret alone when
        // the value it is handed is the one it already has.
        self.issue(Command::SetValue {
            node,
            text: text.to_owned(),
        });
    }

    fn running_animations(&self, node: NodeId) -> usize {
        let Some(key) = self.key_of(node) else {
            return 0;
        };
        self.animations.borrow().get(&key).copied().unwrap_or(0)
    }

    fn schedule(&self, after: Duration, repeat: Repeat, callback: Rc<dyn Fn()>) -> TimerId {
        self.timers.borrow_mut().schedule(
            self.document_id,
            self.clock.now(),
            after,
            repeat,
            callback,
        )
    }

    fn cancel_timer(&self, timer: TimerId) {
        self.timers.borrow_mut().cancel(timer);
    }

    fn request_frame_callback(&self, callback: Rc<dyn Fn(Timestamp)>) -> FrameRequestId {
        // No wake: a registration is made on the user-interface thread, so the loop is mid-turn
        // and recomputes its deadlines before it parks — the same bargain the timer heap makes.
        self.frame_callbacks
            .borrow_mut()
            .request(self.clock.now(), callback)
    }

    fn cancel_frame_callback(&self, request: FrameRequestId) {
        self.frame_callbacks.borrow_mut().cancel(request);
    }

    fn precedes(&self, first: NodeId, second: NodeId) -> bool {
        if first == second {
            return false;
        }
        let (Some(first), Some(second)) = (self.key_of(first), self.key_of(second)) else {
            return false;
        };
        let document = self.document.borrow();
        crate::order::precedes(document.store(), first, second)
    }

    fn install_stylesheet(&self, name: &str, css: &str) {
        {
            let mut sheets = self.sheets.borrow_mut();
            if sheets.get(name).is_some_and(|installed| installed == css) {
                return;
            }
            sheets.insert(name.to_owned(), css.to_owned());
        }
        self.issue(Command::InstallStylesheet {
            name: name.to_owned(),
            css: css.to_owned(),
        });
    }

    fn remove_stylesheet(&self, name: &str) {
        if self.sheets.borrow_mut().remove(name).is_none() {
            return;
        }
        self.issue(Command::RemoveStylesheet {
            name: name.to_owned(),
        });
    }
}

/// The input system's name for a direction the view layer named.
///
/// Two enumerations rather than one because the view layer must not depend on the input system,
/// and both are closed sets that this one function keeps in step.
fn translate(direction: FocusMove) -> zgui_input::FocusDirection {
    match direction {
        FocusMove::First => zgui_input::FocusDirection::First,
        FocusMove::Last => zgui_input::FocusDirection::Last,
        FocusMove::Next => zgui_input::FocusDirection::Next,
        FocusMove::Prev => zgui_input::FocusDirection::Prev,
        // A direction this build has never heard of moves focus forwards, which is what every
        // traversal a component writes means by "onwards".
        _ => zgui_input::FocusDirection::Next,
    }
}

fn css_display_keyword(display: zgui_css::values::size::DisplayValue) -> &'static str {
    use zgui_css::values::size::{DisplayInside, DisplayOutside};
    match display.inside() {
        DisplayInside::None => "none",
        DisplayInside::Contents => "contents",
        DisplayInside::Flex => {
            if display.outside() == DisplayOutside::Inline {
                "inline-flex"
            } else {
                "flex"
            }
        }
        DisplayInside::Grid => {
            if display.outside() == DisplayOutside::Inline {
                "inline-grid"
            } else {
                "grid"
            }
        }
        DisplayInside::Flow => match display.outside() {
            DisplayOutside::None => "none",
            DisplayOutside::TableCaption => "table-caption",
            DisplayOutside::Inline => {
                if display.is_list_item() {
                    "inline list-item"
                } else {
                    "inline"
                }
            }
            DisplayOutside::Block | DisplayOutside::InternalTable => {
                if display.is_list_item() {
                    "list-item"
                } else {
                    "block"
                }
            }
        },
        DisplayInside::FlowRoot => {
            if display.outside() == DisplayOutside::Inline {
                "inline-block"
            } else {
                "flow-root"
            }
        }
        DisplayInside::Table => {
            if display.outside() == DisplayOutside::Inline {
                "inline-table"
            } else {
                "table"
            }
        }
        DisplayInside::TableRowGroup => "table-row-group",
        DisplayInside::TableHeaderGroup => "table-header-group",
        DisplayInside::TableFooterGroup => "table-footer-group",
        DisplayInside::TableRow => "table-row",
        DisplayInside::TableCell => "table-cell",
        DisplayInside::TableColumnGroup => "table-column-group",
        DisplayInside::TableColumn => "table-column",
    }
}

fn css_position_keyword(position: zgui_css::values::size::PositionValue) -> &'static str {
    use zgui_css::values::size::PositionValue;
    match position {
        PositionValue::Static => "static",
        PositionValue::Relative => "relative",
        PositionValue::Sticky => "sticky",
        PositionValue::Absolute => "absolute",
        PositionValue::Fixed => "fixed",
    }
}

fn style_margins_device(style: &zgui_css::ComputedStyle, scale: f32) -> Edges<DevicePx> {
    let px = |value: &zgui_css::values::size::MarginValue| -> DevicePx {
        match value {
            zgui_css::values::size::MarginValue::LengthPercentage(inner)
            | zgui_css::values::size::MarginValue::AnchorContainingCalcFunction(inner) => inner
                .to_length()
                .map_or(DevicePx(0.0), |len| DevicePx(len.px() * scale)),
            _ => DevicePx(0.0),
        }
    };
    let margin = style.get_margin();
    Edges {
        top: px(&margin.margin_top),
        right: px(&margin.margin_right),
        bottom: px(&margin.margin_bottom),
        left: px(&margin.margin_left),
    }
}

fn inline_lines_extent(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
) -> Option<(f32, f32)> {
    let inline = layout.inline_resolution(box_key)?;
    let mut max_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    for line in &inline.lines {
        max_w = max_w.max(line.offset + line.width);
        max_h = max_h.max(line.top + line.height());
    }
    Some((max_w, max_h))
}

fn box_content_union_extent(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
    depth: usize,
) -> (f32, f32) {
    let mut max_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    if let Some((iw, ih)) = inline_lines_extent(layout, box_key) {
        max_w = max_w.max(iw);
        max_h = max_h.max(ih);
    }
    if depth >= 64 {
        return (max_w, max_h);
    }
    let Some(node) = layout.get(box_key) else {
        return (max_w, max_h);
    };
    let (inset_left, inset_top) = layout.layout_of(box_key).map_or((0.0, 0.0), |res| {
        (
            res.border.left.0 + res.padding.left.0,
            res.border.top.0 + res.padding.top.0,
        )
    });
    for &child_key in &node.children {
        let Some(child_node) = layout.get(child_key) else {
            continue;
        };
        if let Some(child_resolved) = layout.layout_of(child_key) {
            let rel_x = child_resolved.origin.x.0 - inset_left;
            let rel_y = child_resolved.origin.y.0 - inset_top;
            max_w = max_w.max(rel_x + child_resolved.size.width.0);
            max_h = max_h.max(rel_y + child_resolved.size.height.0);
            let child_box = child_node.style.get_box();
            let clips_x = child_box.overflow_x != zgui_css::values::size::OverflowValue::Visible;
            let clips_y = child_box.overflow_y != zgui_css::values::size::OverflowValue::Visible;
            if !clips_x || !clips_y {
                let (sub_w, sub_h) = box_content_union_extent(layout, child_key, depth + 1);
                let child_content_x =
                    rel_x + child_resolved.border.left.0 + child_resolved.padding.left.0;
                let child_content_y =
                    rel_y + child_resolved.border.top.0 + child_resolved.padding.top.0;
                if !clips_x {
                    max_w = max_w.max(child_content_x + sub_w);
                }
                if !clips_y {
                    max_h = max_h.max(child_content_y + sub_h);
                }
            }
        } else if let Some((iw, ih)) = inline_lines_extent(layout, child_key) {
            max_w = max_w.max(iw);
            max_h = max_h.max(ih);
        }
    }
    (max_w, max_h)
}

fn ifc_truncated_against(
    layout: &LayoutStore,
    ifc_key: zgui_dom::side::BoxKey,
    clip_style: &zgui_css::ComputedStyle,
    available: Size<DevicePx, Device>,
    offset_x: f32,
    offset_y: f32,
    scale: f32,
) -> bool {
    let Some(inline) = layout.inline_resolution(ifc_key) else {
        return false;
    };
    if inline.lines.iter().any(|line| line.ellipsis.is_some()) {
        return true;
    }
    let tolerance = 0.5 * scale.max(0.0);
    let box_style = clip_style.get_box();
    let clips_x = matches!(
        box_style.overflow_x,
        zgui_css::values::size::OverflowValue::Hidden | zgui_css::values::size::OverflowValue::Clip
    );
    let clips_y = matches!(
        box_style.overflow_y,
        zgui_css::values::size::OverflowValue::Hidden | zgui_css::values::size::OverflowValue::Clip
    );
    if clips_x
        && inline.lines.iter().any(|line| {
            (offset_x + line.offset + line.width) > available.width.0 + tolerance
                || (offset_x + line.offset) < -tolerance
        })
    {
        return true;
    }
    if clips_y
        && inline
            .lines
            .iter()
            .any(|line| (offset_y + line.top + line.height()) > available.height.0 + tolerance)
    {
        return true;
    }
    false
}

fn box_text_truncated(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
    content_size: Size<DevicePx, Device>,
    scale: f32,
) -> bool {
    let Some(node) = layout.get(box_key) else {
        return false;
    };
    if ifc_truncated_against(layout, box_key, &node.style, content_size, 0.0, 0.0, scale) {
        return true;
    }
    let (inset_left, inset_top) = layout.layout_of(box_key).map_or((0.0, 0.0), |res| {
        (
            res.border.left.0 + res.padding.left.0,
            res.border.top.0 + res.padding.top.0,
        )
    });
    for &child_key in &node.children {
        let Some(child_node) = layout.get(child_key) else {
            continue;
        };
        let (rel_x, rel_y) = layout.layout_of(child_key).map_or((0.0, 0.0), |child_res| {
            (
                child_res.origin.x.0 + child_res.border.left.0 + child_res.padding.left.0
                    - inset_left,
                child_res.origin.y.0 + child_res.border.top.0 + child_res.padding.top.0 - inset_top,
            )
        });
        if child_node.source.is_none()
            || (child_node.style.get_box().overflow_x
                == zgui_css::values::size::OverflowValue::Visible
                && child_node.style.get_box().overflow_y
                    == zgui_css::values::size::OverflowValue::Visible)
        {
            if ifc_truncated_against(
                layout,
                child_key,
                &node.style,
                content_size,
                rel_x,
                rel_y,
                scale,
            ) {
                return true;
            }
        }
    }
    if node.fc == zgui_layout::node::kind::FormattingContext::Inline {
        let mut cursor = node.parent;
        while let Some(parent_key) = cursor {
            let Some(parent_node) = layout.get(parent_key) else {
                break;
            };
            if parent_node.fc != zgui_layout::node::kind::FormattingContext::Inline {
                let clip_key = if parent_node.source.is_none() {
                    parent_node.parent.unwrap_or(parent_key)
                } else {
                    parent_key
                };
                if let (Some(clip_node), Some(clip_res)) =
                    (layout.get(clip_key), layout.layout_of(clip_key))
                {
                    if ifc_truncated_against(
                        layout,
                        parent_key,
                        &clip_node.style,
                        clip_res.content_box().size,
                        0.0,
                        0.0,
                        scale,
                    ) {
                        return true;
                    }
                }
                break;
            }
            cursor = parent_node.parent;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::Command;

    #[test]
    fn a_loaded_value_is_debugged_as_its_length() {
        let node = zgui_view::NodeId::from_u64(1 << 32 | 3).expect("a live handle");
        let command = Command::SetValue {
            node,
            text: "hunter2".to_owned(),
        };
        let printed = format!("{command:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("<7 bytes>"), "{printed}");
        assert!(printed.starts_with("SetValue"), "{printed}");
        assert_eq!(
            format!("{:?}", Command::FreezeScrolling(true)),
            "FreezeScrolling(true)"
        );
    }

    #[test]
    fn an_edit_is_debugged_without_its_text() {
        let edited = crate::editing::Edited {
            handled: true,
            clipboard: Some("hunter2".to_owned()),
            value: Some("hunter2!".to_owned()),
            ..Default::default()
        };
        let printed = format!("{edited:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(
            printed.contains("<7 bytes>") && printed.contains("<8 bytes>"),
            "{printed}"
        );
    }
}
