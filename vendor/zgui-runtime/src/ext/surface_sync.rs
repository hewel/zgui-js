//! Frame-bound shell geometry derived from the same projected fragments as paint and hit testing.

use std::borrow::Cow;
use std::rc::{Rc, Weak};

use zgui_css::values::size::VisibilityValue;
use zgui_dom::NodeKey;
use zgui_geom::{Css, CssPx, Rect, Size};
use zgui_layout::{BlurPiece, BlurSurfaceMapping, BoxKind, resolve_blur_rects};
use zgui_platform::{InputRegion, PlatformError, PopupPlacement};

use super::Window;

type AnchorRect = Rect<CssPx, Css>;
type AnchorObserver = dyn Fn(Option<AnchorRect>);

struct WatchedAnchor {
    node: NodeKey,
    callback: Weak<AnchorObserver>,
    candidate: Option<Rect<CssPx, Css>>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct PopupRequest {
    pub(super) presented: CssPx,
    pub(super) reserve: CssPx,
}

#[derive(Default)]
pub(super) struct SurfaceSync {
    anchors: Vec<WatchedAnchor>,
    fixed_input: InputRegion,
    input_nodes: Vec<NodeKey>,
    applied_input: InputRegion,
    staged_input: Option<InputRegion>,
    /// Presented panel plus its drawable bleed, excluding the unpainted motion reserve.
    pub(super) popup_height: Option<CssPx>,
    pub(super) popup_request: Option<PopupRequest>,
}

impl Window {
    /// The logical backing-height reserve of a projected auto-height popup, excluding bleed.
    #[must_use]
    pub fn popup_auto_height_reserve(&self) -> Option<f32> {
        self.surface_sync
            .popup_request
            .map(|request| request.reserve.0)
    }

    /// Replaces the input region and the node handles that contribute to it on this surface.
    pub fn set_shell_input(&mut self, fixed: InputRegion, nodes: Vec<NodeKey>) {
        if self.surface_sync.fixed_input != fixed || self.surface_sync.input_nodes != nodes {
            self.surface_sync.fixed_input = fixed;
            self.surface_sync.input_nodes = nodes;
            self.request_frame();
        }
    }

    /// Follows an anchor for as long as the caller retains the observation callback.
    pub fn watch_popup_anchor(&mut self, node: NodeKey, callback: &Rc<dyn Fn(Option<AnchorRect>)>) {
        let weak = Rc::downgrade(callback);
        if !self
            .surface_sync
            .anchors
            .iter()
            .any(|existing| existing.callback.ptr_eq(&weak))
        {
            self.surface_sync.anchors.push(WatchedAnchor {
                node,
                callback: weak,
                candidate: None,
            });
            self.request_frame();
        }
    }

    /// Updates a node-anchored pop-up position without resetting a pending auto-height request.
    ///
    /// # Errors
    ///
    /// Returns any error from reconfiguring the underlying pop-up.
    pub fn reposition_popup_anchor(
        &mut self,
        placement: &PopupPlacement,
        mut size: Size<CssPx, Css>,
    ) -> Result<(), PlatformError> {
        let reserve = if let Some(request) = self.surface_sync.popup_request {
            size.height = request.presented;
            request.reserve
        } else {
            if let Some(target) = self.popup_auto_height_resolved() {
                size.height = CssPx(target);
            }
            CssPx(0.0)
        };
        self.surface
            .reconfigure_popup_presentation(placement, size, reserve)?;
        if let Some(auto) = &mut self.popup_auto_height {
            auto.policy.placement.anchor_rect = placement.anchor_rect;
        }
        Ok(())
    }

    fn presented_node_rect(&self, node: NodeKey) -> Option<Rect<CssPx, Css>> {
        self.node_region(&[node], self.shell_surface_mapping())
            .into_iter()
            .reduce(|a, b| a.union(b))
    }

