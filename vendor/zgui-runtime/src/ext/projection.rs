//! A window's layout is always the destination. Only fragments see the presentation.
//!
//! Each pass samples the last *presented* tracks, never the preceding observation pass or
//! a buffer waiting for the compositor. Coordinates are CSS pixels relative to the nearest
//! participant. Scroll, sticky placement and author transforms remain spatial-tree work.

use std::rc::Rc;

use rustc_hash::FxHashMap;
use zgui_bits::Dirty;
use zgui_dom::{Document, NodeKey, side::BoxKey};
use zgui_geom::{Corners, DevicePx, Vec2};
use zgui_layout::{LayoutStore, projection::Frame};
use zgui_paint::projection::{ContentFrame, Slot};
use zgui_render::{FrameOutcome, SkipReason};
use zgui_vocab::projection::{Effect, Mode, Projection, Spring};

use super::Window;

#[derive(Clone, Copy, Default)]
struct Axis {
    value: f64,
    velocity: f64,
    goal: f64,
    retargeted: bool,
}

impl Axis {
    fn at(goal: f64) -> Self {
        Self {
            value: goal,
            velocity: 0.0,
            goal,
            retargeted: false,
        }
    }

    fn moving(self) -> bool {
        self.value != self.goal || self.velocity != 0.0
    }

    fn sample(mut self, goal: f64, spring: &Spring, dt: f64) -> Self {
        // Retarget at the visible sample, without integrating time spent at the old destination.
        let changed = self.goal != goal;
        // Consecutive intrinsic measurements can move the destination on every tick.
        // Only the first interruption holds position; a moving goal must not stall the spring.
        let advance = !changed || self.retargeted;
        self.retargeted = changed;
        self.goal = goal;
        if !self.moving() {
            return Self::at(goal);
        }
        if advance && dt > 0.0 {
            // Same implicit midpoint step as createSpring. Subdivide missed refreshes instead
            // of making a virtual-clock jump depend on how many layout passes were delivered.
            let steps = (dt * 60.0).ceil().clamp(1.0, 120.0);
            let step = dt.min(2.0) / steps;
            let half = step * 0.5;
            let k = spring.stiffness / spring.mass;
            let divisor = 1.0 + half * (spring.damping / spring.mass + half * k);
            for _ in 0..steps as u32 {
                let mid = (self.velocity + half * k * (goal - self.value)) / divisor;
                self.value += step * mid;
                self.velocity = 2.0 * mid - self.velocity;
            }
        }
        if !self.value.is_finite()
            || !self.velocity.is_finite()
            || ((self.value - goal).abs() <= spring.precision
                && self.velocity.abs() <= spring.velocity_precision)
        {
            Self::at(goal)
        } else {
            self
        }
    }
}

// Origin, size and the two radii at each corner, in clockwise order.
const CHANNELS: usize = 12;

struct Target {
    node: NodeKey,
    key: BoxKey,
    parent: Option<NodeKey>,
    depth: usize,
    absolute: [f64; CHANNELS],
    predecessor: Option<NodeKey>,
}

impl Target {
    fn read(
        layout: &LayoutStore,
        nodes: &FxHashMap<NodeKey, Rc<Projection>>,
        node: NodeKey,
        scale: f32,
    ) -> Option<Self> {
        let key = *layout.boxes_of(node).first()?;
        let mut rect = layout.projection_target(key)?;
        let mut depth = 0;
        let mut parent = None;
        let mut current = layout.get(key)?.parent;
        while let Some(above) = current {
            let ancestor = layout.get(above)?;
            if parent.is_none()
                && let Some(source) = ancestor.source
                && nodes.contains_key(&source)
                && layout.boxes_of(source).first() == Some(&above)
            {
                parent = Some(source);
            }
            let offset = layout.projection_target(above)?.origin;
            rect.origin.x.0 += offset.x.0;
            rect.origin.y.0 += offset.y.0;
            current = ancestor.parent;
            depth += 1;
        }
        // Use the same absolute-edge rounding as fragment placement. Rounding the width
        // independently creates one-pixel seams between siblings at fractional scales.
        let x = rect.origin.x.0.round();
        let y = rect.origin.y.0.round();
        rect.size.width.0 = rect.right().0.round() - x;
        rect.size.height.0 = rect.bottom().0.round() - y;
        let r = zgui_layout::fragment::clip::radii(&layout.get(key)?.style, rect, scale);
        let absolute = [
            x,
            y,
            rect.size.width.0,
            rect.size.height.0,
            r.top_left.x.0,
            r.top_left.y.0,
            r.top_right.x.0,
            r.top_right.y.0,
            r.bottom_right.x.0,
            r.bottom_right.y.0,
            r.bottom_left.x.0,
            r.bottom_left.y.0,
        ]
        .map(|v| f64::from(v) / f64::from(scale));
        Some(Self {
            node,
            key,
            parent,
            depth,
            absolute,
            predecessor: None,
        })
    }
}

