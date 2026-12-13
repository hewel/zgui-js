//! Opaque node identity, synchronous topology, and turn-boundary reclamation.

use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt;
use std::sync::Arc;

use zgui::view::{DocumentId, DomHandle, ElementName, NodeId, OverlayLayer};

/// A borrowed reference to a node in one session generation and native document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handle {
    session: u64,
    generation: u64,
    document: DocumentId,
    token: u64,
}

impl Handle {
    /// The bridge-local token; this is not a native node identifier.
    pub fn token(self) -> u64 {
        self.token
    }

    /// The native document this handle belongs to.
    pub fn document(self) -> DocumentId {
        self.document
    }
}

/// An owned bridge-tree record for Rust-side inspection, not a JavaScript value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotNode {
    pub token: u64,
    pub parent: Option<u64>,
    pub native: NodeId,
    pub kind: &'static str,
    pub test_id: Option<String>,
}

/// A bounded, stable preorder projection of the attached live bridge tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub nodes: Vec<SnapshotNode>,
    pub truncated: bool,
    pub metadata_revision: u64,
}

/// A rejected bridge operation. Validation happens before native mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    WrongSession,
    WrongGeneration,
    WrongDocument,
    StaleHandle,
    Disposed,
    TurnNotActive,
    UnsupportedTag(String),
    NodeLimit,
    RootBoundary,
    NotText,
    TextParent,
    EditableParent,
    NotEditable,
    NotField,
    NotImage,
    ImageParent,
    /// A vector-only drawing property was assigned to another kind of node.
    NotVector,
    VectorParent,
    WrongParent,
    InvalidAnchor,
    Cycle,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongSession => f.write_str("node belongs to another session"),
            Self::WrongGeneration => f.write_str("node belongs to another session generation"),
            Self::WrongDocument => f.write_str("node belongs to another native document"),
            Self::StaleHandle => f.write_str("native node handle is stale"),
            Self::Disposed => f.write_str("node registry has been disposed"),
            Self::TurnNotActive => {
                f.write_str("native mutation requires an active structural turn")
            }
            Self::UnsupportedTag(tag) => write!(f, "unsupported native element: {tag}"),
            Self::NodeLimit => f.write_str("native node allocation limit reached"),
            Self::RootBoundary => {
                f.write_str("the host-owned root cannot be detached or reparented")
            }
            Self::NotText => f.write_str("node is not a text node"),
            Self::TextParent => f.write_str("text nodes cannot contain children"),
            Self::EditableParent => {
                f.write_str("editable controls cannot contain reconciled children")
            }
            Self::NotEditable => {
                f.write_str("value, defaultValue, and readOnly require a field or editor")
            }
            Self::NotField => f.write_str("secure requires a field"),
            Self::NotImage => f.write_str("src requires an image element"),
            Self::ImageParent => f.write_str("image elements cannot contain reconciled children"),
            Self::NotVector => f.write_str("drawing properties require a vector element"),
            Self::VectorParent => f.write_str("vector elements cannot contain reconciled children"),
            Self::WrongParent => f.write_str("node is not a child of the supplied parent"),
            Self::InvalidAnchor => {
                f.write_str("insertion anchor is not a child of the supplied parent")
            }
            Self::Cycle => f.write_str("insertion would create a topology cycle"),
        }
    }
}

impl std::error::Error for BridgeError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Root,
    Box,
    Row,
    Column,
    Stack,
    TextElement,
    Label,
    Scroll,
    Control,
    Field,
    Editor,
    Text,
    Image,
    Vector,
    Portal,
}

impl Kind {
    pub(crate) fn from_tag_id(tag_id: u8) -> Result<(Self, &'static str), BridgeError> {
        match tag_id {
            0 => Ok((Self::Box, "box")),
            1 => Ok((Self::Row, "row")),
            2 => Ok((Self::Column, "column")),
            3 => Ok((Self::Stack, "stack")),
            4 => Ok((Self::TextElement, "text")),
            5 => Ok((Self::Label, "label")),
            6 => Ok((Self::Scroll, "scroll")),
            7 => Ok((Self::Control, "control")),
            8 => Ok((Self::Field, "field")),
            9 => Ok((Self::Editor, "editor")),
            10 => Ok((Self::Image, "image")),
            11 => Ok((Self::Vector, "vector")),
            _ => Err(BridgeError::UnsupportedTag(format!("#{tag_id}"))),
        }
    }

    pub(crate) fn check_can_contain_children(self) -> Result<(), BridgeError> {
        match self {
            Self::Text => Err(BridgeError::TextParent),
            Self::Field | Self::Editor => Err(BridgeError::EditableParent),
            Self::Image => Err(BridgeError::ImageParent),
            Self::Vector => Err(BridgeError::VectorParent),
            _ => Ok(()),
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Root => "mount root",
            Self::Box | Self::Portal => "box",
            Self::Row => "row",
            Self::Column => "column",
            Self::Stack => "stack",
            Self::Text | Self::TextElement => "text",
            Self::Label => "label",
            Self::Scroll => "scroll",
            Self::Control => "control",
            Self::Field => "field",
            Self::Editor => "editor",
            Self::Image => "image",
            Self::Vector => "vector",
        }
    }

    fn category(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Field | Self::Editor | Self::Image | Self::Vector | Self::Text => self.tag(),
            Self::Portal => "portal",
            Self::Box
            | Self::Row
            | Self::Column
            | Self::Stack
            | Self::TextElement
            | Self::Label
            | Self::Scroll
            | Self::Control => "element",
        }
    }
}

const LARGE_CHILD_COUNT: u32 = 501;

/// Maximum native arena index stored in the dense reverse lookup vector before falling back to
/// `native_overflow` for synthetic/sparse handles.
const MAX_DENSE_NATIVE_SLOTS: usize = 1 << 22;

/// An attached element with more than 500 direct children in a settled bridge turn.
#[derive(Debug)]
#[non_exhaustive]
pub struct LargeChildrenWarning {
    pub parent_tag: &'static str,
    pub child_count: usize,
    pub source: Option<String>,
}

#[derive(Default)]
struct LargeChildrenWatch {
    parents: FxHashSet<u64>,
    sources: FxHashMap<u64, String>,
    topology_changed: bool,
}

pub(crate) enum TemplateNodeKind {
    Element { kind: Kind, tag: &'static str },
    Text(Arc<str>),
}

pub(crate) struct TemplateNodeSpec {
    pub(crate) kind: TemplateNodeKind,
    pub(crate) parent: Option<usize>,
}

struct PortalRecord {
    slot: u32,
    marker: NodeId,
    layer: OverlayLayer,
}

/// Optional 32-bit slot index (`u32::MAX` denotes `None`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(transparent)]
struct OptSlot(u32);

impl OptSlot {
    const NONE: Self = Self(u32::MAX);

    #[inline]
    const fn some(slot: u32) -> Self {
        debug_assert!(slot != u32::MAX);
        Self(slot)
    }

    #[inline]
    const fn get(self) -> Option<u32> {
        if self.0 == u32::MAX {
            None
        } else {
            Some(self.0)
        }
    }

    #[inline]
    const fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline]
    const fn is_some(self) -> bool {
        self.0 != u32::MAX
    }
}

#[inline]
const fn pack_token(slot: u32, generation: u32) -> u64 {
    ((generation as u64) << 32) | (slot as u64)
}

#[inline]
const fn unpack_token(token: u64) -> (u32, u32) {
    (token as u32, (token >> 32) as u32)
}

/// Compact 48-byte generational node slot.
///
/// `native` uses `NonZeroU64`'s niche so `None` represents a vacant slot without extra tag bytes.
struct Slot {
    native: Option<NodeId>,
    generation: u32,
    kind: Kind,
    pending_detach: bool,
    has_test_id: bool,
    parent: OptSlot,
    first: OptSlot,
    last: OptSlot,
    previous: OptSlot,
    next: OptSlot,
    child_count: u32,
    portal_count: u32,
    attachment_count: u32,
}