    /// Resolves the presentation of an auto-height panel from its size-projecting boxes.
    /// Only boxes reaching the target bottom edge can carry its size motion; an independently
    /// changing item higher in a taller panel must not enlarge the surface or move its anchor.
    pub(super) fn projected_popup_height(&self, measured: f32) -> f32 {
        let layout = self.layout.borrow();
        let mut delta = None::<f32>;
        'boxes: for key in self.projection.sizing_boxes() {
            let Some((_, height)) = layout.projection(key).and_then(|frame| frame.size) else {
                continue;
            };
            let Some(target) = layout.layout_of(key) else {
                continue;
            };
            let mut bottom = target.size.height.0;
            let mut displacement = height - target.size.height.0;
            let mut ancestor = Some(key);
            while let Some(current) = ancestor {
                let Some(metrics) = layout.layout_of(current) else {
                    break;
                };
                bottom += metrics.origin.y.0 + metrics.margin.bottom.0;
                if let Some(frame) = layout.projection(current) {
                    if current != key && frame.size.is_some() {
                        // The ancestor already supplies the presented bottom clip.
                        continue 'boxes;
                    }
                    displacement += frame.dy;
                }
                ancestor = layout.node(current).parent;
                if let Some(parent) = ancestor {
                    let Some(parent_metrics) = layout.layout_of(parent) else {
                        break;
                    };
                    bottom += parent_metrics.padding.bottom.0 + parent_metrics.border.bottom.0;
                }
            }
            if (bottom - measured * self.scale).abs() <= self.scale.max(1.0) {
                let next = displacement / self.scale;
                if delta.is_none_or(|previous| next.abs() > previous.abs()) {
                    delta = Some(next);
                }
            }
        }
        measured + delta.unwrap_or_default()
    }

    pub(super) fn sync_shell_geometry(&mut self, transparent_bootstrap: bool) {
        let mut anchors = std::mem::take(&mut self.surface_sync.anchors);
        anchors.retain_mut(|anchor| {
            if anchor.callback.strong_count() == 0 {
                return false;
            }
            anchor.candidate = (!transparent_bootstrap)
                .then(|| self.presented_node_rect(anchor.node))
                .flatten();
            true
        });
        self.surface_sync.anchors = anchors;

        let state = &self.surface_sync;
        if state.fixed_input == InputRegion::Full
            && state.input_nodes.is_empty()
            && state.applied_input == InputRegion::Full
            && state.staged_input.is_none()
            && state.popup_height.is_none()
            && !transparent_bootstrap
        {
            return;
        }
        let next = if transparent_bootstrap {
            Cow::Owned(InputRegion::Empty)
        } else if state.input_nodes.is_empty() && state.popup_height.is_none() {
            Cow::Borrowed(&state.fixed_input)
        } else {
            let mapping = self.shell_surface_mapping();
            let mut fixed = match (&state.fixed_input, state.popup_height) {
                (InputRegion::Full, None) => Vec::new(),
                (InputRegion::Full, Some(height)) => vec![zgui_platform::InputRect {
                    x: 0,
                    y: 0,
                    width: mapping.destination.width.0.round() as i32,
                    height: height.0.round() as i32,
                }],
                (InputRegion::Rects(rects), _) => rects.clone(),
                _ => Vec::new(),
            };
            fixed.extend(
                self.node_region(&state.input_nodes, mapping)
                    .into_iter()
                    .map(|r| zgui_platform::InputRect {
                        x: r.origin.x.0 as i32,
                        y: r.origin.y.0 as i32,
                        width: r.size.width.0 as i32,
                        height: r.size.height.0 as i32,
                    }),
            );
            if let Some(height) = state.popup_height {
                let limit = height.0.round() as i32;
                for rect in &mut fixed {
                    rect.height = rect.height.min(limit.saturating_sub(rect.y));
                }
                fixed.retain(|rect| rect.height > 0);
            }
            Cow::Owned(if fixed.is_empty() {
                InputRegion::Empty
            } else {
                InputRegion::Rects(fixed)
            })
        };
        if *next != state.applied_input || state.staged_input.is_some() {
            self.surface.stage_shell_input_region(Some(&next));
            self.surface_sync.staged_input = Some(next.into_owned());
            // A region-only change still needs a committing frame; no bare commit may reveal a
            // projected target from a frame that is held waiting for the compositor.
            if self.damage.is_empty() {
                self.damage = zgui_bits::DamageSet::full();
            }
        }
    }