struct Track {
    config: Rc<Projection>,
    parent: Option<NodeKey>,
    axes: [Axis; CHANNELS],
    // Reparenting changes the local basis. Carry world position and velocity into the new one.
    world: [Axis; 2],
    started: Option<f64>,
    in_replacement: bool,
    matched: bool,
    descendant_slide: (f32, f32),
}

impl Track {
    fn sample(
        target: &Target,
        config: &Rc<Projection>,
        old: Option<&Self>,
        parent: Option<&Self>,
        dt: f64,
    ) -> Self {
        let basis = parent.map_or([Axis::default(); 2], |p| p.world);
        let axes = std::array::from_fn(|i| {
            let mut goal = target.absolute[i];
            let enabled = if i < 2 {
                goal -= basis[i].goal;
                matches!(config.mode, Mode::Position | Mode::Both)
            } else {
                matches!(config.mode, Mode::Size | Mode::Both)
            };
            let Some(previous) = old.filter(|_| enabled && !config.reduced_motion) else {
                return Axis::at(goal);
            };
            let mut start = previous.axes[i];
            if i < 2 && previous.parent != target.parent {
                start.value = previous.world[i].value - basis[i].value;
                start.velocity = previous.world[i].velocity - basis[i].velocity;
                start.goal = start.value;
            }
            let mut axis = start.sample(goal, &config.spring, dt);
            if i >= 2 {
                axis.value = axis.value.max(0.0);
            }
            axis
        });
        let world = std::array::from_fn(|i| Axis {
            value: axes[i].value + basis[i].value,
            velocity: axes[i].velocity + basis[i].velocity,
            goal: target.absolute[i],
            retargeted: axes[i].retargeted,
        });
        Self {
            config: Rc::clone(config),
            parent: target.parent,
            axes,
            world,
            started: None,
            in_replacement: parent.is_some_and(|p| p.in_replacement),
            matched: false,
            descendant_slide: parent.map_or((0.0, 0.0), |p| p.descendant_slide),
        }
    }

    fn frame(&self, scale: f32, clip: bool) -> Frame {
        let a = &self.axes;
        let delta = |i: usize| (a[i].value - a[i].goal) as f32 * scale;
        let value = |i: usize| a[i].value as f32 * scale;
        let radius = |i| Vec2::new(DevicePx(value(i)), DevicePx(value(i + 1)));
        let resizing = a[2..].iter().any(|axis| axis.moving());
        Frame {
            dx: delta(0),
            dy: delta(1),
            live_shared: self.matched,
            suppress_hit: false,
            size: (resizing || clip).then(|| (value(2), value(3))),
            radii: resizing.then(|| Corners {
                top_left: radius(4),
                top_right: radius(6),
                bottom_right: radius(8),
                bottom_left: radius(10),
            }),
        }
    }