impl Slot {
    #[inline]
    const fn occupied(native: NodeId, generation: u32, kind: Kind) -> Self {
        Self {
            native: Some(native),
            generation,
            kind,
            pending_detach: false,
            has_test_id: false,
            parent: OptSlot::NONE,
            first: OptSlot::NONE,
            last: OptSlot::NONE,
            previous: OptSlot::NONE,
            next: OptSlot::NONE,
            child_count: 0,
            portal_count: 0,
            attachment_count: 0,
        }
    }
}

/// Owns JS-created nodes, but only borrows the host root.
///
/// Sibling links make traversal and splicing O(1); cycle checks walk the ancestor
/// chain. A removed tree is usable only until `finish_turn`. Never-linked trees
/// survive successful turns and are reclaimed on disposal. Native frame ending
/// remains the host's responsibility.
pub struct NodeRegistry {
    dom: DomHandle,
    root: Handle,
    slots: Vec<Slot>,
    free: Vec<u32>,
    live_owned: usize,
    /// Dense reverse table mapping `native.as_u64() as u32` -> registry slot (`u32::MAX` = empty).
    native_slots: Vec<u32>,
    /// Cold overflow reverse map for sparse synthetic `NodeId`s or colliding low-32-bit indices.
    native_overflow: FxHashMap<NodeId, u32>,
    /// Sparse diagnostic `testId` storage so production nodes pay zero inline `String` bytes.
    test_ids: FxHashMap<u32, String>,
    max_nodes: usize,
    pending: Vec<u64>,
    turn_active: bool,
    disposed: bool,
    metadata_revision: u64,
    nodes_created: u64,
    nodes_removed: u64,
    /// Live portals kept in monotonic creation order so overlay re-sync preserves stacking order.
    portals: Vec<PortalRecord>,
    portal_parking: Option<NodeId>,
    large_children: Option<Box<LargeChildrenWatch>>,
}

impl NodeRegistry {
    /// Borrows a live host-owned root. Session generations must have unique IDs.
    pub fn new(
        dom: DomHandle,
        root: NodeId,
        session: u64,
        generation: u64,
        max_nodes: usize,
    ) -> Self {
        assert!(dom.is_live(root), "registry root must be live");
        let handle = Handle {
            session,
            generation,
            document: root.document(),
            token: 0,
        };
        let mut registry = Self {
            dom,
            root: handle,
            slots: vec![Slot::occupied(root, 0, Kind::Root)],
            free: Vec::new(),
            live_owned: 0,
            native_slots: Vec::new(),
            native_overflow: FxHashMap::default(),
            test_ids: FxHashMap::default(),
            max_nodes,
            pending: Vec::new(),
            turn_active: false,
            disposed: false,
            metadata_revision: 0,
            nodes_created: 0,
            nodes_removed: 0,
            portals: Vec::new(),
            portal_parking: None,
            large_children: None,
        };
        registry.insert_native_lookup(root, 0);
        registry
    }

    /// Returns the boundary handle, which never exposes its native parent/siblings.
    pub fn root(&self) -> Handle {
        self.root
    }

    pub(crate) fn node_limit(&self) -> usize {
        self.max_nodes
    }

    /// Copies at most `max_nodes` attached live records, including root token 0.
    /// Detached and never-attached subtrees are excluded. A disposed registry or
    /// dead root produces an empty snapshot; `truncated` means a live node was
    /// omitted by the limit. Native IDs remain valid only while their nodes live.
    /// This does not mutate the tree or enter JavaScript.
    pub fn snapshot(&self, max_nodes: usize) -> Snapshot {
        let mut snapshot = Snapshot {
            nodes: Vec::new(),
            truncated: false,
            metadata_revision: self.metadata_revision,
        };
        if self.disposed || self.slots.is_empty() {
            return snapshot;
        }
        let mut current = OptSlot::some(0);
        while let Some(slot_idx) = current.get() {
            let slot = &self.slots[slot_idx as usize];
            let Some(native) = slot.native else {
                break;
            };
            if self.dom.is_live(native) {
                if snapshot.nodes.len() == max_nodes {
                    snapshot.truncated = true;
                    break;
                }
                let token = pack_token(slot_idx, slot.generation);
                let parent = slot.parent.get().map(|p| self.slot_token(p));
                let test_id = if slot.has_test_id {
                    self.test_ids.get(&slot_idx).cloned()
                } else {
                    None
                };
                snapshot.nodes.push(SnapshotNode {
                    token,
                    parent,
                    native,
                    test_id,
                    kind: slot.kind.category(),
                });
                if slot.first.is_some() {
                    current = slot.first;
                    continue;
                }
            }
            // Ascend through completed subtrees without recursion or a work stack.
            let mut completed = slot_idx;
            current = loop {
                let slot = &self.slots[completed as usize];
                if slot.next.is_some() {
                    break slot.next;
                }
                match slot.parent.get() {
                    Some(parent) => completed = parent,
                    None => break OptSlot::NONE,
                }
            };
        }
        snapshot
    }

    /// Revision of project-owned metadata, independent of native DOM/layout state.
    pub fn metadata_revision(&self) -> u64 {
        self.metadata_revision
    }

    /// Diagnostic metadata follows handle lifetime; it is not a native attribute.
    pub fn set_test_id(
        &mut self,
        handle: Handle,
        value: Option<String>,
    ) -> Result<(), BridgeError> {
        self.check_turn()?;
        let (slot_idx, slot) = self.validate_slot(handle)?;
        let current = if slot.has_test_id {
            self.test_ids.get(&slot_idx).map(String::as_str)
        } else {
            None
        };
        if current != value.as_deref() {
            match value {
                Some(text) => {
                    self.test_ids.insert(slot_idx, text);
                    self.slots[slot_idx as usize].has_test_id = true;
                }
                None => {
                    self.test_ids.remove(&slot_idx);
                    self.slots[slot_idx as usize].has_test_id = false;
                }
            }
            self.metadata_revision += 1;
        }
        Ok(())
    }

    pub(crate) fn enable_large_children_warnings(&mut self) {
        assert!(
            self.live_count() == 0,
            "enable child diagnostics before creating bridge nodes"
        );
        self.large_children = Some(Box::default());
    }

    pub(crate) fn disable_large_children_warnings(&mut self) {
        self.large_children = None;
    }

    pub(crate) fn record_dev_source(&mut self, token: u64, source: Option<String>) {
        if let Some(watch) = &mut self.large_children {
            if let Some(source) = source {
                watch.sources.insert(token, source);
            } else {
                watch.sources.remove(&token);
            }
        }
    }

    pub(crate) fn large_children_warning(&mut self) -> Option<LargeChildrenWarning> {
        let watch = self.large_children.as_mut()?;
        if !std::mem::take(&mut watch.topology_changed) {
            return None;
        }
        // A subtree can be built detached and attached later without another
        // insertion at the large parent. Only inspect threshold candidates.
        let watch = self.large_children.as_ref()?;
        let parent_token = watch
            .parents
            .iter()
            .copied()
            .filter(|&token| self.attached(token))
            .min()?;
        let (parent_slot, _) = self.live_slot(parent_token)?;
        let parent_tag = self.slots[parent_slot as usize].kind.tag();
        let child_count = self.slots[parent_slot as usize].child_count as usize;
        let first_child = self.slots[parent_slot as usize].first;
        let mut child_tokens = Vec::new();
        let mut cursor = first_child;
        while let Some(child_slot) = cursor.get() {
            child_tokens.push(self.slot_token(child_slot));
            cursor = self.slots[child_slot as usize].next;
        }
        let sources = &mut self.large_children.as_mut()?.sources;
        let source = sources.remove(&parent_token).or_else(|| {
            for child_token in child_tokens {
                if let Some(source) = sources.remove(&child_token) {
                    return Some(source);
                }
            }
            None
        });
        Some(LargeChildrenWarning {
            parent_tag,
            child_count,
            source,
        })
    }