    pub(super) fn settle_shell_input(&mut self, outcome: zgui_render::FrameOutcome) {
        if matches!(
            outcome,
            zgui_render::FrameOutcome::Presented(_)
                | zgui_render::FrameOutcome::Skipped(zgui_render::SkipReason::Undamaged)
        ) {
            for anchor in &self.surface_sync.anchors {
                if let Some(callback) = anchor.callback.upgrade() {
                    callback(anchor.candidate);
                }
            }
        }
        match outcome {
            zgui_render::FrameOutcome::Presented(_) => {
                if let Some(next) = self.surface_sync.staged_input.take() {
                    self.surface.finalize_presented_shell_input();
                    self.surface_sync.applied_input = next;
                }
            }
            zgui_render::FrameOutcome::Skipped(zgui_render::SkipReason::Held) => {}
            _ => {
                if self.surface_sync.staged_input.take().is_some() {
                    self.surface.stage_shell_input_region(None);
                }
            }
        }
    }

    fn shell_surface_mapping(&self) -> BlurSurfaceMapping {
        let source = self.surface.size();
        let pixels = Size::new(
            source.width.0.round() as i32,
            source.height.0.round() as i32,
        );
        BlurSurfaceMapping {
            source,
            destination: self
                .surface
                .logical_extent_for(pixels, f64::from(self.scale)),
        }
    }

    fn node_region(&self, nodes: &[NodeKey], mapping: BlurSurfaceMapping) -> Vec<Rect<CssPx, Css>> {
        if nodes.is_empty() {
            return Vec::new();
        }
        let layout = self.layout.borrow();
        let document = self.document.borrow();
        let mut pieces = Vec::new();
        let mut rects = Vec::new();
        for &node in nodes {
            let Some(index) = document.store().index_of(node) else {
                continue;
            };
            let Some(&first) = layout.boxes_of(node).first() else {
                continue;
            };
            let projected = self.projection.registered()
                && std::iter::successors(Some(first), |&key| layout.node(key).parent).any(|key| {
                    layout
                        .node(key)
                        .source
                        .is_some_and(|node| self.projection.participates(node))
                });
            if !projected {
                // Match the original observeGeometry contract for ordinary nodes, including
                // clip-path shapes that cannot be expressed as rounded scan-line pieces.
                if let Some(rect) = zgui_layout::fragment::transform::placed::window_box(
                    &layout,
                    first,
                    &self.host.placements(),
                )
                .filter(|rect| !rect.is_empty())
                {
                    let css = |value: f32| CssPx(value / self.scale);
                    rects.push(Rect::new(
                        zgui_geom::Point::new(css(rect.origin.x.0), css(rect.origin.y.0)),
                        Size::new(css(rect.size.width.0), css(rect.size.height.0)),
                    ));
                }
                continue;
            }
            if document.store().is_effectively_inert_index(index) {
                continue;
            }
            for &key in layout.boxes_of(node) {
                let box_node = layout.node(key);
                if box_node.kind != BoxKind::Element
                    || box_node.pseudo.is_some()
                    || box_node.source != Some(node)
                    || box_node.style.get_inherited_box().visibility != VisibilityValue::Visible
                {
                    continue;
                }
                let declared = layout.custom_properties(key, &box_node.style);
                for &fragment in layout.fragments_of_box(key) {
                    let Some(fragment) = layout.fragment(fragment) else {
                        continue;
                    };
                    if !fragment.projection_suppresses_hit()
                        && let Some(piece) =
                            BlurPiece::from_fragment(&layout, fragment, declared, self.scale)
                    {
                        pieces.push(piece);
                    }
                }
            }
        }
        if !pieces.is_empty() {
            rects.extend(resolve_blur_rects(
                &pieces,
                &self.scene.clips,
                |id| self.scene.spatial.resolve(id),
                mapping,
            ));
        }
        rects
    }
}