    fn content(
        &mut self,
        node: NodeKey,
        old: Option<&Self>,
        now: f64,
        scale: f32,
        retain: bool,
    ) -> Option<(Slot, (f32, f32))> {
        let t = self.config.transition?;
        let retain = retain
            && !self.config.reduced_motion
            && t.effect != Effect::Instant
            && t.duration_ms > 0.0;
        if retain
            && let Some(before) = old
            && let Some(previous) = before.config.transition
        {
            self.started = if previous.revision != t.revision {
                Some(now)
            } else {
                before.started
            };
        }
        let p = self.started.map_or(1.0, |start| {
            ((now - start) * 1000.0 / t.duration_ms).clamp(0.0, 1.0) as f32
        });
        if p >= 1.0 {
            self.started = None;
        }
        let (opacity, exit_opacity) = if t.effect == Effect::FadeThrough {
            ((2.0 * p - 1.0).max(0.0), (1.0 - 2.0 * p).max(0.0))
        } else {
            (p, 1.0 - p)
        };
        let (dx, dy) = if t.effect == Effect::Slide {
            (t.dx * scale, t.dy * scale)
        } else {
            (0.0, 0.0)
        };
        let slot = Slot {
            node,
            revision: t.revision,
            opacity,
            exit_opacity,
            exit_dx: -p * dx,
            exit_dy: -p * dy,
            retain,
        };
        Some((slot, ((1.0 - p) * dx, (1.0 - p) * dy)))
    }
}

type Frames = FxHashMap<BoxKey, (NodeKey, Frame)>;

#[derive(Default)]
struct Sample {
    tracks: FxHashMap<NodeKey, Track>,
    frames: Frames,
    now: f64,
    moving: bool,
    sizing: bool,
    replacing: bool,
}

impl Sample {
    fn clear(&mut self) {
        self.tracks.clear();
        self.frames.clear();
        self.moving = false;
        self.sizing = false;
        self.replacing = false;
    }
}

#[derive(Default)]
pub(super) struct State {
    revision: u64,
    pub(super) restyled: bool,
    nodes: FxHashMap<NodeKey, Rc<Projection>>,
    targets: Vec<Target>,
    visible: Sample,
    candidate: Sample,
    installed: Vec<(BoxKey, NodeKey)>,
    pub(super) content: ContentFrame,
    pending: bool,
    pub(super) held: bool,
    retry: bool,
    pub(super) painting: bool,
}

impl State {
    pub(super) fn active(&self) -> bool {
        !self.held && (self.visible.moving || self.visible.replacing)
    }

    pub(super) fn registered(&self) -> bool {
        !self.nodes.is_empty()
    }

    pub(super) fn participates(&self, node: NodeKey) -> bool {
        self.nodes.contains_key(&node)
    }

    pub(super) fn has_size_motion(&self) -> bool {
        if self.pending {
            self.candidate.sizing
        } else {
            self.visible.sizing
        }
    }