    pub(crate) fn dom_handle(&self) -> DomHandle {
        self.dom.clone()
    }

    pub(crate) fn stylesheet_prefix(&self) -> String {
        format!("zgui-js-{}-{}-", self.root.session, self.root.generation)
    }

    /// Editor-owned descendants retarget to the nearest public control wrapper.
    pub(crate) fn event_handle(&self, mut native: NodeId) -> Option<Handle> {
        if self.disposed || native.document() != self.root.document {
            return None;
        }
        loop {
            if let Some(slot_idx) = self.lookup_native_slot(native) {
                let handle = self.handle(self.slot_token(slot_idx));
                return self.validate_slot(handle).ok().map(|_| handle);
            }
            native = self.dom.parent(native)?;
        }
    }

    /// Exact reverse lookup for a live native node owned by this bridge's mount region.
    pub(crate) fn handle_for_native(&self, native: NodeId) -> Option<Handle> {
        if self.disposed || native.document() != self.root.document {
            return None;
        }
        let slot_idx = self.lookup_native_slot(native)?;
        let handle = self.handle(self.slot_token(slot_idx));
        self.validate_slot(handle).ok().map(|_| handle)
    }

    /// Validates a bridge-local token and reconstructs its live [`Handle`].
    pub(crate) fn handle_for_token(&self, token: u64) -> Result<Handle, BridgeError> {
        let handle = self.handle(token);
        self.validate_slot(handle)?;
        Ok(handle)
    }

    /// Starts an outermost synchronous update. Nested turns are a host error.
    pub fn begin_turn(&mut self) {
        assert!(!self.disposed, "cannot begin a disposed registry turn");
        assert!(!self.turn_active, "structural turns cannot be nested");
        self.turn_active = true;
    }

    pub fn create_element(&mut self, tag: &str) -> Result<Handle, BridgeError> {
        self.check_allocation(1)?;
        let kind = match tag {
            "field" => Kind::Field,
            "editor" => Kind::Editor,
            "image" => Kind::Image,
            "vector" => Kind::Vector,
            "box" => Kind::Box,
            "row" => Kind::Row,
            "column" => Kind::Column,
            "stack" => Kind::Stack,
            "text" => Kind::TextElement,
            "label" => Kind::Label,
            "scroll" => Kind::Scroll,
            "control" => Kind::Control,
            _ => return Err(BridgeError::UnsupportedTag(tag.to_owned())),
        };
        let native = self.dom.create_element(ElementName::new(tag));
        Ok(self.register(native, kind).1)
    }

    /// Integer tag-ID fast path avoiding per-call JS-to-Rust tag string allocation.
    pub fn create_element_by_id(&mut self, tag_id: u8) -> Result<Handle, BridgeError> {
        self.check_allocation(1)?;
        let (kind, tag) = Kind::from_tag_id(tag_id)?;
        let native = self.dom.create_element(ElementName::new(tag));
        Ok(self.register(native, kind).1)
    }

    /// Creates an element and attaches one real raw text child in a single registry operation.
    pub(crate) fn create_element_with_text_by_id(
        &mut self,
        tag_id: u8,
        text: &str,
    ) -> Result<(Handle, NodeId), BridgeError> {
        let (kind, tag) = Kind::from_tag_id(tag_id)?;
        kind.check_can_contain_children()?;
        self.check_allocation(2)?;
        let el_native = self.dom.create_element(ElementName::new(tag));
        let (el_slot, el_handle) = self.register(el_native, kind);
        let text_native = self.dom.create_text(text);
        let (text_slot, _) = self.register(text_native, Kind::Text);
        self.dom.insert(el_native, text_native, None);
        self.link_fresh_child(el_slot, text_slot);
        Ok((el_handle, el_native))
    }

    /// Instantiates a validated pre-order static node tree plus initial dynamic text children in
    /// one atomic registry pass.
    pub(crate) fn instantiate_template_with_texts(
        &mut self,
        nodes: &[TemplateNodeSpec],
        child_texts: &[(usize, &str)],
        out: &mut Vec<(Handle, NodeId)>,
    ) -> Result<(), BridgeError> {
        let total = nodes
            .len()
            .checked_add(child_texts.len())
            .ok_or(BridgeError::NodeLimit)?;
        self.check_allocation(total)?;
        let need_grow = total.saturating_sub(self.free.len());
        if need_grow > 0 {
            self.slots.reserve(need_grow);
        }
        out.clear();
        out.reserve(nodes.len());
        for node in nodes {
            let (native, kind) = match &node.kind {
                TemplateNodeKind::Element { kind, tag } => {
                    (self.dom.create_element(ElementName::new(tag)), *kind)
                }
                TemplateNodeKind::Text(text) => (self.dom.create_text(text), Kind::Text),
            };
            let (slot, handle) = self.register(native, kind);
            if let Some(parent_idx) = node.parent {
                let (parent_handle, parent_native) = out[parent_idx];
                self.dom.insert(parent_native, native, None);
                self.link_fresh_child(unpack_token(parent_handle.token).0, slot);
            }
            out.push((handle, native));
        }
        for &(parent_idx, text) in child_texts {
            let (parent_handle, parent_native) = out[parent_idx];
            let text_native = self.dom.create_text(text);
            let (text_slot, _) = self.register(text_native, Kind::Text);
            self.dom.insert(parent_native, text_native, None);
            self.link_fresh_child(unpack_token(parent_handle.token).0, text_slot);
        }
        Ok(())
    }

    #[inline]
    fn link_fresh_child(&mut self, parent_slot: u32, child_slot: u32) {
        let previous = self.slots[parent_slot as usize].last;
        if let Some(prev_slot) = previous.get() {
            self.slots[prev_slot as usize].next = OptSlot::some(child_slot);
        } else {
            self.slots[parent_slot as usize].first = OptSlot::some(child_slot);
        }
        self.slots[parent_slot as usize].last = OptSlot::some(child_slot);
        if let Some(watch) = &mut self.large_children {
            let parent_entry = &mut self.slots[parent_slot as usize];
            let parent_token = pack_token(parent_slot, parent_entry.generation);
            parent_entry.child_count += 1;
            if parent_entry.child_count == LARGE_CHILD_COUNT {
                watch.parents.insert(parent_token);
            }
            watch.topology_changed = true;
        }
        let child = &mut self.slots[child_slot as usize];
        child.parent = OptSlot::some(parent_slot);
        child.previous = previous;
    }

    pub fn create_portal(&mut self, layer: OverlayLayer) -> Result<Handle, BridgeError> {
        self.check_allocation(1)?;
        let parking = match self.portal_parking {
            Some(node) => node,
            None => {
                let node = self.dom.create_element(ElementName::new("box"));
                self.dom.set_style_text(node, Some("display: none"));
                self.portal_parking = Some(node);
                node
            }
        };
        let native = self.dom.create_element(ElementName::new("box"));
        self.dom.set_style_text(native, Some("display: contents"));
        self.dom.insert(parking, native, None);
        let marker = self.dom.create_marker();
        let (slot, handle) = self.register(native, Kind::Portal);
        self.slots[slot as usize].portal_count = 1;
        self.portals.push(PortalRecord {
            slot,
            marker,
            layer,
        });
        Ok(handle)
    }

    pub fn create_text(&mut self, text: &str) -> Result<Handle, BridgeError> {
        self.check_allocation(1)?;
        let native = self.dom.create_text(text);
        Ok(self.register(native, Kind::Text).1)
    }

    pub fn replace_text(&mut self, node: Handle, text: &str) -> Result<(), BridgeError> {
        self.check_turn()?;
        let (_, slot) = self.validate_slot(node)?;
        if slot.kind != Kind::Text {
            return Err(BridgeError::NotText);
        }
        let native = slot.native.expect("validated live slot");
        if !self.dom.text_is(native, text) {
            self.dom.set_text(native, text);
        }
        Ok(())
    }

