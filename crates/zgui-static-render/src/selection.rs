use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use unicode_segmentation::UnicodeSegmentation;
use zgui_css::{
    ComputedStyle,
    values::{effect::FilterValue, size::VisibilityValue, ui::UserSelectValue},
};
use zgui_dom::{NodeIndex, NodeKey, NodeKind, side::BoxKey, text::text_of};
use zgui_geom::{
    Corners, Device, DevicePx, Matrix4, Point, Rect as GeomRect, Size, Vec2, transformed_bounds,
};
use zgui_layout::{
    Fragment, FragmentKind,
    fragment::{
        FragKey,
        hit::{element_of, transform::into_local},
        transform::placed::onto_device,
    },
    node::kind::BoxKind,
};
use zgui_paint::emit::group::INVISIBLE_OPACITY;
use zgui_scene::{ClipLink, ClipNode};
use zgui_text::{ShapedClusters, TextMap};

use crate::{Fault, PreparedLayout, Rect, document::Frame};

type DevicePoint = Point<DevicePx, Device>;
type DeviceRect = GeomRect<DevicePx, Device>;

/// A point in the prepared document's logical coordinate space, in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LogicalPoint {
    /// Distance from the document origin along the horizontal axis.
    pub x: f64,
    /// Distance from the document origin along the vertical axis.
    pub y: f64,
}

/// A nonempty text range borrowing one prepared layout.
///
/// Computing the range does not allocate the copied text or its highlight rectangles.
#[derive(Clone)]
pub struct TextSelection<'layout> {
    frame: &'layout Frame,
    index: &'layout SelectionIndex,
    scope: Range<usize>,
    span: Span,
}

impl std::fmt::Debug for TextSelection<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextSelection")
            .finish_non_exhaustive()
    }
}

impl PreparedLayout {
    /// Resolves a drag to a read-only text range in the named subtree of this snapshot.
    ///
    /// The anchor must hit a visible, selectable text run. A focus in whitespace within the
    /// container snaps to the nearest selectable caret. Missing the scope, a collapsed range,
    /// or a container with no selectable text returns `Ok(None)`. Reversing the endpoints does
    /// not change the text's document order. Editable values and secure subtrees are excluded.
    ///
    /// # Errors
    ///
    /// Returns an invalid-request fault for an unknown container key or a coordinate that is not
    /// finite or cannot be represented by the layout's device coordinates.
    pub fn select_text(
        &self,
        container_key: &str,
        anchor: LogicalPoint,
        focus: LogicalPoint,
    ) -> Result<Option<TextSelection<'_>>, Fault> {
        self.selection_at(container_key, anchor, Some(focus))
    }

    /// Selects the visible, selectable text of the paragraph hit at `point`. Inline styles
    /// and soft wraps do not split a paragraph. A click outside text returns `Ok(None)`.
    ///
    /// # Errors
    /// An unknown container or invalid coordinate has the same error as [`Self::select_text`].
    pub fn select_paragraph(
        &self,
        container_key: &str,
        point: LogicalPoint,
    ) -> Result<Option<TextSelection<'_>>, Fault> {
        self.selection_at(container_key, point, None)
    }

    fn selection_at(
        &self,
        container_key: &str,
        anchor: LogicalPoint,
        focus: Option<LogicalPoint>,
    ) -> Result<Option<TextSelection<'_>>, Fault> {
        let frame = &self.baseline;
        let container = *frame.keys.get(container_key).ok_or_else(|| {
            Fault::invalid(format!("unknown selection container key {container_key:?}"))
        })?;
        let to_device = |point: LogicalPoint| {
            frame.device_point(point.x, point.y).ok_or_else(|| {
                Fault::invalid("selection coordinates must be finite device-representable numbers")
            })
        };
        let anchor = to_device(anchor)?;
        let focus = focus.map(to_device).transpose()?;
        if focus == Some(anchor) {
            return Ok(None);
        }
        let index = frame.selection.get_or_init(|| SelectionIndex::build(frame));
        let Some(scope) = index.scopes.get(&container) else {
            return Ok(None);
        };
        let Some(anchor) = index.endpoint(frame, container, scope, anchor, Endpoint::Anchor) else {
            return Ok(None);
        };
        let span = if let Some(point) = focus {
            let Some(end) = index.endpoint(frame, container, scope, point, Endpoint::Focus) else {
                return Ok(None);
            };
            Span {
                start: anchor.min(end),
                end: anchor.max(end),
            }
        } else {
            // `context` is also the block boundary used by TextSelection::text() when copying.
            let context = index.runs[anchor.run].context;
            let mut first = anchor.run;
            let mut last = first;
            while first > scope.start && index.runs[first - 1].context == context {
                first -= 1;
            }
            while last + 1 < scope.end && index.runs[last + 1].context == context {
                last += 1;
            }
            Span {
                start: Position {
                    run: first,
                    byte: 0,
                },
                end: Position {
                    run: last,
                    byte: usize::MAX,
                },
            }
        };
        let selection = TextSelection {
            frame,
            index,
            scope: scope.clone(),
            span,
        };
        let nonempty = selection.clusters().next().is_some();
        Ok(nonempty.then_some(selection))
    }
}