    pub(super) fn sizing_boxes(&self) -> impl Iterator<Item = BoxKey> + '_ {
        let sample = if self.pending {
            &self.candidate
        } else {
            &self.visible
        };
        sample
            .frames
            .iter()
            .filter_map(|(&key, (_, frame))| frame.size.map(|_| key))
    }

    pub(super) fn content_changes(&self) -> bool {
        self.visible.replacing || self.candidate.replacing
    }

    fn resolve(&mut self, layout: &LayoutStore, scale: f32) {
        self.targets.clear();
        self.targets.extend(
            self.nodes
                .keys()
                .filter_map(|&node| Target::read(layout, &self.nodes, node, scale)),
        );
        self.targets.sort_unstable_by_key(|t| t.depth);
        // Require a bijection, not whichever duplicate happened to be visited last.
        let mut old = FxHashMap::default();
        let mut new = FxHashMap::default();
        for (&node, track) in &self.visible.tracks {
            if let Some(id) = identity(&track.config) {
                old.entry(id)
                    .and_modify(|n| *n = None)
                    .or_insert(Some(node));
            }
        }
        for target in &self.targets {
            if let Some(id) = identity(&self.nodes[&target.node]) {
                new.entry(id)
                    .and_modify(|n| *n = None)
                    .or_insert(Some(target.node));
            }
        }
        self.content.candidates.clear();
        for target in &mut self.targets {
            let Some(id) = identity(&self.nodes[&target.node]) else {
                continue;
            };
            if new[&id].is_none() {
                continue;
            }
            self.content.candidates.push(target.node);
            if let Some(&Some(previous)) = old.get(&id)
                && !self.nodes.contains_key(&previous)
                && !self.visible.tracks.contains_key(&target.node)
            {
                target.predecessor = Some(previous);
            }
        }
    }

    fn sample(&mut self, layout: &LayoutStore, now: f64, scale: f32, retain: bool) {
        let next = &mut self.candidate;
        next.clear();
        next.now = now;
        self.pending = true;
        self.content.slots.clear();
        self.content.shared.clear();
        self.content.departing.clear();
        for target in &self.targets {
            let node = target.node;
            let config = &self.nodes[&node];
            let old = self
                .visible
                .tracks
                .get(&node)
                .filter(|old| old.config.identity == config.identity)
                .or_else(|| self.visible.tracks.get(&target.predecessor?));
            let parent = target.parent.and_then(|parent| next.tracks.get(&parent));
            let mut track = Track::sample(
                target,
                config,
                old,
                parent,
                (now - self.visible.now).max(0.0),
            );
            next.moving |= track.axes.iter().any(|a| a.moving());
            next.sizing |= track.axes[2..4].iter().any(|a| a.moving());
            // A candidate isn't a match. Both the old snapshot and the incoming page must
            // keep singletons, including views whose layoutId changed across replacement.
            if let Some(previous) = target.predecessor
                && !self.visible.tracks.contains_key(&node)
            {
                self.content.departing.push(previous);
                track.matched = true;
            } else if track.in_replacement
                && let Some(before) = old
            {
                track.matched = before.matched && identity(&before.config) == identity(config);
            }
            // Cancel the inherited slide once, at the same boundary as the opacity exemption.
            let cancel = if track.matched {
                self.content.shared.push(node);
                std::mem::take(&mut track.descendant_slide)
            } else {
                (0.0, 0.0)
            };
            let mut suppress_hit = false;
            if let Some((slot, (dx, dy))) = track.content(node, old, now, scale, retain) {
                suppress_hit = slot.opacity <= zgui_paint::emit::group::INVISIBLE_OPACITY;
                track.in_replacement |= track.started.is_some();
                self.content.slots.push(slot);
                next.replacing |= track.started.is_some();
                if dx != 0.0 || dy != 0.0 {
                    track.descendant_slide.0 += dx;
                    track.descendant_slide.1 += dy;
                    for &child in &layout.node(target.key).children {
                        let owner = layout.node(child).source.unwrap_or(node);
                        let entry = next
                            .frames
                            .entry(child)
                            .or_insert((owner, Frame::default()));
                        entry.1.dx += dx;
                        entry.1.dy += dy;
                    }
                }
            }
            let mut frame = track.frame(scale, track.started.is_some());
            frame.suppress_hit = suppress_hit;
            frame.dx -= cancel.0;
            frame.dy -= cancel.1;
            if let Some((_, shift)) = next.frames.get(&target.key) {
                frame.dx += shift.dx;
                frame.dy += shift.dy;
            }
            if frame != Frame::default() {
                next.frames.insert(target.key, (node, frame));
            }
            next.tracks.insert(node, track);
        }
    }

    fn install(&mut self, layout: &mut LayoutStore, document: &mut Document) -> bool {
        let frames = &self.candidate.frames;
        let mut changed = false;
        for (key, owner) in self.installed.drain(..) {
            if !frames.contains_key(&key) && layout.get(key).is_some() {
                changed |= write(layout, document, key, owner, None);
            }
        }
        for (&key, &(node, frame)) in frames {
            if layout.get(key).is_some() {
                changed |= write(layout, document, key, node, Some(frame));
                self.installed.push((key, node));
            }
        }
        changed
    }
}

fn identity(config: &Projection) -> Option<(u64, &str)> {
    (config.group != 0).then_some((config.group, config.shared.as_deref()?))
}