    pub fn is_text(&self, node: Handle) -> Result<bool, BridgeError> {
        Ok(self.validate_slot(node)?.1.kind == Kind::Text)
    }

    pub(crate) fn require_editable(&self, node: Handle) -> Result<(), BridgeError> {
        if matches!(self.validate_slot(node)?.1.kind, Kind::Field | Kind::Editor) {
            Ok(())
        } else {
            Err(BridgeError::NotEditable)
        }
    }

    pub(crate) fn require_field(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate_slot(node)?.1.kind == Kind::Field {
            Ok(())
        } else {
            Err(BridgeError::NotField)
        }
    }

    pub(crate) fn require_image(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate_slot(node)?.1.kind == Kind::Image {
            Ok(())
        } else {
            Err(BridgeError::NotImage)
        }
    }

    pub(crate) fn require_vector(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate_slot(node)?.1.kind == Kind::Vector {
            Ok(())
        } else {
            Err(BridgeError::NotVector)
        }
    }

    pub fn insert(
        &mut self,
        parent: Handle,
        node: Handle,
        anchor: Option<Handle>,
    ) -> Result<(), BridgeError> {
        self.insert_tracking_attachments(parent, node, anchor)
            .map(|_| ())
    }

    pub(crate) fn insert_tracking_attachments(
        &mut self,
        parent: Handle,
        node: Handle,
        anchor: Option<Handle>,
    ) -> Result<bool, BridgeError> {
        self.check_turn()?;
        let (parent_slot, parent_rec) = self.validate_slot(parent)?;
        let parent_native = parent_rec.native.expect("validated live slot");
        let parent_kind = parent_rec.kind;
        let (node_slot, _) = self.validate_slot(node)?;
        let node_native = self.placement_native(node_slot);
        if node == self.root {
            return Err(BridgeError::RootBoundary);
        }
        parent_kind.check_can_contain_children()?;
        let anchor_slot_and_native = if let Some(anchor) = anchor {
            let (anchor_slot, anchor_rec) = self.validate_slot(anchor)?;
            if anchor_rec.parent != OptSlot::some(parent_slot) {
                return Err(BridgeError::InvalidAnchor);
            }
            Some((anchor_slot, self.placement_native(anchor_slot)))
        } else {
            None
        };
        let anchor_opt = anchor_slot_and_native.map_or(OptSlot::NONE, |(s, _)| OptSlot::some(s));
        let anchor_native = anchor_slot_and_native.map(|(_, n)| n);

        if self.slots[node_slot as usize].first.is_none() {
            if parent_slot == node_slot {
                return Err(BridgeError::Cycle);
            }
        } else {
            let mut ancestor = OptSlot::some(parent_slot);
            while let Some(cur) = ancestor.get() {
                if cur == node_slot {
                    return Err(BridgeError::Cycle);
                }
                ancestor = self.slots[cur as usize].parent;
            }
        }
        let slot = &self.slots[node_slot as usize];
        if slot.parent == OptSlot::some(parent_slot)
            && (anchor == Some(node) || slot.next == anchor_opt)
        {
            return Ok(false);
        }
        let old_parent = slot.parent;
        let node_portals = slot.portal_count;
        let node_watches = slot.attachment_count;
        let is_portal = slot.kind == Kind::Portal;
        let same_parent = old_parent == OptSlot::some(parent_slot);
        let tracked = node_portals > 0 || node_watches > 0;
        let was_attached = tracked && old_parent.get().is_some_and(|p| self.attached_slot(p));
        let now_attached = if !tracked {
            false
        } else if same_parent {
            was_attached
        } else {
            self.attached_slot(parent_slot)
        };
        self.dom.insert(parent_native, node_native, anchor_native);
        if tracked && !same_parent {
            self.adjust_ancestor_counts(
                old_parent,
                -i64::from(node_portals),
                -i64::from(node_watches),
            );
        }
        self.unlink(node_slot);
        let previous = match anchor_opt.get() {
            Some(a_slot) => self.slots[a_slot as usize].previous,
            None => self.slots[parent_slot as usize].last,
        };
        if let Some(prev_slot) = previous.get() {
            self.slots[prev_slot as usize].next = OptSlot::some(node_slot);
        } else {
            self.slots[parent_slot as usize].first = OptSlot::some(node_slot);
        }
        if let Some(a_slot) = anchor_opt.get() {
            self.slots[a_slot as usize].previous = OptSlot::some(node_slot);
        } else {
            self.slots[parent_slot as usize].last = OptSlot::some(node_slot);
        }
        if let Some(watch) = &mut self.large_children {
            let parent_entry = &mut self.slots[parent_slot as usize];
            let parent_token = pack_token(parent_slot, parent_entry.generation);
            parent_entry.child_count += 1;
            if parent_entry.child_count == LARGE_CHILD_COUNT {
                watch.parents.insert(parent_token);
            }
            watch.topology_changed = true;
        }
        let slot = &mut self.slots[node_slot as usize];
        slot.parent = OptSlot::some(parent_slot);
        slot.previous = previous;
        slot.next = anchor_opt;
        slot.pending_detach = false;
        if tracked && !same_parent {
            self.adjust_ancestor_counts(
                OptSlot::some(parent_slot),
                i64::from(node_portals),
                i64::from(node_watches),
            );
        }
        debug_assert_eq!(self.dom.parent(node_native), Some(parent_native));
        if node_portals == 1 && is_portal {
            self.sync_single_portal(node_slot, now_attached, true);
        } else if node_portals > 0 && (was_attached != now_attached || is_portal) {
            self.sync_portals(Some(node_slot));
        }
        Ok(node_watches > 0 && was_attached != now_attached)
    }

    pub fn remove(&mut self, parent: Handle, node: Handle) -> Result<(), BridgeError> {
        self.remove_tracking_attachments(parent, node).map(|_| ())
    }

    pub(crate) fn remove_tracking_attachments(
        &mut self,
        parent: Handle,
        node: Handle,
    ) -> Result<bool, BridgeError> {
        self.check_turn()?;
        let (parent_slot, _) = self.validate_slot(parent)?;
        let (node_slot, slot) = self.validate_slot(node)?;
        if node == self.root {
            return Err(BridgeError::RootBoundary);
        }
        if slot.parent != OptSlot::some(parent_slot) {
            return Err(BridgeError::WrongParent);
        }
        let node_portals = slot.portal_count;
        let node_watches = slot.attachment_count;
        let is_portal = slot.kind == Kind::Portal;
        let tracked = node_portals > 0 || node_watches > 0;
        let was_attached = tracked && self.attached_slot(parent_slot);
        let native = self.placement_native(node_slot);
        self.dom.detach(native);
        if tracked {
            self.adjust_ancestor_counts(
                OptSlot::some(parent_slot),
                -i64::from(node_portals),
                -i64::from(node_watches),
            );
        }
        self.unlink(node_slot);
        self.slots[node_slot as usize].pending_detach = true;
        self.pending.push(node.token);
        debug_assert_eq!(self.dom.parent(native), None);
        if node_portals == 1 && is_portal && was_attached {
            self.sync_single_portal(node_slot, false, false);
        } else if node_portals > 0 && was_attached {
            self.sync_portals(None);
        }
        Ok(node_watches > 0 && was_attached)
    }

    pub(crate) fn add_attachment_watch(&mut self, token: u64) {
        if let Some((slot_idx, _)) = self.live_slot(token) {
            self.adjust_ancestor_counts(OptSlot::some(slot_idx), 0, 1);
        }
    }

    pub(crate) fn remove_attachment_watch(&mut self, token: u64) {
        if let Some((slot_idx, _)) = self.live_slot(token) {
            self.adjust_ancestor_counts(OptSlot::some(slot_idx), 0, -1);
        }
    }