impl TextSelection<'_> {
    /// Copies the selected source text in document order, with newlines between text blocks.
    ///
    /// Soft wrapping does not add newlines.
    #[must_use]
    pub fn text(&self) -> String {
        let mut spans: Vec<_> = self.clusters().map(|cluster| &cluster.span).collect();
        spans.sort_unstable_by_key(|span| span.start);
        let store = self.frame.document.store();
        let mut output = String::new();
        let mut previous: Option<Position> = None;
        for span in spans {
            let start = previous.map_or(span.start, |end| end.max(span.start));
            if start >= span.end {
                continue;
            }
            for run_index in start.run..=span.end.run {
                let run = &self.index.runs[run_index];
                let Some(text) = text_of(store, run.node) else {
                    continue;
                };
                let from = if run_index == start.run {
                    start.byte
                } else {
                    0
                };
                let to = if run_index == span.end.run {
                    span.end.byte
                } else {
                    text.len()
                };
                if from == to {
                    continue;
                }
                if let Some(end) = previous {
                    if end.run == run_index {
                        // A generated space may stand for several source bytes, and a forced
                        // line break need not have a glyph. Preserve those source gaps, but
                        // never bridge non-whitespace (which could have been clipped away).
                        let gap = &text[end.byte..from];
                        if gap.chars().all(char::is_whitespace) {
                            output.push_str(gap);
                        }
                    } else if self.index.runs[end.run].context != run.context {
                        output.push('\n');
                    }
                }
                output.push_str(&text[from..to]);
                previous = Some(Position {
                    run: run_index,
                    byte: to,
                });
            }
        }
        output
    }

    /// Returns highlight bands in logical document coordinates for the caller to draw.
    ///
    /// The bands follow the shaped lines, not the order in which the source is copied. Transformed
    /// bands and nonrectangular overflow clips are represented by their axis-aligned bounds.
    #[must_use]
    pub fn rectangles(&self) -> Vec<Rect> {
        let mut rectangles = Vec::new();
        for line in self.lines() {
            let mut band: Option<(f32, f32)> = None;
            for cluster in line.clusters.iter().filter(|cluster| self.covers(cluster)) {
                if cluster.left == cluster.right {
                    continue;
                }
                match band {
                    Some((_, ref mut right)) if cluster.left <= right.next_up() => {
                        *right = right.max(cluster.right);
                    }
                    _ => {
                        if let Some((left, right)) = band {
                            line.push_rect(self.frame, left, right, &mut rectangles);
                        }
                        band = Some((cluster.left, cluster.right));
                    }
                }
            }
            if let Some((left, right)) = band {
                line.push_rect(self.frame, left, right, &mut rectangles);
            }
        }
        rectangles
    }

    fn covers(&self, cluster: &Cluster) -> bool {
        cluster.in_scope(&self.scope)
            && self.span.start <= cluster.span.start
            && self.span.end >= cluster.span.end
    }

    fn lines(&self) -> impl Iterator<Item = &Line> {
        self.index
            .lines
            .iter()
            .filter(|line| self.span.start < line.span.end && line.span.start < self.span.end)
    }

    fn clusters(&self) -> impl Iterator<Item = &Cluster> {
        self.lines()
            .flat_map(|line| &line.clusters)
            .filter(|cluster| self.covers(cluster))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    run: usize,
    byte: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Span {
    start: Position,
    end: Position,
}

struct Run {
    node: NodeIndex,
    context: BoxKey,
}

struct Cluster {
    span: Span,
    left: f32,
    right: f32,
    rtl: bool,
}

impl Cluster {
    fn in_scope(&self, scope: &Range<usize>) -> bool {
        self.span.start.run >= scope.start && self.span.end.run < scope.end
    }

    fn caret(&self, local_x: f32) -> Position {
        if (local_x < f32::midpoint(self.left, self.right)) != self.rtl {
            self.span.start
        } else {
            self.span.end
        }
    }
}

struct Line {
    fragment: FragKey,
    clip: DeviceRect,
    bounds: DeviceRect,
    clusters: Vec<Cluster>,
    span: Span,
}

impl Line {
    fn push_rect(&self, frame: &Frame, left: f32, right: f32, output: &mut Vec<Rect>) {
        if let Some(fragment) = frame.layout.fragment(self.fragment)
            && let Some(rect) = band_bounds(frame, fragment, self.clip, left, right)
        {
            output.push(Rect::from_device(rect, f64::from(frame.scale)));
        }
    }
}

#[derive(Clone, Copy)]
enum Endpoint {
    Anchor,
    Focus,
}

#[derive(Default)]
pub(super) struct SelectionIndex {
    scopes: HashMap<NodeKey, Range<usize>>,
    runs: Vec<Run>,
    lines: Vec<Line>,
    line_by_fragment: HashMap<FragKey, usize>,
}

impl SelectionIndex {
    fn build(frame: &Frame) -> Self {
        let mut index = Self::default();
        let store = frame.document.store();
        let mut run_by_node = HashMap::new();
        let mut contexts = Vec::new();
        let mut seen_contexts = HashSet::new();
        let mut source_boundaries = Vec::new();

        // Walk the DOM, not the laid-out boxes: CSS may reorder siblings or move them to a new
        // stacking context, but copied text is logically ordered. Remember scopes as run slices.
        enum Visit {
            Enter(NodeIndex, bool, bool),
            Exit(NodeKey, usize),
        }
        let mut stack = vec![Visit::Enter(frame.document.document_index(), true, true)];
        while let Some(visit) = stack.pop() {
            let (node, selectable, visible) = match visit {
                Visit::Enter(node, selectable, visible) => (node, selectable, visible),
                Visit::Exit(key, start) => {
                    if start < index.runs.len() {
                        index.scopes.insert(key, start..index.runs.len());
                    }
                    continue;
                }
            };
            let key = store.key_of(node);
            let core = store.core(node);
            if core.kind() == NodeKind::Text {
                if !selectable || !visible {
                    continue;
                }
                let (Some(text), Some(context)) = (text_of(store, node), text_context(frame, key))
                else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                // ASCII uses byte boundaries. Keep the Unicode boundaries even if a missing-glyph
                // fallback or style transform made the shaper split one extended grapheme.
                let boundaries = if text.is_ascii() {
                    Vec::new()
                } else {
                    text.grapheme_indices(true)
                        .map(|(offset, _)| offset)
                        .chain([text.len()])
                        .collect()
                };
                source_boundaries.push((text.len(), boundaries));
                run_by_node.insert(key, index.runs.len());
                index.runs.push(Run { node, context });
                if seen_contexts.insert(context) {
                    contexts.push(context);
                }
                continue;
            }

            let mut selectable = selectable;
            let mut visible = visible;
            if core.kind().is_element() {
                if excluded(frame, node) {
                    continue;
                }
                if let Some(style) = frame.document.node(node).primary_style() {
                    if invisible(&style) {
                        continue;
                    }
                    selectable = match style.get_ui().user_select {
                        UserSelectValue::Auto => selectable,
                        UserSelectValue::None => false,
                        _ => true,
                    };
                    visible = style.get_inherited_box().visibility == VisibilityValue::Visible;
                }
                stack.push(Visit::Exit(key, index.runs.len()));
            }
            let mut child = core.last_child();
            while let Some(node) = child {
                stack.push(Visit::Enter(node, selectable, visible));
                child = store.core(node).prev_sibling();
            }
        }

        let mut rounded_clips = Vec::new();
        for context in contexts {
            let Some(resolution) = frame.layout.inline_resolution(context) else {
                continue;
            };
            let sources: Vec<_> = resolution
                .sources
                .iter()
                .map(|&source| {
                    let node = frame.layout.get(source)?.source?;
                    run_by_node
                        .get(&node)
                        .copied()
                        .filter(|&run| index.runs[run].context == context)
                })
                .collect();
            for &key in frame.layout.fragments_of_box(context) {
                let Some(fragment) = frame.layout.fragment(key) else {
                    continue;
                };
                let FragmentKind::Line { line, .. } = fragment.kind else {
                    continue;
                };
                let Some(geometry) = resolution.lines.get(usize::from(line)) else {
                    continue;
                };
                let clip = frame
                    .scene
                    .clips
                    .bounds_placed(fragment.clip, &|space| frame.placements.get(space).copied());
                rounded_clips.clear();
                collect_rounded_clips(frame, fragment, &mut rounded_clips);
                let origin = fragment.border_box.left().0;
                let (min_x, max_x) =
                    geometry
                        .ellipsis
                        .map_or((f32::NEG_INFINITY, f32::INFINITY), |cut| {
                            let cutoff = origin - geometry.offset + cut.cutoff;
                            if cut.at_start {
                                (cutoff, f32::INFINITY)
                            } else {
                                (f32::NEG_INFINITY, cutoff)
                            }
                        });
                let mut clusters = Vec::new();
                frame.text.visit_clusters(resolution.key, line, &mut |run| {
                    let run_left = origin + run.start.0;
                    for cluster in run.clusters {
                        let Some(span) = source_span(
                            &resolution.map,
                            &sources,
                            &source_boundaries,
                            &cluster.text,
                        ) else {
                            continue;
                        };
                        let left = run_left + cluster.offset.0;
                        let right = left + cluster.advance.0;
                        let start = left.max(min_x);
                        let end = right.min(max_x);
                        // A cluster cropped to zero is not a shaped zero-width hard break.
                        if start > end || (start == end && left < right) {
                            continue;
                        }
                        if band_bounds(frame, fragment, clip, start, end).is_none()
                            || (!rounded_clips.is_empty()
                                && !rounded_clips
                                    .iter()
                                    .all(|clip| clip.admits(local_band(fragment, start, end))))
                        {
                            continue;
                        }
                        clusters.push(Cluster {
                            span,
                            left: start,
                            right: end,
                            rtl: run.is_rtl(),
                        });
                    }
                });
                if clusters.is_empty() {
                    continue;
                }
                clusters.sort_unstable_by(|a, b| a.left.total_cmp(&b.left));
                // Several drawn clusters can have the very same source grapheme (fallback emoji,
                // expanded tabs or text-transform). Hit their combined advance as one caret unit.
                clusters.dedup_by(|next, prev| {
                    if prev.span == next.span
                        && prev.rtl == next.rtl
                        && next.left <= prev.right.next_up()
                    {
                        prev.right = prev.right.max(next.right);
                        true
                    } else {
                        false
                    }
                });
                let right = clusters
                    .iter()
                    .map(|cluster| cluster.right)
                    .fold(f32::NEG_INFINITY, f32::max);
                if let Some(bounds) = band_bounds(frame, fragment, clip, clusters[0].left, right) {
                    let span = clusters
                        .iter()
                        .map(|cluster| cluster.span)
                        .reduce(|a, b| Span {
                            start: a.start.min(b.start),
                            end: a.end.max(b.end),
                        })
                        .unwrap_or(clusters[0].span);
                    index.line_by_fragment.insert(key, index.lines.len());
                    index.lines.push(Line {
                        fragment: key,
                        clip,
                        bounds,
                        span,
                        clusters,
                    });
                }
            }
        }
        index
    }

    fn endpoint(
        &self,
        frame: &Frame,
        container: NodeKey,
        scope: &Range<usize>,
        point: DevicePoint,
        endpoint: Endpoint,
    ) -> Option<Position> {
        let hits = frame
            .hit
            .hit(point, &frame.scene.clips, &frame.scene.spatial);
        let target = hits.iter().find_map(|&key| {
            let fragment = frame.layout.fragment(key)?;
            if matches!(fragment.kind, FragmentKind::Scrollbar { .. })
                && frame.layout.scrollbar_mode(fragment.box_) == zgui_layout::ScrollbarMode::Overlay
            {
                return None;
            }
            element_of(&frame.layout, key)
        })?;
        let inside = frame.ancestors(target, |key| key == container);
        if !inside && !frame.ancestors(container, |key| key == target) {
            return None;
        }
        let store = frame.document.store();
        for key in &hits {
            let Some(line) = self
                .line_by_fragment
                .get(key)
                .map(|&line| &self.lines[line])
            else {
                continue;
            };
            let fragment = frame.layout.fragment(*key)?;
            let Some(local) = into_local(point, fragment.transform, &frame.scene.spatial) else {
                continue;
            };
            for cluster in &line.clusters {
                if !cluster.in_scope(scope) || local.x.0 < cluster.left || local.x.0 > cluster.right
                {
                    continue;
                }
                let in_target = self.runs[cluster.span.start.run..=cluster.span.end.run]
                    .iter()
                    .any(|run| {
                        let node = store.key_of(run.node);
                        frame.ancestors(node, |key| key == target)
                    });
                if in_target {
                    return Some(cluster.caret(local.x.0));
                }
            }
        }
        if !inside || matches!(endpoint, Endpoint::Anchor) || !focus_target(frame, target) {
            return None;
        }

        // There was no direct text hit. This is a focus in the container's padding or a gap
        // between its visible runs. Compare their real placed geometry, not the containing boxes.
        let mut best: Option<(f64, Position)> = None;
        for line in &self.lines {
            if line.span.end.run < scope.start || line.span.start.run >= scope.end {
                continue;
            }
            if best.is_some_and(|(distance, _)| distance_to(line.bounds, point) >= distance) {
                continue;
            }
            let Some(fragment) = frame.layout.fragment(line.fragment) else {
                continue;
            };
            let Some(local) = into_local(point, fragment.transform, &frame.scene.spatial) else {
                continue;
            };
            for cluster in line
                .clusters
                .iter()
                .filter(|cluster| cluster.in_scope(scope))
            {
                let Some(bounds) =
                    band_bounds(frame, fragment, line.clip, cluster.left, cluster.right)
                else {
                    continue;
                };
                let distance = distance_to(bounds, point);
                if best.is_none_or(|(previous, _)| distance < previous) {
                    best = Some((distance, cluster.caret(local.x.0)));
                }
            }
        }
        best.map(|(_, position)| position)
    }
}

fn excluded(frame: &Frame, node: NodeIndex) -> bool {
    let store = frame.document.store();
    let core = store.core(node);
    let dom = frame.document.node(node);
    core.ui_state().contains(zgui_vocab::UiState::INERT)
        || frame.secure_branch(store.key_of(node))
        || matches!(core.local_name().as_str(), "field" | "editor")
        || dom.attr("hidden").is_some()
        || dom
            .attr("type")
            .is_some_and(|value| value.eq_ignore_ascii_case("password"))
        || dom.attr("role").is_some_and(|value| {
            value.eq_ignore_ascii_case("passwordInput")
                || value.eq_ignore_ascii_case("password-input")
        })
}

fn focus_target(frame: &Frame, target: NodeKey) -> bool {
    let store = frame.document.store();
    let mut selectable = None;
    let mut visible = None;
    let excluded = frame.ancestors(target, |key| {
        let Some(node) = store.index_of(key) else {
            return true;
        };
        if !store.core(node).kind().is_element() {
            return false;
        }
        if excluded(frame, node) {
            return true;
        }
        if let Some(style) = frame.document.node(node).primary_style() {
            if invisible(&style) {
                return true;
            }
            visible.get_or_insert(style.get_inherited_box().visibility == VisibilityValue::Visible);
            let user_select = style.get_ui().user_select;
            if user_select != UserSelectValue::Auto {
                selectable.get_or_insert(user_select != UserSelectValue::None);
            }
        }
        false
    });
    !excluded && visible.unwrap_or(true) && selectable.unwrap_or(true)
}

fn invisible(style: &ComputedStyle) -> bool {
    let effects = style.get_effects();
    effects.opacity <= INVISIBLE_OPACITY
        || effects
            .filter
            .0
            .iter()
            .any(|filter| matches!(filter, FilterValue::Opacity(amount) if amount.0 <= 0.0))
}

fn text_context(frame: &Frame, node: NodeKey) -> Option<BoxKey> {
    for &source in frame.layout.boxes_of(node) {
        let Some(source_box) = frame.layout.get(source) else {
            continue;
        };
        if source_box.kind != BoxKind::TextRun || source_box.pseudo.is_some() {
            continue;
        }
        let mut parent = source_box.parent;
        while let Some(key) = parent {
            if frame.layout.inline_resolution(key).is_some() {
                return Some(key);
            }
            parent = frame.layout.get(key).and_then(|node| node.parent);
        }
    }
    None
}

/// Maps the whole cluster, not a boundary which could legally snap into the next run. If any
/// part belongs to an excluded source (a control, hidden text, generated content, etc.), it must
/// not contribute either copied text or a highlight through a neighboring public run.
fn source_span(
    map: &TextMap,
    sources: &[Option<usize>],
    boundaries: &[(usize, Vec<usize>)],
    bytes: &Range<usize>,
) -> Option<Span> {
    let segments = map.segments();
    let first = segments.partition_point(|segment| segment.generated.end <= bytes.start);
    let mut span: Option<Span> = None;
    let mut covered = bytes.start;
    for segment in &segments[first..] {
        if segment.generated.start >= bytes.end {
            break;
        }
        if segment.generated.start > covered {
            return None;
        }
        covered = bytes.end.min(segment.generated.end);
        let run = sources.get(segment.run).copied().flatten()?;
        let start = segment.offset + bytes.start.saturating_sub(segment.generated.start);
        let end = segment.offset + (covered - segment.generated.start);
        let (len, ends) = &boundaries[run];
        let (start, end) = if ends.is_empty() {
            (start.min(*len), end.min(*len))
        } else {
            let first = ends
                .partition_point(|&edge| edge <= start)
                .saturating_sub(1);
            let last = ends.partition_point(|&edge| edge < end);
            (ends[first], ends[last.min(ends.len() - 1)])
        };
        let start = Position { run, byte: start };
        let end = Position { run, byte: end };
        span = Some(span.map_or(Span { start, end }, |span| Span {
            start: start.min(span.start),
            end: end.max(span.end),
        }));
    }
    span.filter(|span| covered == bytes.end && span.start < span.end)
}

struct RoundedClip {
    rect: DeviceRect,
    radii: Corners<Vec2<DevicePx>>,
    exponent: f32,
    from_line: Option<Matrix4>,
}

impl RoundedClip {
    fn admits(&self, band: DeviceRect) -> bool {
        let band = self
            .from_line
            .map_or(band, |matrix| transformed_bounds(&matrix, band));
        let left = band.left().0.max(self.rect.left().0);
        let right = band.right().0.min(self.rect.right().0);
        let top = band.top().0.max(self.rect.top().0);
        let bottom = band.bottom().0.min(self.rect.bottom().0);
        if right < left || bottom <= top {
            return false;
        }

        // In each quadrant, the overlap corner nearest the centre of the curve maximizes
        // coverage. If even it lies outside the curve, the whole band is clipped there.
        let cuts = |radius: Vec2<DevicePx>, x_from_edge: f32, y_from_edge: f32| {
            if radius.x.0 <= x_from_edge || radius.y.0 <= y_from_edge {
                return false;
            }
            let x = 1.0 - x_from_edge / radius.x.0;
            let y = 1.0 - y_from_edge / radius.y.0;
            x.powf(self.exponent) + y.powf(self.exponent) >= 1.0
        };
        let from_left = right - self.rect.left().0;
        let from_right = self.rect.right().0 - left;
        let from_top = bottom - self.rect.top().0;
        let from_bottom = self.rect.bottom().0 - top;
        !(cuts(self.radii.top_left, from_left, from_top)
            || cuts(self.radii.top_right, from_right, from_top)
            || cuts(self.radii.bottom_right, from_right, from_bottom)
            || cuts(self.radii.bottom_left, from_left, from_bottom))
    }
}

fn collect_rounded_clips(frame: &Frame, fragment: &Fragment, output: &mut Vec<RoundedClip>) {
    let mut cursor = fragment.clip;
    while let Some(ClipNode::Link { link, parent, .. }) = frame.scene.clips.get(cursor) {
        cursor = *parent;
        let ClipLink::RoundedRect {
            rect,
            radii,
            shape,
            space,
        } = *link
        else {
            continue;
        };
        if !link.is_rounded() {
            continue;
        }
        let from_line = if fragment.transform == Some(space) {
            None
        } else {
            let target = frame
                .placements
                .get(space)
                .copied()
                .unwrap_or(Matrix4::IDENTITY);
            let Some(inverse) = target.invert() else {
                continue;
            };
            let source = fragment.transform.and_then(|id| frame.placements.get(id));
            Some(source.map_or(inverse, |matrix| matrix.then(&inverse)))
        };
        output.push(RoundedClip {
            rect,
            radii,
            exponent: shape.get(),
            from_line,
        });
    }
}

fn local_band(fragment: &Fragment, left: f32, right: f32) -> DeviceRect {
    GeomRect::new(
        Point::new(DevicePx(left), fragment.border_box.origin.y),
        Size::new(DevicePx(right - left), fragment.border_box.size.height),
    )
}

fn band_bounds(
    frame: &Frame,
    fragment: &Fragment,
    clip: DeviceRect,
    left: f32,
    right: f32,
) -> Option<DeviceRect> {
    let placed = onto_device(
        local_band(fragment, left, right),
        fragment.transform,
        &frame.placements,
    );
    if left == right {
        // Keep a shaped hard break as source text, even though it has no highlight width.
        let height = placed.bottom().0.min(clip.bottom().0) - placed.top().0.max(clip.top().0);
        return (height > 0.0 && placed.left() >= clip.left() && placed.right() <= clip.right())
            .then_some(placed);
    }
    placed.intersection(clip)
}

fn distance_to(rect: DeviceRect, point: DevicePoint) -> f64 {
    let dx = f64::from(
        (rect.left().0 - point.x.0)
            .max(point.x.0 - rect.right().0)
            .max(0.0),
    );
    let dy = f64::from(
        (rect.top().0 - point.y.0)
            .max(point.y.0 - rect.bottom().0)
            .max(0.0),
    );
    dx * dx + dy * dy
}