fn write(
    layout: &mut LayoutStore,
    document: &mut Document,
    key: BoxKey,
    node: NodeKey,
    frame: Option<Frame>,
) -> bool {
    if layout.projection(key) == frame {
        return false;
    }
    layout.set_projection(key, frame);
    if let Some(index) = document.store().index_of(node) {
        zgui_dom::dirty::propagate::mark(
            document.store_mut(),
            index,
            Dirty::REFRAGMENT | Dirty::REHIT | Dirty::REPAINT,
        );
    }
    true
}

impl Window {
    pub(super) fn project_layout(&mut self, relaid_out: bool) {
        let state = &mut self.projection;
        let revision = self.dom.projection_revision();
        let changed = state.revision != revision;
        if changed {
            state.revision = revision;
            state.nodes.clear();
            state.nodes.extend(
                self.dom
                    .projections()
                    .into_iter()
                    .map(|(key, config)| (key, Rc::new(config))),
            );
        } else if !state.registered() && !state.retry && !state.pending {
            return;
        }
        let refresh = changed || relaid_out || state.retry || state.restyled;
        if !refresh && !state.pending && !state.active() {
            return;
        }
        state.restyled = false;
        let mut layout = self.layout.borrow_mut();
        let now = self
            .painted_at
            .map_or(0.0, |at| at.since_origin().as_secs_f64());
        if refresh {
            state.resolve(&layout, self.scale);
        }
        let retain = !self.lock_backdrop && !self.editors.has_secure_content();
        state.sample(&layout, now, self.scale, retain);
        state.install(&mut layout, &mut self.document.borrow_mut());
    }

    pub(super) fn damage_content(&mut self) {
        if !self.projection.content_changes() {
            return;
        }
        let layout = self.layout.borrow();
        let placements = self.host.placements();
        for slot in &self.projection.content.slots {
            if let Some(bounds) = zgui_layout::fragment::transform::placed::placed_union(
                &layout,
                layout.fragments_of(slot.node),
                &placements,
            ) {
                self.damage
                    .absorb(zgui_layout::fragment::diff::pixels(bounds));
            }
        }
    }

    pub(super) fn finish_projection(&mut self, outcome: FrameOutcome, bootstrap: bool) {
        let state = &mut self.projection;
        if !state.pending && !state.painting {
            return;
        }
        let was_held = state.held;
        state.held = !bootstrap && matches!(outcome, FrameOutcome::Skipped(SkipReason::Held));
        let presented = !bootstrap
            && matches!(
                outcome,
                FrameOutcome::Presented(_) | FrameOutcome::Skipped(SkipReason::Undamaged)
            );
        if state.painting && !state.held {
            self.painter.finish_content_frame(
                presented,
                &mut self.scene,
                &self.content.tile_owner(),
            );
            if was_held {
                // The normal post-paint sweep ran while the deferred buffer still held its tiles.
                self.images.sweep_retired_tiles(&mut self.content);
            }
            state.painting = false;
        }
        if !state.pending {
            return;
        }
        // While a buffer waits, queries, input and accessibility must still use the previous
        // frame. Recompose only the projected fragments; never remeasure the document here.
        let restore = if !presented {
            // Previous *deltas* would be wrong if this draw also changed layout. Project
            // previous values onto the new tree at zero elapsed time instead.
            let submitted = std::mem::take(&mut state.candidate);
            let content = std::mem::take(&mut state.content);
            let mut layout = self.layout.borrow_mut();
            let retain = !self.lock_backdrop && !self.editors.has_secure_content();
            state.sample(&layout, state.visible.now, self.scale, retain);
            let changed = state.install(&mut layout, &mut self.document.borrow_mut());
            state.candidate = submitted;
            state.content = content;
            changed
        } else {
            was_held
                && state.install(
                    &mut self.layout.borrow_mut(),
                    &mut self.document.borrow_mut(),
                )
        };
        state.retry = !presented;
        if !state.held {
            if presented {
                std::mem::swap(&mut state.visible, &mut state.candidate);
            }
            state.candidate.clear();
            state.pending = false;
        }
        if restore {
            self.rebuild_projected_fragments();
        }
    }
}
