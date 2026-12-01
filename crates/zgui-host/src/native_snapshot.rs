//! Unified native-only tree snapshot, canonical Secure predicate, and layout-metrics reader.
//!
//! Serves both `--dev-inspect` (`inspector.rs`) and headless preview (`preview/pipeline/inspect.rs`)
//! without executing any application JavaScript. Coherence is encoded in [`SurfaceSnapshot`]:
//! layout-derived fields ([`CoherentLayout`]) cannot be read on an incoherent or missing frame.

use serde::Serialize;
use zgui::{
    reactive::prelude::GetUntracked,
    runtime::{CompletedFrame, Window},
    view::{NodeId, ViewHost},
    vocab::{Role, UiState},
};
use zgui_dom::{Document, NodeIndex, NodeKey};

use crate::{
    preview::evidence::{Bounds, ScrollMetrics},
    session::SessionRegion,
};

pub(crate) const DEFAULT_MAX_NODES: usize = 4096;
pub(crate) const DEFAULT_MAX_TEXT_BYTES: usize = 128 * 1024;
pub(crate) const DEFAULT_MAX_NODE_TEXT_BYTES: usize = 4096;
pub(crate) const DEFAULT_MAX_VISITS: usize = 100_000;

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoxEdges {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoxModel {
    pub border_box: Bounds,
    pub content_box: Bounds,
    pub padding: BoxEdges,
    pub border: BoxEdges,
    pub margin: BoxEdges,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ComputedStyleSummary {
    pub display: String,
    pub position: String,
    pub visibility: String,
    pub opacity: f32,
    pub font_size: f32,
}

/// How secure text subtrees are projected into node `text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RedactionMode {
    /// Replace every non-empty secure control or subtree with `"[REDACTED]"` (`--dev-inspect`).
    AllSecure,
    /// Preserve `<field secure>` masked bullets (`•••`) while redacting unmasked non-`<field>`
    /// secure controls such as `<box role="passwordInput">` or `<editor secure>` (`preview`).
    PreserveMaskedFieldBullets,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SnapshotBudgets {
    pub max_nodes: usize,
    pub max_text_bytes: usize,
    pub max_node_text_bytes: usize,
    pub max_visits: usize,
}

impl Default for SnapshotBudgets {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MAX_NODES,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            max_node_text_bytes: DEFAULT_MAX_NODE_TEXT_BYTES,
            max_visits: DEFAULT_MAX_VISITS,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SnapshotRequest {
    pub exclude_lock_surfaces: bool,
    pub session_locked: bool,
    pub include_tree: bool,
    pub include_style_and_box: bool,
    pub redaction: RedactionMode,
    pub budgets: SnapshotBudgets,
}

/// Frame coherence metadata observed without mutating the window.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameMeta {
    pub live_doc_rev: u64,
    pub live_style_rev: u64,
    pub completed: Option<CompletedFrame>,
}

/// Layout-derived properties only available when the completed frame matches the live DOM & style.
#[derive(Clone, Debug)]
pub(crate) struct CoherentLayout {
    pub enabled: Option<bool>,
    pub visible: Option<bool>,
    pub bounds_logical: Option<Bounds>,
    pub bounds_device: Option<Bounds>,
    pub box_model: Option<BoxModel>,
    pub computed_style: Option<ComputedStyleSummary>,
    pub scroll_metrics: Option<ScrollMetrics>,
}

/// One node record collected from `region.bridge.snapshot(...)` and native DOM/layout stores.
#[derive(Clone, Debug)]
pub(crate) struct SnapshotNodeEntry<L> {
    pub native: NodeId,
    pub token: u64,
    pub parent: Option<u64>,
    pub kind: &'static str,
    pub test_id: Option<String>,
    pub classes: Vec<String>,
    pub source: Option<String>,
    pub role: Option<String>,
    pub text: String,
    pub text_truncated: bool,
    pub redacted: bool,
    pub focused: bool,
    pub layout: L,
}

/// Tree snapshot parameterized by layout coherence (`CoherentLayout` vs `()`).
#[derive(Clone, Debug)]
pub(crate) struct TreeSnapshot<L> {
    pub nodes: Vec<SnapshotNodeEntry<L>>,
    pub native_nodes: Vec<ui_bridge::registry::SnapshotNode>,
    pub metadata_revision: u64,
    pub nodes_truncated: bool,
    pub text_truncated: bool,
}

/// Typed surface snapshot: `CoherentLayout` is unrepresentable on `Incoherent`, `NoWindow`,
/// or `Excluded` surfaces.
#[derive(Clone, Debug)]
pub(crate) enum SurfaceSnapshot {
    Excluded(&'static str),
    NoWindow,
    Incoherent {
        status: &'static str,
        frame: FrameMeta,
        tree: Option<TreeSnapshot<()>>,
    },
    Coherent {
        frame: FrameMeta,
        tree: Option<TreeSnapshot<CoherentLayout>>,
    },
}

/// Whether `window`'s last completed frame is layout/document/style coherent with live state.
#[must_use]
pub(crate) fn is_window_coherent(window: &Window) -> bool {
    let live_doc_rev = window.dom().revision();
    let live_style_rev = window.style_revision();
    window.completed_frame().is_some_and(|frame| {
        frame.layout_document_coherent
            && frame.document_revision == live_doc_rev
            && frame.style_revision == live_style_rev
    })
}

/// Whether a single DOM element record itself is secure via `attr("secure")` or `Role::PasswordInput`.
fn is_own_secure_index(window: &Window, document: &Document, index: NodeIndex) -> bool {
    let record = document.store().core(index);
    if zgui_dom::Node::new(record).attr("secure").is_some() {
        return true;
    }
    let native = zgui_view_dom::id::to_view(document.store().key_of(index));
    window
        .dom()
        .semantics(native)
        .is_some_and(|sem| sem.role == Role::PasswordInput)
}

/// Whether `index` is a native `<field secure>` whose DOM text projection is already masked (`•••`).
fn is_masked_secure_field(document: &Document, index: NodeIndex) -> bool {
    let record = document.store().core(index);
    zgui_dom::Node::new(record).attr("secure").is_some()
        && record.local_name().as_str() == "field"
}

/// Canonical secure predicate across `key` and all of its DOM ancestors (`attr("secure")` or
/// `Role::PasswordInput`).
#[must_use]
pub(crate) fn is_secure_doc_key(window: &Window, document: &Document, key: NodeKey) -> bool {
    let mut next = document.store().index_of(key);
    while let Some(index) = next {
        if is_own_secure_index(window, document, index) {
            return true;
        }
        next = document.store().core(index).parent();
    }
    false
}

/// Whether `native` or any ancestor is a secure / password control (`attr("secure")` or
/// `Role::PasswordInput`).
#[must_use]
pub(crate) fn is_secure_node(window: &Window, native: NodeId) -> bool {
    if let Some(key) = zgui_view_dom::id::to_document(native) {
        let document = window.document().borrow();
        return is_secure_doc_key(window, &document, key);
    }
    window
        .dom()
        .semantics(native)
        .is_some_and(|sem| sem.role == Role::PasswordInput)
}

/// Whether `native`, any ancestor, or any descendant in `window`'s document is a secure control.
#[must_use]
pub(crate) fn is_secure_subtree(window: &Window, native: NodeId) -> bool {
    if is_secure_node(window, native) {
        return true;
    }
    let Some(key) = zgui_view_dom::id::to_document(native) else {
        return false;
    };
    let document = window.document().borrow();
    let Some(root_idx) = document.store().index_of(key) else {
        return false;
    };
    let mut pending = vec![root_idx];
    while let Some(index) = pending.pop() {
        if is_own_secure_index(window, &document, index) {
            return true;
        }
        let core = document.store().core(index);
        if index != root_idx
            && let Some(next) = core.next_sibling()
        {
            pending.push(next);
        }
        if let Some(child) = core.first_child() {
            pending.push(child);
        }
    }
    false
}

/// Returns the closest secure ancestor/self index for `index`, if any.
fn nearest_secure_ancestor(
    window: &Window,
    document: &Document,
    index: NodeIndex,
) -> Option<NodeIndex> {
    let mut cursor = Some(index);
    while let Some(node_idx) = cursor {
        if is_own_secure_index(window, document, node_idx) {
            return Some(node_idx);
        }
        cursor = document.store().core(node_idx).parent();
    }
    None
}

fn should_redact_secure_node(
    document: &Document,
    secure_idx: NodeIndex,
    mode: RedactionMode,
) -> bool {
    match mode {
        RedactionMode::AllSecure => true,
        RedactionMode::PreserveMaskedFieldBullets => !is_masked_secure_field(document, secure_idx),
    }
}

/// Bounded raw DOM text walk used internally to check non-emptiness or read unredacted nodes.
fn bounded_raw_text(
    document: &Document,
    root: NodeIndex,
    bytes: usize,
    visits: &mut usize,
) -> (String, bool) {
    let mut text = String::new();
    let mut pending = vec![root];
    while let Some(index) = pending.pop() {
        if *visits == 0 {
            return (text, true);
        }
        *visits -= 1;
        if let Some(own) = zgui_dom::text::node::text_of(document.store(), index) {
            let keep = own.floor_char_boundary(bytes.saturating_sub(text.len()).min(own.len()));
            text.push_str(&own[..keep]);
            if keep < own.len() {
                return (text, true);
            }
        }
        let core = document.store().core(index);
        if index != root
            && let Some(next) = core.next_sibling()
        {
            pending.push(next);
        }
        if let Some(child) = core.first_child() {
            pending.push(child);
        }
    }
    (text, false)
}

/// Bounded native text walk enforcing `mode` across self, ancestors, and descendants.
fn bounded_redacted_text(
    window: &Window,
    document: &Document,
    root: NodeIndex,
    bytes: usize,
    visits: &mut usize,
    mode: RedactionMode,
) -> (String, bool, bool) {
    if let Some(secure_ancestor) = nearest_secure_ancestor(window, document, root)
        && should_redact_secure_node(document, secure_ancestor, mode)
    {
        let (raw, truncated) = bounded_raw_text(document, root, 1, visits);
        let redacted = if raw.is_empty() {
            String::new()
        } else {
            "[REDACTED]".to_owned()
        };
        return (redacted, truncated, true);
    }

    let mut text = String::new();
    let mut pending = vec![root];
    let mut redacted_any = false;
    while let Some(index) = pending.pop() {
        if *visits == 0 {
            return (text, true, redacted_any);
        }
        *visits -= 1;
        if is_own_secure_index(window, document, index)
            && should_redact_secure_node(document, index, mode)
        {
            redacted_any = true;
            let (raw, _) = bounded_raw_text(document, index, 1, visits);
            if !raw.is_empty() && text.len() + "[REDACTED]".len() <= bytes {
                text.push_str("[REDACTED]");
            }
            let core = document.store().core(index);
            if index != root
                && let Some(next) = core.next_sibling()
            {
                pending.push(next);
            }
            continue;
        }
        if let Some(own) = zgui_dom::text::node::text_of(document.store(), index) {
            let keep = own.floor_char_boundary(bytes.saturating_sub(text.len()).min(own.len()));
            text.push_str(&own[..keep]);
            if keep < own.len() {
                return (text, true, redacted_any);
            }
        }
        let core = document.store().core(index);
        if index != root
            && let Some(next) = core.next_sibling()
        {
            pending.push(next);
        }
        if let Some(child) = core.first_child() {
            pending.push(child);
        }
    }
    (text, false, redacted_any)
}

/// Read native enabled/visible state from a coherent frame without running JS.
fn native_state_inner(
    document: &Document,
    layout: &zgui_layout::LayoutStore,
    native: NodeId,
) -> Option<(bool, bool)> {
    let key = zgui_view_dom::id::to_document(native)?;
    let mut next = Some(document.store().index_of(key)?);
    let mut enabled = true;
    while let Some(index) = next {
        let core = document.store().core(index);
        enabled &= !core.ui_state().contains(UiState::DISABLED);
        next = core.parent();
    }
    let visible = layout.boxes_of(key).iter().any(|box_| {
        layout.get(*box_).is_some_and(|node| {
            node.style.get_inherited_box().visibility
                == zgui_css::values::size::VisibilityValue::Visible
        }) && layout.fragments_of_box(*box_).iter().any(|fragment| {
            layout.fragment(*fragment).is_some_and(|fragment| {
                fragment.border_box.size.width.0 > 0.0 && fragment.border_box.size.height.0 > 0.0
            })
        })
    });
    Some((enabled, visible))
}

/// Read canonical box model via `zgui_layout::metrics::for_node` (resolved `%`/`auto` margins
/// and scrollbar-inset `contentBox`).
pub(crate) fn box_model_for_node(window: &Window, native: NodeId, scale: f64) -> Option<BoxModel> {
    let key = zgui_view_dom::id::to_document(native)?;
    let document = window.document().borrow();
    let layout = window.layout().borrow();
    let placements = window.placements();
    box_model_inner(&document, &layout, &placements, key, scale)
}

fn box_model_inner(
    document: &Document,
    layout: &zgui_layout::LayoutStore,
    placements: &zgui::scene::Placements,
    key: NodeKey,
    scale: f64,
) -> Option<BoxModel> {
    let metrics = zgui_layout::metrics::for_node(document, layout, placements, key, scale as f32)?;
    let rect = |r: zgui::geom::Rect<zgui::geom::DevicePx, zgui::geom::Device>| Bounds {
        x: f64::from(r.origin.x.0) / scale,
        y: f64::from(r.origin.y.0) / scale,
        width: f64::from(r.size.width.0) / scale,
        height: f64::from(r.size.height.0) / scale,
    };
    let edges = |e: zgui::geom::Edges<zgui::geom::DevicePx>| BoxEdges {
        top: f64::from(e.top.0) / scale,
        right: f64::from(e.right.0) / scale,
        bottom: f64::from(e.bottom.0) / scale,
        left: f64::from(e.left.0) / scale,
    };
    Some(BoxModel {
        border_box: rect(metrics.border_box),
        content_box: rect(metrics.content_box),
        padding: edges(metrics.padding),
        border: edges(metrics.border),
        margin: edges(metrics.margin),
    })
}

fn computed_style_inner(
    layout: &zgui_layout::LayoutStore,
    key: NodeKey,
) -> Option<ComputedStyleSummary> {
    let &box_key = layout.boxes_of(key).first()?;
    let style = &layout.get(box_key)?.style;
    Some(ComputedStyleSummary {
        display: format!("{:?}", style.get_box().display),
        position: format!("{:?}", style.get_box().position),
        visibility: format!("{:?}", style.get_inherited_box().visibility),
        opacity: style.get_effects().opacity,
        font_size: style.get_font().font_size.computed_size().px(),
    })
}

fn scroll_metrics_inner(
    window: &Window,
    layout: &zgui_layout::LayoutStore,
    native: NodeId,
    scale: f64,
) -> Option<ScrollMetrics> {
    let key = zgui_view_dom::id::to_document(native)?;
    let region = zgui_layout::scroll_region::region_of_element(layout, key)?;
    let position = ViewHost::scroll_position(window.host().as_ref(), native);
    let epsilon = f64::from(zgui_layout::scroll_region::bar::EPSILON);
    let viewport_width = f64::from(region.scrollport.size.width.0);
    let viewport_height = f64::from(region.scrollport.size.height.0);
    let content_width = f64::from(region.content.width.0);
    let content_height = f64::from(region.content.height.0);
    Some(ScrollMetrics {
        offset_x: f64::from(position.offset.x.0) / scale,
        offset_y: f64::from(position.offset.y.0) / scale,
        viewport_width: viewport_width / scale,
        viewport_height: viewport_height / scale,
        content_width: content_width / scale,
        content_height: content_height / scale,
        overflow_x: region.scrolls_x && content_width > viewport_width + epsilon,
        overflow_y: region.scrolls_y && content_height > viewport_height + epsilon,
        scrolls_x: region.scrolls_x,
        scrolls_y: region.scrolls_y,
    })
}

pub(crate) fn node_classes_and_source(
    document: &Document,
    index: NodeIndex,
) -> (Vec<String>, Option<String>) {
    let classes = document
        .store()
        .classes_of(index)
        .iter()
        .map(|atom| atom.0.to_string())
        .collect();
    let source = zgui_dom::Node::new(document.store().core(index))
        .attr("data-zgui-source")
        .map(|s| s.as_str().to_owned());
    (classes, source)
}

/// Capture one surface snapshot without executing JS. Layout-derived fields are populated only
/// inside [`SurfaceSnapshot::Coherent`].
pub(crate) fn capture_surface(
    window: Option<&Window>,
    region: &SessionRegion,
    req: SnapshotRequest,
) -> SurfaceSnapshot {
    if req.session_locked || (req.exclude_lock_surfaces && region.is_lock_surface()) {
        return SurfaceSnapshot::Excluded("session-lock-surface-forbidden");
    }
    let Some(window) = window else {
        return SurfaceSnapshot::NoWindow;
    };

    let live_doc_rev = window.dom().revision();
    let live_style_rev = window.style_revision();
    let completed = window.completed_frame();
    let frame = FrameMeta {
        live_doc_rev,
        live_style_rev,
        completed,
    };
    let coherent = completed.is_some_and(|c| {
        c.layout_document_coherent
            && c.document_revision == live_doc_rev
            && c.style_revision == live_style_rev
    });
    let status = match completed {
        None => "no-completed-frame",
        Some(_) if coherent => "coherent",
        Some(_) => "historical-incoherent",
    };

    if !req.include_tree {
        return if coherent {
            SurfaceSnapshot::Coherent { frame, tree: None }
        } else {
            SurfaceSnapshot::Incoherent {
                status,
                frame,
                tree: None,
            }
        };
    }

    let owned = region.bridge.snapshot(req.budgets.max_nodes);
    let document = window.document().borrow();
    let focused = region.region.host.focused().get_untracked();
    let scale = window.surface().scale_factor();
    let mut text_budget = req.budgets.max_text_bytes;
    let mut visit_budget = req.budgets.max_visits;
    let mut text_truncated = false;

    if coherent {
        let layout = window.layout().borrow();
        let placements = window.placements();
        let mut nodes = Vec::with_capacity(owned.nodes.len());
        for node in &owned.nodes {
            let index = zgui_view_dom::id::resolve(&document, node.native);
            let (text, truncated, redacted) = bounded_redacted_text(
                window,
                &document,
                index,
                text_budget.min(req.budgets.max_node_text_bytes),
                &mut visit_budget,
                req.redaction,
            );
            text_budget = text_budget.saturating_sub(text.len());
            text_truncated |= truncated;

            let (classes, source) = node_classes_and_source(&document, index);
            let role = window
                .dom()
                .semantics(node.native)
                .map(|sem| format!("{:?}", sem.role));
            let raw_bounds = ViewHost::window_box(window.host().as_ref(), node.native);
            let to_bounds = |divisor: f64| {
                raw_bounds.map(|b| Bounds {
                    x: f64::from(b.origin.x.0) / divisor,
                    y: f64::from(b.origin.y.0) / divisor,
                    width: f64::from(b.size.width.0) / divisor,
                    height: f64::from(b.size.height.0) / divisor,
                })
            };
            let state = native_state_inner(&document, &layout, node.native);
            let key = zgui_view_dom::id::to_document(node.native);
            let (box_model, computed_style) = if req.include_style_and_box {
                (
                    key.and_then(|k| box_model_inner(&document, &layout, &placements, k, scale)),
                    key.and_then(|k| computed_style_inner(&layout, k)),
                )
            } else {
                (None, None)
            };
            let scroll = scroll_metrics_inner(window, &layout, node.native, scale);

            nodes.push(SnapshotNodeEntry {
                native: node.native,
                token: node.token,
                parent: node.parent,
                kind: node.kind,
                test_id: node.test_id.clone(),
                classes,
                source,
                role,
                text,
                text_truncated: truncated,
                redacted,
                focused: focused == Some(node.native),
                layout: CoherentLayout {
                    enabled: state.map(|v| v.0),
                    visible: state.map(|v| v.1),
                    bounds_logical: to_bounds(scale),
                    bounds_device: to_bounds(1.0),
                    box_model,
                    computed_style,
                    scroll_metrics: scroll,
                },
            });
        }
        SurfaceSnapshot::Coherent {
            frame,
            tree: Some(TreeSnapshot {
                nodes,
                native_nodes: owned.nodes,
                metadata_revision: owned.metadata_revision,
                nodes_truncated: owned.truncated,
                text_truncated,
            }),
        }
    } else {
        let mut nodes = Vec::with_capacity(owned.nodes.len());
        for node in &owned.nodes {
            let index = zgui_view_dom::id::resolve(&document, node.native);
            let (text, truncated, redacted) = bounded_redacted_text(
                window,
                &document,
                index,
                text_budget.min(req.budgets.max_node_text_bytes),
                &mut visit_budget,
                req.redaction,
            );
            text_budget = text_budget.saturating_sub(text.len());
            text_truncated |= truncated;

            let (classes, source) = node_classes_and_source(&document, index);
            let role = window
                .dom()
                .semantics(node.native)
                .map(|sem| format!("{:?}", sem.role));

            nodes.push(SnapshotNodeEntry {
                native: node.native,
                token: node.token,
                parent: node.parent,
                kind: node.kind,
                test_id: node.test_id.clone(),
                classes,
                source,
                role,
                text,
                text_truncated: truncated,
                redacted,
                focused: focused == Some(node.native),
                layout: (),
            });
        }
        SurfaceSnapshot::Incoherent {
            status,
            frame,
            tree: Some(TreeSnapshot {
                nodes,
                native_nodes: owned.nodes,
                metadata_revision: owned.metadata_revision,
                nodes_truncated: owned.truncated,
                text_truncated,
            }),
        }
    }
}