    fn adjust_ancestor_counts(
        &mut self,
        mut cursor: OptSlot,
        portal_delta: i64,
        attachment_delta: i64,
    ) {
        if portal_delta == 0 && attachment_delta == 0 {
            return;
        }
        while let Some(slot_idx) = cursor.get() {
            let Some(slot) = self.slots.get_mut(slot_idx as usize) else {
                break;
            };
            if slot.native.is_none() {
                break;
            }
            if portal_delta != 0 {
                let next = i64::from(slot.portal_count) + portal_delta;
                debug_assert!(next >= 0, "portal subtree count underflow");
                slot.portal_count = next as u32;
            }
            if attachment_delta != 0 {
                let next = i64::from(slot.attachment_count) + attachment_delta;
                debug_assert!(next >= 0, "attachment watch subtree count underflow");
                slot.attachment_count = next as u32;
            }
            cursor = slot.parent;
        }
    }

    pub fn parent(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate_slot(node)?.1.parent)
    }

    pub(crate) fn nearest_scroll_ancestor(
        &self,
        node: Handle,
    ) -> Result<Option<Handle>, BridgeError> {
        let mut parent = self.validate_slot(node)?.1.parent;
        while let Some(index) = parent.get() {
            let slot = &self.slots[index as usize];
            match slot.kind {
                Kind::Portal => break,
                Kind::Scroll => return self.related(parent),
                _ => parent = slot.parent,
            }
        }
        Ok(None)
    }

    pub(crate) fn tree_order(&self, host: &zgui::view::HostHandle, nodes: &[NodeId]) -> Vec<u32> {
        use std::cmp::Ordering;
        use std::collections::hash_map::Entry;

        let mut indices: Vec<_> = (0..nodes.len() as u32).collect();
        if nodes.len() < 2 {
            return indices;
        }

        // Portal markers belong to the logical tree, but precedes compares physical
        // overlay positions. Build only the union of the requested DOM paths.
        enum Children {
            None,
            One(NodeId),
            Many(Vec<NodeId>),
        }
        struct Branch {
            children: Children,
            tree: usize,
            rank: usize,
        }
        let mut branches = FxHashMap::default();
        branches.reserve(nodes.len());
        let mut roots = Vec::new();
        for &node in nodes {
            let mut current = node;
            let mut child = None;
            loop {
                match branches.entry(current) {
                    Entry::Occupied(mut entry) => {
                        if let Some(child) = child {
                            let branch: &mut Branch = entry.get_mut();
                            match &mut branch.children {
                                Children::None => branch.children = Children::One(child),
                                Children::One(first) => {
                                    branch.children = Children::Many(vec![*first, child]);
                                }
                                Children::Many(list) => list.push(child),
                            }
                        }
                        break;
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(Branch {
                            children: child.map_or(Children::None, Children::One),
                            tree: 0,
                            rank: 0,
                        });
                    }
                }
                let Some(parent) = self.dom.parent(current) else {
                    roots.push(current);
                    break;
                };
                child = Some(current);
                current = parent;
            }
        }

        let mut stack = Vec::new();
        for (tree, root) in roots.into_iter().enumerate() {
            stack.push(root);
            let mut rank = 0;
            while let Some(node) = stack.pop() {
                let children = {
                    let branch = branches.get_mut(&node).expect("visited branch");
                    branch.tree = tree;
                    branch.rank = rank;
                    rank += 1;
                    std::mem::replace(&mut branch.children, Children::None)
                };
                match children {
                    Children::None => {}
                    Children::One(child) => stack.push(child),
                    Children::Many(mut list) => {
                        let start = stack.len();
                        if let Some(slot_idx) = self.lookup_native_slot(node) {
                            let mut cursor = self.slots[slot_idx as usize].first;
                            while let Some(child_slot) = cursor.get() {
                                let child = &self.slots[child_slot as usize];
                                // Portal boxes sit physically under overlay/parking roots, not here.
                                if child.kind != Kind::Portal
                                    && let Some(native) = child.native
                                    && branches.contains_key(&native)
                                {
                                    stack.push(native);
                                }
                                cursor = child.next;
                            }
                        }
                        if stack.len() - start != list.len() {
                            stack.truncate(start);
                            list.sort_by(|&a, &b| {
                                if host.precedes(a, b) {
                                    Ordering::Less
                                } else if host.precedes(b, a) {
                                    Ordering::Greater
                                } else {
                                    Ordering::Equal
                                }
                            });
                            stack.extend(list);
                        }
                        stack[start..].reverse();
                    }
                }
            }
        }
        // Incomparable roots are stable barriers, not a non-transitive sort comparator.
        let branch = |i: u32| &branches[&nodes[i as usize]];
        for run in indices.chunk_by_mut(|&a, &b| branch(a).tree == branch(b).tree) {
            run.sort_by_key(|&i| branch(i).rank);
        }
        indices
    }

    pub fn first_child(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate_slot(node)?.1.first)
    }

    pub fn next_sibling(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate_slot(node)?.1.next)
    }

    /// Validates identity and native liveness before exposing a native ID to Rust.
    pub fn native(&self, node: Handle) -> Result<NodeId, BridgeError> {
        Ok(self
            .validate_slot(node)?
            .1
            .native
            .expect("validated live slot"))
    }

    /// Returns `(native, kind, test_id, attached)` for a validated handle.
    pub fn node_metadata(
        &self,
        node: Handle,
    ) -> Result<(NodeId, &'static str, Option<String>, bool), BridgeError> {
        let (slot_idx, slot) = self.validate_slot(node)?;
        let test_id = if slot.has_test_id {
            self.test_ids.get(&slot_idx).cloned()
        } else {
            None
        };
        Ok((
            slot.native.expect("validated live slot"),
            slot.kind.category(),
            test_id,
            self.attached_slot(slot_idx),
        ))
    }

    /// Visits `node`, its ancestors up to the region root, and all descendants in `node`'s subtree.
    pub(crate) fn any_token_in_chain_or_subtree(
        &self,
        node: Handle,
        mut predicate: impl FnMut(u64, NodeId) -> bool,
    ) -> Result<bool, BridgeError> {
        let (_, start) = self.validate_slot(node)?;
        let start_native = start.native.expect("validated live slot");
        let mut parent = start.parent;
        let first = start.first;
        if predicate(node.token, start_native) {
            return Ok(true);
        }
        while let Some(slot_idx) = parent.get() {
            let Some(slot) = self.slots.get(slot_idx as usize) else {
                break;
            };
            let Some(native) = slot.native else {
                break;
            };
            if predicate(pack_token(slot_idx, slot.generation), native) {
                return Ok(true);
            }
            parent = slot.parent;
        }
        let mut stack = Vec::new();
        if let Some(first_slot) = first.get() {
            stack.push(first_slot);
        }
        while let Some(slot_idx) = stack.pop() {
            let Some(slot) = self.slots.get(slot_idx as usize) else {
                continue;
            };
            let Some(native) = slot.native else {
                continue;
            };
            if predicate(pack_token(slot_idx, slot.generation), native) {
                return Ok(true);
            }
            if let Some(next_slot) = slot.next.get() {
                stack.push(next_slot);
            }
            if let Some(first_slot) = slot.first.get() {
                stack.push(first_slot);
            }
        }
        Ok(false)
    }

    /// Looks up one native ID by its bridge-local token.
    pub fn native_token(&self, token: u64) -> Result<NodeId, BridgeError> {
        self.native(self.handle(token))
    }

    /// Invalidates still-detached trees, excluding descendants moved elsewhere.
    pub fn finish_turn(&mut self) -> Vec<Handle> {
        assert!(self.turn_active, "no structural turn is active");
        self.turn_active = false;
        let mut invalidated = Vec::new();
        for index in 0..self.pending.len() {
            let token = self.pending[index];
            if let Some((slot_idx, slot)) = self.live_slot(token)
                && slot.pending_detach
                && slot.parent.is_none()
            {
                self.invalidate_tree(slot_idx, &mut invalidated);
            }
        }
        self.pending.clear();
        self.retire_portal_parking();
        invalidated
    }

    /// Reclaims a detached allocation that was never published to JavaScript.
    pub(crate) fn discard_unpublished(&mut self, root: Handle) -> Vec<Handle> {
        let Some((slot_idx, slot)) = self.live_slot(root.token) else {
            return Vec::new();
        };
        if slot_idx == 0 || slot.parent.is_some() {
            return Vec::new();
        }
        let native = slot.native.expect("live slot");
        let mount = self.slots[0].native.expect("root slot is live");
        if self.dom.is_live(native) && self.dom.is_live(mount) {
            // Detaching a never-linked node alone won't schedule native frame collection.
            let anchor = self.retirement_anchor(mount);
            self.dom.insert(anchor, native, None);
            self.dom.detach(native);
        }
        let mut invalidated = Vec::new();
        self.invalidate_tree(slot_idx, &mut invalidated);
        invalidated
    }

    /// Mutations are not rolled back: a failed turn retires the whole session.
    pub fn abort_turn(&mut self) -> Vec<Handle> {
        self.dispose()
    }

    /// Reclaims every owned tree, including never-linked allocation roots.
    /// The native host root is never detached. Repeated disposal is harmless.
    pub fn dispose(&mut self) -> Vec<Handle> {
        if self.disposed {
            return Vec::new();
        }
        self.disposed = true;
        self.turn_active = false;
        self.disable_large_children_warnings();

        let slots = std::mem::take(&mut self.slots);
        self.free.clear();
        self.live_owned = 0;
        self.native_slots.clear();
        self.native_overflow.clear();
        self.test_ids.clear();
        let portals = std::mem::take(&mut self.portals);
        self.pending.clear();
        let portal_parking = self.portal_parking.take();
        let mut handles = Vec::with_capacity(slots.len());
        for (idx, slot) in slots.iter().enumerate() {
            if slot.native.is_some() {
                handles.push(self.handle(pack_token(idx as u32, slot.generation)));
            }
        }

        // Native DOM cleanup is best-effort: a poisoned document (after a touched turn unwind)
        // or a conflicting external borrow can panic in `create_element`/`insert`. Registry
        // ownership above is already unconditionally revoked and cleared.
        let dom = self.dom.clone();
        crate::js::catch_cleanup(|| {
            let Some(root_native) = slots.first().and_then(|s| s.native) else {
                return;
            };
            dom.set_projection(root_native, None);
            let mut portal_markers = FxHashMap::default();
            for portal in &portals {
                portal_markers.insert(portal.slot, portal.marker);
            }
            let mut unlinked = Vec::new();
            for (idx, slot) in slots.iter().enumerate() {
                let Some(record_native) = slot.native else {
                    continue;
                };
                let slot_u32 = idx as u32;
                let native = portal_markers
                    .get(&slot_u32)
                    .copied()
                    .unwrap_or(record_native);
                if slot_u32 == 0 || !dom.is_live(native) {
                    continue;
                }
                if slot.parent == OptSlot::some(0) {
                    dom.detach(native);
                } else if slot.parent.is_none() {
                    unlinked.push(native);
                }
            }
            for portal in &portals {
                if let Some(native) = slots.get(portal.slot as usize).and_then(|s| s.native) {
                    dom.detach(native);
                }
            }
            if !unlinked.is_empty() && dom.is_live(root_native) {
                // detach(never_linked) does not schedule collection. The box must
                // itself be attached before removal, even for a fully orphaned tree.
                let cleanup = dom.create_element(ElementName::new("box"));
                dom.insert(root_native, cleanup, None);
                for native in unlinked {
                    dom.insert(cleanup, native, None);
                }
                dom.detach(cleanup);
            }
            if let Some(parking) = portal_parking
                && dom.is_live(parking)
                && dom.is_live(root_native)
            {
                dom.insert(root_native, parking, None);
                dom.detach(parking);
            }
        });

        handles
    }

    /// Number of owned live records, excluding the borrowed host root.
    pub fn live_count(&self) -> usize {
        self.live_owned
    }

    /// Cumulative count of JS-created nodes registered in this registry.
    #[must_use]
    pub const fn nodes_created(&self) -> u64 {
        self.nodes_created
    }

    /// Cumulative count of nodes reclaimed at turn finalization or unpublished discard.
    ///
    /// Session-teardown [`Self::dispose`] preserves the final count instead of inflating it.
    #[must_use]
    pub const fn nodes_removed(&self) -> u64 {
        self.nodes_removed
    }

    #[inline]
    fn handle(&self, token: u64) -> Handle {
        Handle { token, ..self.root }
    }

    #[inline]
    fn slot_token(&self, slot_idx: u32) -> u64 {
        pack_token(slot_idx, self.slots[slot_idx as usize].generation)
    }

    #[inline]
    fn live_slot(&self, token: u64) -> Option<(u32, &Slot)> {
        let (slot_idx, generation) = unpack_token(token);
        let slot = self.slots.get(slot_idx as usize)?;
        if slot.native.is_some() && slot.generation == generation {
            Some((slot_idx, slot))
        } else {
            None
        }
    }

    fn validate_slot(&self, handle: Handle) -> Result<(u32, &Slot), BridgeError> {
        if handle.session != self.root.session {
            return Err(BridgeError::WrongSession);
        }
        if handle.generation != self.root.generation {
            return Err(BridgeError::WrongGeneration);
        }
        if handle.document != self.root.document {
            return Err(BridgeError::WrongDocument);
        }
        if self.disposed {
            return Err(BridgeError::Disposed);
        }
        let (slot_idx, slot) = self
            .live_slot(handle.token)
            .ok_or(BridgeError::StaleHandle)?;
        let native = slot.native.expect("live slot");
        if native.document() != handle.document || !self.dom.is_live(native) {
            return Err(BridgeError::StaleHandle);
        }
        Ok((slot_idx, slot))
    }

    fn related(&self, opt_slot: OptSlot) -> Result<Option<Handle>, BridgeError> {
        opt_slot
            .get()
            .map(|slot_idx| {
                let handle = self.handle(self.slot_token(slot_idx));
                self.validate_slot(handle)?;
                Ok(handle)
            })
            .transpose()
    }

    fn check_turn(&self) -> Result<(), BridgeError> {
        if self.disposed {
            Err(BridgeError::Disposed)
        } else if !self.turn_active {
            Err(BridgeError::TurnNotActive)
        } else {
            self.validate_slot(self.root).map(|_| ())
        }
    }

    fn check_allocation(&self, count: usize) -> Result<(), BridgeError> {
        self.check_turn()?;
        let Some(next_live) = self.live_owned.checked_add(count) else {
            return Err(BridgeError::NodeLimit);
        };
        if next_live > self.max_nodes {
            return Err(BridgeError::NodeLimit);
        }
        let need_grow = count.saturating_sub(self.free.len());
        let Some(next_slots) = self.slots.len().checked_add(need_grow) else {
            return Err(BridgeError::NodeLimit);
        };
        // Reserve `u32::MAX` strictly for `OptSlot::NONE`.
        if next_slots >= u32::MAX as usize {
            return Err(BridgeError::NodeLimit);
        }
        Ok(())
    }

    fn dense_native_cap(&self) -> usize {
        self.max_nodes
            .saturating_mul(4)
            .clamp(1024, MAX_DENSE_NATIVE_SLOTS)
    }

    fn insert_native_lookup(&mut self, native: NodeId, slot: u32) {
        let idx = (native.as_u64() as u32) as usize;
        if idx < self.dense_native_cap() {
            if idx >= self.native_slots.len() {
                let target_len = (idx + 1).next_power_of_two().min(MAX_DENSE_NATIVE_SLOTS);
                self.native_slots.resize(target_len, u32::MAX);
            }
            if self.native_slots[idx] == u32::MAX {
                self.native_slots[idx] = slot;
                return;
            }
        }
        self.native_overflow.insert(native, slot);
    }

    fn remove_native_lookup(&mut self, native: NodeId, slot: u32) {
        let idx = (native.as_u64() as u32) as usize;
        if let Some(entry) = self.native_slots.get_mut(idx)
            && *entry == slot
        {
            *entry = u32::MAX;
            return;
        }
        if !self.native_overflow.is_empty() {
            self.native_overflow.remove(&native);
        }
    }

    fn lookup_native_slot(&self, native: NodeId) -> Option<u32> {
        let idx = (native.as_u64() as u32) as usize;
        if let Some(&slot) = self.native_slots.get(idx)
            && slot != u32::MAX
            && self
                .slots
                .get(slot as usize)
                .is_some_and(|s| s.native == Some(native))
        {
            return Some(slot);
        }
        if !self.native_overflow.is_empty()
            && let Some(&slot) = self.native_overflow.get(&native)
            && self
                .slots
                .get(slot as usize)
                .is_some_and(|s| s.native == Some(native))
        {
            return Some(slot);
        }
        None
    }

    fn register(&mut self, native: NodeId, kind: Kind) -> (u32, Handle) {
        let (slot_idx, generation) = if let Some(reused) = self.free.pop() {
            let entry = &mut self.slots[reused as usize];
            let generation = entry.generation;
            *entry = Slot::occupied(native, generation, kind);
            (reused, generation)
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(Slot::occupied(native, 0, kind));
            (idx, 0)
        };
        self.live_owned += 1;
        self.nodes_created = self.nodes_created.saturating_add(1);
        self.insert_native_lookup(native, slot_idx);
        (slot_idx, self.handle(pack_token(slot_idx, generation)))
    }

    fn unlink(&mut self, slot_idx: u32) {
        let slot = &self.slots[slot_idx as usize];
        let (parent, previous, next) = (slot.parent, slot.previous, slot.next);
        if let Some(parent_slot) = parent.get() {
            if let Some(prev_slot) = previous.get() {
                self.slots[prev_slot as usize].next = next;
            } else {
                self.slots[parent_slot as usize].first = next;
            }
            if let Some(next_slot) = next.get() {
                self.slots[next_slot as usize].previous = previous;
            } else {
                self.slots[parent_slot as usize].last = previous;
            }
            if let Some(watch) = &mut self.large_children {
                let parent_entry = &mut self.slots[parent_slot as usize];
                let parent_token = pack_token(parent_slot, parent_entry.generation);
                let prev_count = parent_entry.child_count;
                parent_entry.child_count = prev_count - 1;
                if prev_count == LARGE_CHILD_COUNT {
                    watch.parents.remove(&parent_token);
                }
            }
        }
        let slot = &mut self.slots[slot_idx as usize];
        slot.parent = OptSlot::NONE;
        slot.previous = OptSlot::NONE;
        slot.next = OptSlot::NONE;
    }

    fn placement_native(&self, slot_idx: u32) -> NodeId {
        let slot = &self.slots[slot_idx as usize];
        let native = slot.native.expect("live slot");
        if slot.kind == Kind::Portal
            && let Some(portal) = self.portals.iter().find(|p| p.slot == slot_idx)
        {
            return portal.marker;
        }
        native
    }

    pub(crate) fn attached(&self, token: u64) -> bool {
        let Some((slot_idx, _)) = self.live_slot(token) else {
            return false;
        };
        self.attached_slot(slot_idx)
    }

    fn attached_slot(&self, start_slot: u32) -> bool {
        let mut current = OptSlot::some(start_slot);
        while let Some(slot_idx) = current.get() {
            if slot_idx == 0 {
                return true;
            }
            current = self.slots[slot_idx as usize].parent;
        }
        false
    }

    fn sync_single_portal(&self, slot_idx: u32, attached: bool, moved: bool) {
        let Some(portal) = self.portals.iter().find(|p| p.slot == slot_idx) else {
            return;
        };
        let Some(native) = self.slots[slot_idx as usize].native else {
            return;
        };
        if !self.dom.is_live(native) {
            return;
        }
        let parking = self.portal_parking.expect("portals have a parking root");
        let root = self.slots[0].native.expect("root slot is live");
        let parent = if attached {
            self.dom.overlay_root(root, portal.layer)
        } else {
            parking
        };
        if self.dom.parent(native) != Some(parent) || (attached && moved) {
            self.dom.insert(parent, native, None);
        }
    }

    fn sync_portals(&self, moved: Option<u32>) {
        if self.portals.is_empty() {
            return;
        }
        let parking = self.portal_parking.expect("portals have a parking root");
        let root = self.slots[0].native.expect("root slot is live");
        for portal in &self.portals {
            let Some(native) = self.slots[portal.slot as usize].native else {
                continue;
            };
            if !self.dom.is_live(native) {
                continue;
            }
            let attached = self.attached_slot(portal.slot);
            let parent = if attached {
                self.dom.overlay_root(root, portal.layer)
            } else {
                parking
            };
            if self.dom.parent(native) != Some(parent) || (attached && moved == Some(portal.slot)) {
                self.dom.insert(parent, native, None);
            }
        }
    }

    fn retirement_anchor(&self, root: NodeId) -> NodeId {
        // Transiently linking unmounted nodes under an out-of-flow overlay layer avoids
        // marking the application mount root's child list dirty across large content trees.
        let overlay = self.dom.overlay_root(root, OverlayLayer::Toast);
        if self.dom.is_live(overlay) {
            overlay
        } else {
            root
        }
    }

    fn retire_portal_parking(&mut self) {
        if !self.portals.is_empty() {
            return;
        }
        if let Some(parking) = self.portal_parking.take() {
            let root = self.slots[0].native.expect("root slot is live");
            if self.dom.is_live(parking) && self.dom.is_live(root) {
                let anchor = self.retirement_anchor(root);
                self.dom.insert(anchor, parking, None);
                self.dom.detach(parking);
            }
        }
    }

    fn invalidate_tree(&mut self, root_slot: u32, invalidated: &mut Vec<Handle>) {
        let start = invalidated.len();
        invalidated.push(self.handle(self.slot_token(root_slot)));
        let mut index = start;
        // The output doubles as a work queue, avoiding recursion on deep trees.
        while index < invalidated.len() {
            let token = invalidated[index].token;
            let (slot_idx, _) = unpack_token(token);
            let first_child = self.slots[slot_idx as usize].first;
            let mut cursor = first_child;
            while let Some(child_slot) = cursor.get() {
                invalidated.push(self.handle(self.slot_token(child_slot)));
                cursor = self.slots[child_slot as usize].next;
            }

            let entry = &mut self.slots[slot_idx as usize];
            let native = entry.native.take().expect("queued slot is live");
            let kind = entry.kind;
            let child_count = entry.child_count;
            let has_test_id = entry.has_test_id;
            entry.has_test_id = false;
            entry.pending_detach = false;
            entry.parent = OptSlot::NONE;
            entry.first = OptSlot::NONE;
            entry.last = OptSlot::NONE;
            entry.previous = OptSlot::NONE;
            entry.next = OptSlot::NONE;
            entry.child_count = 0;
            entry.portal_count = 0;
            entry.attachment_count = 0;
            // Never wrap generation: retired tokens must remain invalid for the registry lifetime.
            if slot_idx != 0 && entry.generation < u32::MAX {
                entry.generation += 1;
                self.free.push(slot_idx);
            }

            self.live_owned = self.live_owned.saturating_sub(1);
            // Count only reclaimed nodes here (not in `remove_tracking_attachments` or `dispose`)
            // so same-turn reinsertions count 0 and session teardown preserves final totals.
            self.nodes_removed = self.nodes_removed.saturating_add(1);
            if has_test_id {
                self.test_ids.remove(&slot_idx);
            }
            if let Some(watch) = &mut self.large_children {
                if child_count >= LARGE_CHILD_COUNT {
                    watch.parents.remove(&token);
                }
                watch.sources.remove(&token);
            }
            if kind == Kind::Portal
                && let Some(pos) = self.portals.iter().position(|p| p.slot == slot_idx)
            {
                self.portals.remove(pos);
                self.dom.detach(native);
            }
            self.remove_native_lookup(native, slot_idx);
            index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use zgui::view::{Dom, stub::StubDom};

    #[test]
    fn slot_layout_remains_compact() {
        assert_eq!(size_of::<OptSlot>(), 4);
        assert_eq!(size_of::<Slot>(), 48);
    }

    #[test]
    fn node_counters_track_reclamation_not_same_turn_reinsertion_or_dispose() {
        let dom = Rc::new(StubDom::new(DocumentId::new(1).expect("doc id")));
        let root = dom.create_element(ElementName::new("box"));
        let mut registry = NodeRegistry::new(DomHandle::from_rc(dom), root, 1, 1, 32);

        // Create a 3-node subtree, detach it, and re-insert it in the same turn.
        registry.begin_turn();
        let parent = registry.create_element("box").unwrap();
        let child = registry.create_element("box").unwrap();
        let leaf = registry.create_text("leaf").unwrap();
        registry.insert(child, leaf, None).unwrap();
        registry.insert(parent, child, None).unwrap();
        registry.insert(registry.root(), parent, None).unwrap();
        registry.remove(registry.root(), parent).unwrap();
        registry.insert(registry.root(), parent, None).unwrap();
        let invalidated = registry.finish_turn();
        assert!(invalidated.is_empty());
        assert_eq!(registry.nodes_created(), 3);
        assert_eq!(registry.nodes_removed(), 0);
        assert_eq!(registry.live_count(), 3);

        // Detach the 3-node subtree and finalize the turn so all 3 nodes are reclaimed.
        registry.begin_turn();
        registry.remove(registry.root(), parent).unwrap();
        let invalidated = registry.finish_turn();
        assert_eq!(invalidated.len(), 3);
        assert_eq!(registry.nodes_created(), 3);
        assert_eq!(registry.nodes_removed(), 3);
        assert_eq!(registry.live_count(), 0);

        // Unpublished discards count 1:1, while session-teardown dispose preserves final totals.
        registry.begin_turn();
        let unpublished = registry.create_element("box").unwrap();
        let discarded = registry.discard_unpublished(unpublished);
        assert_eq!(discarded.len(), 1);
        assert_eq!(registry.nodes_created(), 4);
        assert_eq!(registry.nodes_removed(), 4);

        let survivor = registry.create_element("box").unwrap();
        let survivor_text = registry.create_text("keep").unwrap();
        registry.insert(survivor, survivor_text, None).unwrap();
        registry.insert(registry.root(), survivor, None).unwrap();
        registry.finish_turn();
        assert_eq!(registry.nodes_created(), 6);
        assert_eq!(registry.nodes_removed(), 4);
        assert_eq!(registry.live_count(), 2);

        registry.dispose();
        registry.dispose();
        assert_eq!(registry.nodes_created(), 6);
        assert_eq!(registry.nodes_removed(), 4);
        assert_eq!(registry.live_count(), 0);
    }

    #[test]
    fn generational_slot_reuse_rejects_stale_handles_and_clears_test_ids() {
        let dom = Rc::new(StubDom::new(DocumentId::new(1).expect("doc id")));
        let root = dom.create_element(ElementName::new("box"));
        let mut registry = NodeRegistry::new(DomHandle::from_rc(dom), root, 1, 1, 4);

        registry.begin_turn();
        let first = registry.create_element("row").unwrap();
        registry
            .set_test_id(first, Some("first-id".into()))
            .unwrap();
        registry.insert(registry.root(), first, None).unwrap();
        registry.finish_turn();

        let (first_slot, first_gen) = unpack_token(first.token());
        assert_eq!(first_slot, 1);
        assert_eq!(first_gen, 0);

        // Remove `first` so slot 1 enters the free list with generation 1.
        registry.begin_turn();
        registry.remove(registry.root(), first).unwrap();
        let invalidated = registry.finish_turn();
        assert_eq!(invalidated, vec![first]);
        assert_eq!(registry.native(first), Err(BridgeError::StaleHandle));

        // Allocate a replacement in slot 1: old handle must still fail with StaleHandle
        // and must not inherit `first`'s testId.
        registry.begin_turn();
        let second = registry.create_element("text").unwrap();
        let (second_slot, second_gen) = unpack_token(second.token());
        assert_eq!(second_slot, first_slot, "expected slot reuse");
        assert_eq!(second_gen, 1, "expected generation bump");
        assert_ne!(first.token(), second.token());
        assert_eq!(registry.native(first), Err(BridgeError::StaleHandle));
        assert_eq!(
            registry.node_metadata(second).unwrap().2,
            None,
            "reused slot must not retain stale testId"
        );
        registry.insert(registry.root(), second, None).unwrap();
        registry.finish_turn();
        assert_eq!(
            registry.slots.len(),
            2,
            "slot vector must not grow on reuse"
        );
    }

    #[test]
    fn sparse_native_ids_and_reused_portal_slots_preserve_reverse_lookup_and_order() {
        let doc_id = DocumentId::new(1).expect("doc id");
        let dom = Rc::new(StubDom::new(doc_id));
        let root = dom.create_element(ElementName::new("box"));
        let mut registry = NodeRegistry::new(DomHandle::from_rc(dom.clone()), root, 1, 1, 16);

        // 1. Exercise sparse overflow reverse lookup beyond MAX_DENSE_NATIVE_SLOTS.
        let sparse_native =
            NodeId::new(doc_id, (MAX_DENSE_NATIVE_SLOTS as u64) + 77).expect("valid NodeId");
        registry.insert_native_lookup(sparse_native, 0);
        assert_eq!(registry.lookup_native_slot(sparse_native), None);
        registry.remove_native_lookup(sparse_native, 0);
        assert!(registry.native_overflow.is_empty());

        // 2. Reusing an earlier freed slot for a newer portal must keep monotonic creation order.
        registry.begin_turn();
        let transient = registry.create_element("box").unwrap();
        let older_portal = registry.create_portal(OverlayLayer::Modal).unwrap();
        registry.insert(registry.root(), transient, None).unwrap();
        registry
            .insert(registry.root(), older_portal, None)
            .unwrap();
        registry.finish_turn();

        registry.begin_turn();
        registry.remove(registry.root(), transient).unwrap();
        registry.finish_turn();

        // `newer_portal` reuses `transient`'s lower slot index (1 < 2), while `third_portal`
        // allocates fresh slot 3 with generation 0. Overlay order must remain older -> newer -> third.
        registry.begin_turn();
        let newer_portal = registry.create_portal(OverlayLayer::Modal).unwrap();
        let third_portal = registry.create_portal(OverlayLayer::Modal).unwrap();
        registry
            .insert(registry.root(), newer_portal, None)
            .unwrap();
        registry
            .insert(registry.root(), third_portal, None)
            .unwrap();
        registry.finish_turn();

        assert_eq!(unpack_token(older_portal.token()).0, 2);
        assert_eq!(unpack_token(newer_portal.token()), (1, 1));
        assert_eq!(unpack_token(third_portal.token()), (3, 0));

        let overlay = dom.overlay_root(root, OverlayLayer::Modal);
        assert_eq!(
            dom.children(overlay),
            vec![
                registry.native(older_portal).unwrap(),
                registry.native(newer_portal).unwrap(),
                registry.native(third_portal).unwrap(),
            ],
            "portals must stack in creation order even when slot indices wrap via free-list reuse"
        );
    }
}
