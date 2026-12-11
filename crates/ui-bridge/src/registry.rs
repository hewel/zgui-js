//! Opaque node identity, synchronous topology, and turn-boundary reclamation.

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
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

#[derive(Clone, Copy, PartialEq, Eq)]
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

const LARGE_CHILD_COUNT: usize = 501;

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
    marker: NodeId,
    layer: OverlayLayer,
}

struct Record {
    native: NodeId,
    kind: Kind,
    parent: Option<u64>,
    first: Option<u64>,
    last: Option<u64>,
    child_count: usize,
    portal_count: u32,
    attachment_count: u32,
    previous: Option<u64>,
    next: Option<u64>,
    pending_detach: bool,
    test_id: Option<String>,
}

impl Record {
    fn new(native: NodeId, kind: Kind) -> Self {
        Self {
            native,
            kind,
            parent: None,
            first: None,
            last: None,
            child_count: 0,
            portal_count: 0,
            attachment_count: 0,
            previous: None,
            next: None,
            pending_detach: false,
            test_id: None,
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
    records: FxHashMap<u64, Record>,
    native_tokens: FxHashMap<NodeId, u64>,
    next_token: u64,
    max_nodes: usize,
    pending: Vec<u64>,
    turn_active: bool,
    disposed: bool,
    metadata_revision: u64,
    nodes_created: u64,
    nodes_removed: u64,
    portals: BTreeMap<u64, PortalRecord>,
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
        let mut records = FxHashMap::default();
        records.insert(0, Record::new(root, Kind::Root));
        Self {
            dom,
            root: handle,
            records,
            native_tokens: [(root, 0)].into_iter().collect(),
            next_token: 1,
            max_nodes,
            pending: Vec::new(),
            turn_active: false,
            disposed: false,
            metadata_revision: 0,
            nodes_created: 0,
            nodes_removed: 0,
            portals: BTreeMap::new(),
            portal_parking: None,
            large_children: None,
        }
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
        if self.disposed {
            return snapshot;
        }
        let mut current = Some(0);
        while let Some(token) = current {
            let record = &self.records[&token];
            if self.dom.is_live(record.native) {
                if snapshot.nodes.len() == max_nodes {
                    snapshot.truncated = true;
                    break;
                }
                snapshot.nodes.push(SnapshotNode {
                    token,
                    parent: record.parent,
                    native: record.native,
                    test_id: record.test_id.clone(),
                    kind: record.kind.category(),
                });
                if let Some(child) = record.first {
                    current = Some(child);
                    continue;
                }
            }
            // Ascend through completed subtrees without recursion or a work stack.
            let mut completed = token;
            current = loop {
                let record = &self.records[&completed];
                if record.next.is_some() {
                    break record.next;
                }
                match record.parent {
                    Some(parent) => completed = parent,
                    None => break None,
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
        if self.validate(handle)?.test_id != value {
            self.records
                .get_mut(&handle.token)
                .expect("validated record")
                .test_id = value;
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
        let parent = watch
            .parents
            .iter()
            .copied()
            .filter(|&token| self.attached(token))
            .min()?;
        let record = &self.records[&parent];
        let sources = &mut self.large_children.as_mut()?.sources;
        let source = sources.remove(&parent).or_else(|| {
            let mut child = record.first;
            while let Some(token) = child {
                if let Some(source) = sources.remove(&token) {
                    return Some(source);
                }
                child = self.records[&token].next;
            }
            None
        });
        Some(LargeChildrenWarning {
            parent_tag: record.kind.tag(),
            child_count: record.child_count,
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
            if let Some(&token) = self.native_tokens.get(&native) {
                let handle = self.handle(token);
                return self.validate(handle).ok().map(|_| handle);
            }
            native = self.dom.parent(native)?;
        }
    }

    /// Exact reverse lookup for a live native node owned by this bridge's mount region.
    pub(crate) fn handle_for_native(&self, native: NodeId) -> Option<Handle> {
        if self.disposed || native.document() != self.root.document {
            return None;
        }
        let &token = self.native_tokens.get(&native)?;
        let handle = self.handle(token);
        self.validate(handle).ok().map(|_| handle)
    }

    /// Starts an outermost synchronous update. Nested turns are a host error.
    pub fn begin_turn(&mut self) {
        assert!(!self.disposed, "cannot begin a disposed registry turn");
        assert!(!self.turn_active, "structural turns cannot be nested");
        self.turn_active = true;
    }

    pub fn create_element(&mut self, tag: &str) -> Result<Handle, BridgeError> {
        self.check_allocation()?;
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
        Ok(self.register(native, kind))
    }

    /// Integer tag-ID fast path avoiding per-call JS-to-Rust tag string allocation.
    pub fn create_element_by_id(&mut self, tag_id: u8) -> Result<Handle, BridgeError> {
        self.check_allocation()?;
        let (kind, tag) = Kind::from_tag_id(tag_id)?;
        let native = self.dom.create_element(ElementName::new(tag));
        Ok(self.register(native, kind))
    }

    /// Creates an element and attaches one real raw text child in a single registry operation.
    pub(crate) fn create_element_with_text_by_id(
        &mut self,
        tag_id: u8,
        text: &str,
    ) -> Result<(Handle, NodeId), BridgeError> {
        self.check_turn()?;
        let (kind, tag) = Kind::from_tag_id(tag_id)?;
        kind.check_can_contain_children()?;
        if self.live_count().saturating_add(2) > self.max_nodes
            || self.next_token.checked_add(2).is_none()
        {
            return Err(BridgeError::NodeLimit);
        }
        let el_native = self.dom.create_element(ElementName::new(tag));
        let el_handle = self.register(el_native, kind);
        let text_native = self.dom.create_text(text);
        let text_handle = self.register(text_native, Kind::Text);
        self.dom.insert(el_native, text_native, None);
        self.link_fresh_child(el_handle.token, text_handle.token);
        Ok((el_handle, el_native))
    }

    /// Instantiates a validated pre-order static node tree in a single registry pass.
    pub(crate) fn instantiate_template(
        &mut self,
        nodes: &[TemplateNodeSpec],
        out: &mut Vec<(Handle, NodeId)>,
    ) -> Result<(), BridgeError> {
        self.check_turn()?;
        if self.live_count().saturating_add(nodes.len()) > self.max_nodes
            || self.next_token.checked_add(nodes.len() as u64).is_none()
        {
            return Err(BridgeError::NodeLimit);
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
            let handle = self.register(native, kind);
            if let Some(parent_idx) = node.parent {
                let (parent_handle, parent_native) = out[parent_idx];
                self.dom.insert(parent_native, native, None);
                self.link_fresh_child(parent_handle.token, handle.token);
            }
            out.push((handle, native));
        }
        Ok(())
    }

    fn link_fresh_child(&mut self, parent_token: u64, child_token: u64) {
        let previous = self.records[&parent_token].last;
        if let Some(previous) = previous {
            self.records.get_mut(&previous).unwrap().next = Some(child_token);
        } else {
            self.records.get_mut(&parent_token).unwrap().first = Some(child_token);
        }
        let parent_rec = self.records.get_mut(&parent_token).unwrap();
        parent_rec.last = Some(child_token);
        if let Some(watch) = &mut self.large_children {
            parent_rec.child_count += 1;
            if parent_rec.child_count == LARGE_CHILD_COUNT {
                watch.parents.insert(parent_token);
            }
            watch.topology_changed = true;
        }
        let child_rec = self.records.get_mut(&child_token).unwrap();
        child_rec.parent = Some(parent_token);
        child_rec.previous = previous;
    }

    pub fn create_portal(&mut self, layer: OverlayLayer) -> Result<Handle, BridgeError> {
        self.check_allocation()?;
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
        let handle = self.register(native, Kind::Portal);
        self.records.get_mut(&handle.token).unwrap().portal_count = 1;
        self.portals
            .insert(handle.token, PortalRecord { marker, layer });
        Ok(handle)
    }

    pub fn create_text(&mut self, text: &str) -> Result<Handle, BridgeError> {
        self.check_allocation()?;
        let native = self.dom.create_text(text);
        Ok(self.register(native, Kind::Text))
    }

    pub fn replace_text(&mut self, node: Handle, text: &str) -> Result<(), BridgeError> {
        self.check_turn()?;
        let record = self.validate(node)?;
        if record.kind != Kind::Text {
            return Err(BridgeError::NotText);
        }
        if !self.dom.text_is(record.native, text) {
            self.dom.set_text(record.native, text);
        }
        Ok(())
    }

    pub fn is_text(&self, node: Handle) -> Result<bool, BridgeError> {
        Ok(self.validate(node)?.kind == Kind::Text)
    }

    pub(crate) fn require_editable(&self, node: Handle) -> Result<(), BridgeError> {
        if matches!(self.validate(node)?.kind, Kind::Field | Kind::Editor) {
            Ok(())
        } else {
            Err(BridgeError::NotEditable)
        }
    }

    pub(crate) fn require_field(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate(node)?.kind == Kind::Field {
            Ok(())
        } else {
            Err(BridgeError::NotField)
        }
    }

    pub(crate) fn require_image(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate(node)?.kind == Kind::Image {
            Ok(())
        } else {
            Err(BridgeError::NotImage)
        }
    }

    pub(crate) fn require_vector(&self, node: Handle) -> Result<(), BridgeError> {
        if self.validate(node)?.kind == Kind::Vector {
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
        let parent_native = self.validate(parent)?.native;
        self.validate(node)?;
        let node_native = self.placement_native(node.token);
        if node == self.root {
            return Err(BridgeError::RootBoundary);
        }
        if self.records[&parent.token].kind == Kind::Text {
            return Err(BridgeError::TextParent);
        }
        if matches!(self.records[&parent.token].kind, Kind::Field | Kind::Editor) {
            return Err(BridgeError::EditableParent);
        }
        if self.records[&parent.token].kind == Kind::Image {
            return Err(BridgeError::ImageParent);
        }
        if self.records[&parent.token].kind == Kind::Vector {
            return Err(BridgeError::VectorParent);
        }
        let anchor_native = if let Some(anchor) = anchor {
            let record = self.validate(anchor)?;
            if record.parent != Some(parent.token) {
                return Err(BridgeError::InvalidAnchor);
            }
            Some(self.placement_native(anchor.token))
        } else {
            None
        };
        if self.records[&node.token].first.is_none() {
            if parent.token == node.token {
                return Err(BridgeError::Cycle);
            }
        } else {
            let mut ancestor = Some(parent.token);
            while let Some(token) = ancestor {
                if token == node.token {
                    return Err(BridgeError::Cycle);
                }
                ancestor = self.records[&token].parent;
            }
        }
        let record = &self.records[&node.token];
        if record.parent == Some(parent.token)
            && (anchor == Some(node) || record.next == anchor.map(|handle| handle.token))
        {
            return Ok(false);
        }
        let old_parent = record.parent;
        let node_portals = record.portal_count;
        let node_watches = record.attachment_count;
        let is_portal = record.kind == Kind::Portal;
        let same_parent = old_parent == Some(parent.token);
        let tracked = node_portals > 0 || node_watches > 0;
        let was_attached = tracked && old_parent.is_some_and(|p| self.attached(p));
        let now_attached = if !tracked {
            false
        } else if same_parent {
            was_attached
        } else {
            self.attached(parent.token)
        };
        self.dom.insert(parent_native, node_native, anchor_native);
        if tracked && !same_parent {
            self.adjust_ancestor_counts(
                old_parent,
                -i64::from(node_portals),
                -i64::from(node_watches),
            );
        }
        self.unlink(node.token);
        let previous = anchor
            .and_then(|handle| self.records[&handle.token].previous)
            .or_else(|| {
                if anchor.is_none() {
                    self.records[&parent.token].last
                } else {
                    None
                }
            });
        if let Some(previous) = previous {
            self.records.get_mut(&previous).unwrap().next = Some(node.token);
        } else {
            self.records.get_mut(&parent.token).unwrap().first = Some(node.token);
        }
        if let Some(anchor) = anchor {
            self.records.get_mut(&anchor.token).unwrap().previous = Some(node.token);
        } else {
            self.records.get_mut(&parent.token).unwrap().last = Some(node.token);
        }
        if let Some(watch) = &mut self.large_children {
            let count = &mut self.records.get_mut(&parent.token).unwrap().child_count;
            *count += 1;
            if *count == LARGE_CHILD_COUNT {
                watch.parents.insert(parent.token);
            }
            watch.topology_changed = true;
        }
        let record = self.records.get_mut(&node.token).unwrap();
        record.parent = Some(parent.token);
        record.previous = previous;
        record.next = anchor.map(|handle| handle.token);
        record.pending_detach = false;
        if tracked && !same_parent {
            self.adjust_ancestor_counts(
                Some(parent.token),
                i64::from(node_portals),
                i64::from(node_watches),
            );
        }
        debug_assert_eq!(self.dom.parent(node_native), Some(parent_native));
        if node_portals == 1 && is_portal {
            self.sync_single_portal(node.token, now_attached, true);
        } else if node_portals > 0 && (was_attached != now_attached || is_portal) {
            self.sync_portals(Some(node.token));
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
        self.validate(parent)?;
        let record = self.validate(node)?;
        if node == self.root {
            return Err(BridgeError::RootBoundary);
        }
        if record.parent != Some(parent.token) {
            return Err(BridgeError::WrongParent);
        }
        let node_portals = record.portal_count;
        let node_watches = record.attachment_count;
        let is_portal = record.kind == Kind::Portal;
        let tracked = node_portals > 0 || node_watches > 0;
        let was_attached = tracked && self.attached(parent.token);
        let native = self.placement_native(node.token);
        self.dom.detach(native);
        if tracked {
            self.adjust_ancestor_counts(
                Some(parent.token),
                -i64::from(node_portals),
                -i64::from(node_watches),
            );
        }
        self.unlink(node.token);
        let record = self.records.get_mut(&node.token).unwrap();
        record.pending_detach = true;
        self.pending.push(node.token);
        debug_assert_eq!(self.dom.parent(native), None);
        if node_portals == 1 && is_portal && was_attached {
            self.sync_single_portal(node.token, false, false);
        } else if node_portals > 0 && was_attached {
            self.sync_portals(None);
        }
        Ok(node_watches > 0 && was_attached)
    }

    pub(crate) fn add_attachment_watch(&mut self, token: u64) {
        self.adjust_ancestor_counts(Some(token), 0, 1);
    }

    pub(crate) fn remove_attachment_watch(&mut self, token: u64) {
        if self.records.contains_key(&token) {
            self.adjust_ancestor_counts(Some(token), 0, -1);
        }
    }

    fn adjust_ancestor_counts(
        &mut self,
        mut cursor: Option<u64>,
        portal_delta: i64,
        attachment_delta: i64,
    ) {
        if portal_delta == 0 && attachment_delta == 0 {
            return;
        }
        while let Some(token) = cursor {
            let Some(record) = self.records.get_mut(&token) else {
                break;
            };
            if portal_delta != 0 {
                let next = i64::from(record.portal_count) + portal_delta;
                debug_assert!(next >= 0, "portal subtree count underflow");
                record.portal_count = next as u32;
            }
            if attachment_delta != 0 {
                let next = i64::from(record.attachment_count) + attachment_delta;
                debug_assert!(next >= 0, "attachment watch subtree count underflow");
                record.attachment_count = next as u32;
            }
            cursor = record.parent;
        }
    }

    pub fn parent(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate(node)?.parent)
    }

    pub fn first_child(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate(node)?.first)
    }

    pub fn next_sibling(&self, node: Handle) -> Result<Option<Handle>, BridgeError> {
        self.related(self.validate(node)?.next)
    }

    /// Validates identity and native liveness before exposing a native ID to Rust.
    pub fn native(&self, node: Handle) -> Result<NodeId, BridgeError> {
        Ok(self.validate(node)?.native)
    }

    /// Returns `(native, kind, test_id, attached)` for a validated handle.
    pub fn node_metadata(
        &self,
        node: Handle,
    ) -> Result<(NodeId, &'static str, Option<String>, bool), BridgeError> {
        let record = self.validate(node)?;
        Ok((
            record.native,
            record.kind.category(),
            record.test_id.clone(),
            self.attached(node.token),
        ))
    }

    /// Visits `node`, its ancestors up to the region root, and all descendants in `node`'s subtree.
    pub(crate) fn any_token_in_chain_or_subtree(
        &self,
        node: Handle,
        mut predicate: impl FnMut(u64, NodeId) -> bool,
    ) -> Result<bool, BridgeError> {
        let start = self.validate(node)?;
        if predicate(node.token, start.native) {
            return Ok(true);
        }
        let mut parent = start.parent;
        while let Some(token) = parent {
            if let Some(rec) = self.records.get(&token) {
                if predicate(token, rec.native) {
                    return Ok(true);
                }
                parent = rec.parent;
            } else {
                break;
            }
        }
        let mut stack = Vec::new();
        if let Some(first) = start.first {
            stack.push(first);
        }
        while let Some(token) = stack.pop() {
            let Some(rec) = self.records.get(&token) else {
                continue;
            };
            if predicate(token, rec.native) {
                return Ok(true);
            }
            if let Some(next) = rec.next {
                stack.push(next);
            }
            if let Some(first) = rec.first {
                stack.push(first);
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
            if self
                .records
                .get(&token)
                .is_some_and(|record| record.pending_detach && record.parent.is_none())
            {
                self.invalidate_tree(token, &mut invalidated);
            }
        }
        self.pending.clear();
        self.retire_portal_parking();
        invalidated
    }

    /// Reclaims a detached allocation that was never published to JavaScript.
    pub(crate) fn discard_unpublished(&mut self, root: Handle) -> Vec<Handle> {
        let Some(record) = self.records.get(&root.token) else {
            return Vec::new();
        };
        if root.token == self.root.token || record.parent.is_some() {
            return Vec::new();
        }
        let native = record.native;
        let mount = self.records[&self.root.token].native;
        if self.dom.is_live(native) && self.dom.is_live(mount) {
            // Detaching a never-linked node alone won't schedule native frame collection.
            let anchor = self.retirement_anchor(mount);
            self.dom.insert(anchor, native, None);
            self.dom.detach(native);
        }
        let mut invalidated = Vec::new();
        self.invalidate_tree(root.token, &mut invalidated);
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

        let records = std::mem::take(&mut self.records);
        self.native_tokens.clear();
        let portals = std::mem::take(&mut self.portals);
        self.pending.clear();
        let portal_parking = self.portal_parking.take();
        let handles: Vec<Handle> = records.keys().map(|&token| self.handle(token)).collect();

        // Native DOM cleanup is best-effort: a poisoned document (after a touched turn unwind)
        // or a conflicting external borrow can panic in `create_element`/`insert`. Registry
        // ownership above is already unconditionally revoked and cleared.
        let dom = self.dom.clone();
        crate::js::catch_cleanup(|| {
            let Some(root_record) = records.get(&0) else {
                return;
            };
            let root_native = root_record.native;
            let mut unlinked = Vec::new();
            for (&token, record) in &records {
                let native = portals
                    .get(&token)
                    .map_or(record.native, |portal| portal.marker);
                if token == 0 || !dom.is_live(native) {
                    continue;
                }
                if record.parent == Some(0) {
                    dom.detach(native);
                } else if record.parent.is_none() {
                    unlinked.push(native);
                }
            }
            for &token in portals.keys() {
                if let Some(record) = records.get(&token) {
                    dom.detach(record.native);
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
        self.records.len().saturating_sub(1)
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

    fn handle(&self, token: u64) -> Handle {
        Handle { token, ..self.root }
    }

    fn validate(&self, handle: Handle) -> Result<&Record, BridgeError> {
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
        let record = self
            .records
            .get(&handle.token)
            .ok_or(BridgeError::StaleHandle)?;
        if record.native.document() != handle.document || !self.dom.is_live(record.native) {
            return Err(BridgeError::StaleHandle);
        }
        Ok(record)
    }

    fn related(&self, token: Option<u64>) -> Result<Option<Handle>, BridgeError> {
        token
            .map(|token| {
                let handle = self.handle(token);
                self.validate(handle)?;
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
            self.validate(self.root).map(|_| ())
        }
    }

    fn check_allocation(&self) -> Result<(), BridgeError> {
        self.check_turn()?;
        if self.live_count() >= self.max_nodes || self.next_token == u64::MAX {
            return Err(BridgeError::NodeLimit);
        }
        Ok(())
    }

    fn register(&mut self, native: NodeId, kind: Kind) -> Handle {
        let token = self.next_token;
        self.next_token += 1;
        self.nodes_created = self.nodes_created.saturating_add(1);
        self.records.insert(token, Record::new(native, kind));
        self.native_tokens.insert(native, token);
        self.handle(token)
    }

    fn unlink(&mut self, token: u64) {
        let record = &self.records[&token];
        let (parent, previous, next) = (record.parent, record.previous, record.next);
        if let Some(parent) = parent {
            if let Some(previous) = previous {
                self.records.get_mut(&previous).unwrap().next = next;
            } else {
                self.records.get_mut(&parent).unwrap().first = next;
            }
            if let Some(next) = next {
                self.records.get_mut(&next).unwrap().previous = previous;
            } else {
                self.records.get_mut(&parent).unwrap().last = previous;
            }
            if let Some(watch) = &mut self.large_children {
                let count = &mut self.records.get_mut(&parent).unwrap().child_count;
                if *count == LARGE_CHILD_COUNT {
                    watch.parents.remove(&parent);
                }
                *count -= 1;
            }
        }
        let record = self.records.get_mut(&token).unwrap();
        record.parent = None;
        record.previous = None;
        record.next = None;
    }

    fn placement_native(&self, token: u64) -> NodeId {
        self.portals
            .get(&token)
            .map_or(self.records[&token].native, |portal| portal.marker)
    }

    pub(crate) fn attached(&self, token: u64) -> bool {
        let mut current = Some(token);
        while let Some(token) = current {
            if token == 0 {
                return true;
            }
            current = self.records[&token].parent;
        }
        false
    }

    fn sync_single_portal(&self, token: u64, attached: bool, moved: bool) {
        let Some(portal) = self.portals.get(&token) else {
            return;
        };
        let native = self.records[&token].native;
        if !self.dom.is_live(native) {
            return;
        }
        let parking = self.portal_parking.expect("portals have a parking root");
        let root = self.records[&0].native;
        let parent = if attached {
            self.dom.overlay_root(root, portal.layer)
        } else {
            parking
        };
        if self.dom.parent(native) != Some(parent) || (attached && moved) {
            self.dom.insert(parent, native, None);
        }
    }

    fn sync_portals(&self, moved: Option<u64>) {
        if self.portals.is_empty() {
            return;
        }
        let parking = self.portal_parking.expect("portals have a parking root");
        let root = self.records[&0].native;
        for (&token, portal) in &self.portals {
            let native = self.records[&token].native;
            if !self.dom.is_live(native) {
                continue;
            }
            let attached = self.attached(token);
            let parent = if attached {
                self.dom.overlay_root(root, portal.layer)
            } else {
                parking
            };
            if self.dom.parent(native) != Some(parent) || (attached && moved == Some(token)) {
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
            let root = self.records[&0].native;
            if self.dom.is_live(parking) && self.dom.is_live(root) {
                let anchor = self.retirement_anchor(root);
                self.dom.insert(anchor, parking, None);
                self.dom.detach(parking);
            }
        }
    }

    fn invalidate_tree(&mut self, token: u64, invalidated: &mut Vec<Handle>) {
        let start = invalidated.len();
        invalidated.push(self.handle(token));
        let mut index = start;
        // The output doubles as a work queue, avoiding recursion on deep trees.
        while index < invalidated.len() {
            let record = self.records.remove(&invalidated[index].token).unwrap();
            // Count only reclaimed nodes here (not in `remove_tracking_attachments` or `dispose`)
            // so same-turn reinsertions count 0 and session teardown preserves final totals.
            self.nodes_removed = self.nodes_removed.saturating_add(1);
            if let Some(watch) = &mut self.large_children {
                let token = invalidated[index].token;
                if record.child_count >= LARGE_CHILD_COUNT {
                    watch.parents.remove(&token);
                }
                watch.sources.remove(&token);
            }
            if self.portals.remove(&invalidated[index].token).is_some() {
                self.dom.detach(record.native);
            }
            self.native_tokens.remove(&record.native);
            let mut child = record.first;
            while let Some(token) = child {
                invalidated.push(self.handle(token));
                child = self.records[&token].next;
            }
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
}
