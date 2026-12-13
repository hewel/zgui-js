//! Paint-only presentation for keyed content in a stable layout slot.

use std::ops::Range;

use rustc_hash::{FxHashMap, FxHashSet};
use zgui_atlas::AtlasKey;
use zgui_bits::DamageSet;
use zgui_dom::{NodeKey, side::BoxKey};
use zgui_geom::{Device, DevicePx, Point, Rect, Size};
use zgui_layout::fragment::diff::pixels;
use zgui_layout::{Fragment, LayoutStore};
use zgui_scene::{GroupBoundary, Scene};

use crate::emit::group::{self, INVISIBLE_OPACITY};
use crate::walk::replay::hold::ResourceOwner;

use super::frozen_paint::{CaptureRange, FrozenPaint, ReplaySpaces, TaggedRange};

/// Keep interrupted presentations flat and bounded; discard the faintest layer only at capacity.
const MAX_EXIT_LAYERS: usize = 8;

/// Content presentation for this window's candidate frame.
#[derive(Debug, Default)]
pub struct ContentFrame {
    /// Registered slots, including stationary ones eligible to supply the next exit.
    pub slots: Vec<Slot>,
    /// Positively matched live roots, excluded from their incoming page's fade.
    pub shared: Vec<NodeKey>,
    /// Potential shared roots in live paint, tagged so a later match can omit their old ink.
    pub candidates: Vec<NodeKey>,
    /// Old roots with a match in this candidate. Omission survives only an accepted presentation.
    pub departing: Vec<NodeKey>,
}

/// One stable transition wrapper's content presentation.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
    /// The stable wrapper node. Its own decorations are not part of its content transition.
    pub node: NodeKey,
    /// Monotonic identity of the live child presentation.
    pub revision: u64,
    /// Incoming content opacity.
    pub opacity: f32,
    /// Outgoing content opacity.
    pub exit_opacity: f32,
    /// Horizontal exit displacement from the wrapper's origin, in device pixels.
    pub exit_dx: f32,
    /// Vertical exit displacement from the wrapper's origin, in device pixels.
    pub exit_dy: f32,
    /// Whether this slot may hold paint. Secure ink must never be retained here.
    pub retain: bool,
}

fn shell(store: &LayoutStore, key: BoxKey) -> Option<&Fragment> {
    store
        .fragments_of_box(key)
        .first()
        .and_then(|frag| store.fragment(*frag))
}

fn bounds(fragment: &Fragment, scene: &Scene) -> Rect<DevicePx, Device> {
    let ink = fragment.on_device_in(fragment.subtree_ink, &scene.spatial);
    ink.union(zgui_geom::transformed_bounds(
        &scene
            .spatial
            .resolve(crate::lower::transform::of(fragment))
            .unwrap_or(zgui_geom::Matrix4::IDENTITY),
        fragment.border_box,
    ))
}

/// Expands partial damage that reaches eligible content to the whole slot.
///
/// Capturing a scissored repaint would forget the old ink outside the scissor. Call before
/// emission, alternating with other damage expansion passes until neither expands damage.
/// Returns whether anything was absorbed.
pub fn expand_content_damage(
    frame: &ContentFrame,
    store: &LayoutStore,
    scene: &Scene,
    damage: &mut DamageSet,
    viewport: Size<i32, Device>,
) -> bool {
    if damage.is_full() || damage.rects().is_empty() {
        return false;
    }
    let surface = Rect::new(Point::new(0, 0), viewport);
    let mut expanded = false;
    for slot in frame.slots.iter().filter(|slot| slot.retain) {
        let Some(fragment) = store
            .boxes_of(slot.node)
            .first()
            .and_then(|&key| shell(store, key))
        else {
            continue;
        };
        let Some(rect) = pixels(bounds(fragment, scene)).intersection(surface) else {
            continue;
        };
        if damage.intersects(rect) && !damage.rects().iter().any(|r| r.contains_rect(rect)) {
            let before = damage.area();
            damage.absorb_whole(rect);
            expanded |= damage.is_full() || damage.area() != before;
            if damage.is_full() {
                break;
            }
        }
    }
    expanded
}

#[derive(Debug)]
struct Snapshot {
    paint: FrozenPaint,
    tiles: FxHashSet<AtlasKey>,
    opacity: f32,
}

impl Snapshot {
    fn release(self, scene: &mut Scene, owner: &dyn ResourceOwner) {
        self.paint.release(scene);
        for key in self.tiles {
            owner.release(key);
        }
    }
}

#[derive(Debug)]
struct Presented {
    revision: u64,
    live: Option<Snapshot>,
    exit: Vec<ExitLayer>,
    motion: ExitMotion,
    animated: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct ExitMotion {
    opacity: f32,
    dx: f32,
    dy: f32,
}

impl ExitMotion {
    fn of(slot: Slot) -> Self {
        Self {
            opacity: slot.exit_opacity,
            dx: slot.exit_dx,
            dy: slot.exit_dy,
        }
    }
}

#[derive(Debug)]
struct ExitLayer {
    snapshot: Snapshot,
    dx: f32,
    dy: f32,
    // Composites all layers through this one as a unit. Distributing this multiplier to
    // individual layers instead changes pixels where two retiring views overlap.
    prefix_opacity: f32,
}

#[derive(Clone, Copy)]
struct Carried {
    index: usize,
    opacity: f32,
}

struct Carry {
    exit: smallvec::SmallVec<[Carried; MAX_EXIT_LAYERS]>,
    live: bool,
}

#[derive(Clone, Copy)]
struct DrawLayer<'a> {
    snapshot: &'a Snapshot,
    dx: f32,
    dy: f32,
    prefix_opacity: f32,
}

impl Presented {
    fn visible(&self) -> bool {
        self.live.is_some() || !self.exit.is_empty() && self.motion.opacity > INVISIBLE_OPACITY
    }

    fn carry(&self, departing: &[NodeKey]) -> Carry {
        let mut visible = self.motion.opacity;
        let mut exit: smallvec::SmallVec<[Carried; MAX_EXIT_LAYERS]> = self.exit.iter().enumerate()
            .rev().filter_map(|(index, layer)| {
                visible *= layer.prefix_opacity;
                (visible > INVISIBLE_OPACITY && layer.snapshot.paint.has_ink(departing))
                    .then_some(Carried { index, opacity: visible * layer.snapshot.opacity })
            })
            .collect();
        let mut live = self.live.as_ref().is_some_and(|snapshot| snapshot.paint.has_ink(departing));
        if let Some(current) = self.live.as_ref().filter(|_| live && exit.len() == MAX_EXIT_LAYERS)
            && let Some((position, faintest)) = exit.iter().enumerate()
                .min_by(|(_, a), (_, b)| a.opacity.total_cmp(&b.opacity))
        {
            if current.opacity >= faintest.opacity {
                exit.remove(position);
            } else {
                live = false;
            }
        }
        // The nearest remaining layer inherits any compositing boundary above it, even
        // when that boundary's original layer had no ordinary ink left to carry.
        let mut end = self.exit.len();
        for layer in &mut exit {
            layer.opacity = self.exit[layer.index..end].iter()
                .fold(1.0, |alpha, old| alpha * old.prefix_opacity);
            if end == self.exit.len() {
                layer.opacity *= self.motion.opacity;
            }
            end = layer.index;
        }
        exit.reverse();
        Carry { exit, live }
    }

    fn retarget(
        &mut self,
        revision: u64,
        departing: &[NodeKey],
        scene: &mut Scene,
        owner: &dyn ResourceOwner,
    ) {
        let carry = self.carry(departing);
        self.animated = self.visible();
        for index in (0..self.exit.len()).rev() {
            if let Some(carried) = carry.exit.iter().find(|layer| layer.index == index) {
                let layer = &mut self.exit[index];
                layer.dx += self.motion.dx;
                layer.dy += self.motion.dy;
                layer.prefix_opacity = carried.opacity;
                layer.snapshot.paint.exclude(departing);
            } else {
                self.exit.remove(index).snapshot.release(scene, owner);
            }
        }
        if let Some(mut snapshot) = self.live.take() {
            if carry.live {
                snapshot.paint.exclude(departing);
                self.exit.push(ExitLayer { snapshot, dx: 0.0, dy: 0.0, prefix_opacity: 1.0 });
            } else {
                snapshot.release(scene, owner);
            }
        }
        self.revision = revision;
    }

    fn release_exit(&mut self, scene: &mut Scene, owner: &dyn ResourceOwner) {
        for layer in self.exit.drain(..) {
            layer.snapshot.release(scene, owner);
        }
    }

    fn release(&mut self, scene: &mut Scene, owner: &dyn ResourceOwner) {
        if let Some(live) = self.live.take() {
            live.release(scene, owner);
        }
        self.release_exit(scene, owner);
    }
}

#[derive(Debug, Default)]
pub(crate) struct ContentState {
    staged: ContentFrame,
    presented: FxHashMap<NodeKey, Presented>,
    captured: FxHashMap<NodeKey, Option<Snapshot>>,
    spaces: ReplaySpaces,
}

impl ContentState {
    pub(crate) fn stage(
        &mut self,
        frame: &ContentFrame,
        scene: &mut Scene,
        owner: &dyn ResourceOwner,
    ) {
        debug_assert!(
            self.captured.is_empty(),
            "complete the previous paint before staging another"
        );
        if self.staged.slots.is_empty() && frame.slots.is_empty() && self.presented.is_empty() {
            return;
        }
        self.staged.slots.clone_from(&frame.slots);
        self.staged.shared.clone_from(&frame.shared);
        self.staged.candidates.clone_from(&frame.candidates);
        self.staged.departing.clone_from(&frame.departing);
        self.presented.retain(|key, state| {
            if frame
                .slots
                .iter()
                .any(|slot| slot.node == *key && slot.retain)
            {
                return true;
            }
            // Disposal and revoking permission do not wait for a successful present.
            state.release(scene, owner);
            false
        });
        self.spaces.begin();
        if frame.slots.is_empty() {
            self.spaces.trim(scene);
        }
    }

    pub(crate) fn finish(&mut self, presented: bool, scene: &mut Scene, owner: &dyn ResourceOwner) {
        if presented {
            for slot in &self.staged.slots {
                if !slot.retain {
                    continue;
                }
                let state = self.presented.entry(slot.node).or_insert(Presented {
                    revision: slot.revision,
                    live: None,
                    exit: Vec::new(),
                    motion: ExitMotion::default(),
                    animated: false,
                });
                if state.revision != slot.revision {
                    state.retarget(slot.revision, &self.staged.departing, scene, owner);
                }
                state.motion = ExitMotion::of(*slot);
                if slot.exit_opacity <= INVISIBLE_OPACITY {
                    state.release_exit(scene, owner);
                }
                if let Some(next) = self.captured.remove(&slot.node)
                    && let Some(previous) = std::mem::replace(&mut state.live, next)
                {
                    previous.release(scene, owner);
                }
            }
        }
        for (_, snapshot) in self.captured.drain() {
            if let Some(snapshot) = snapshot {
                snapshot.release(scene, owner);
            }
        }
        self.spaces.trim(scene);
    }

    pub(crate) fn clear(&mut self, scene: &mut Scene, owner: &dyn ResourceOwner) {
        for (_, mut state) in self.presented.drain() {
            state.release(scene, owner);
        }
        self.staged.slots.clear();
        self.staged.shared.clear();
        self.staged.candidates.clear();
        self.staged.departing.clear();
        self.spaces.begin();
        self.finish(false, scene, owner);
    }

    pub(crate) fn walk(
        &mut self,
        store: &LayoutStore,
        scene: &Scene,
        damage: &DamageSet,
    ) -> Option<Walk> {
        if self.staged.slots.is_empty() {
            return None;
        }
        let mut walk = Walk::default();
        let surface = Rect::new(Point::new(0, 0), scene.viewport());
        for slot in &self.staged.slots {
            let Some(&key) = store.boxes_of(slot.node).first() else {
                if slot.retain {
                    self.captured.insert(slot.node, None);
                }
                continue;
            };
            let baseline = self.presented.get(&slot.node);
            let mut slot = *slot;
            if !slot.retain
                || !baseline.is_some_and(|state| {
                    if state.revision == slot.revision {
                        state.animated
                    } else {
                        state.visible()
                    }
                })
            {
                slot.opacity = 1.0;
                slot.exit_opacity = 0.0;
            }
            walk.slots.insert(key, slot);
            let ink = shell(store, key).map(|fragment| bounds(fragment, scene));
            if slot.exit_opacity > INVISIBLE_OPACITY
                && let Some(rect) = ink
            {
                let mut current = Some(key);
                while let Some(key) = current {
                    walk.exits
                        .entry(key)
                        .and_modify(|old| *old = old.union(rect))
                        .or_insert(rect);
                    current = store.get(key).and_then(|node| node.parent);
                }
            }
            // Replace the accepted snapshot only if the whole visible slot is redrawn. A
            // fully covered slot the walk skipped (e.g. a hidden ancestor) now has no ink.
            if slot.retain
                && ink.is_none_or(|ink| {
                    pixels(ink).intersection(surface).is_none_or(|rect| {
                        damage.is_full()
                            || damage
                                .rects()
                                .iter()
                                .any(|damage| damage.contains_rect(rect))
                    })
                })
            {
                self.captured.insert(slot.node, None);
            }
        }
        for &node in self.staged.candidates.iter().chain(&self.staged.shared) {
            for &key in store.boxes_of(node) {
                walk.candidates.insert(key, node);
            }
        }
        for node in &self.staged.shared {
            for &key in store.boxes_of(*node) {
                walk.shared.insert(key);
                let mut parent = store.get(key).and_then(|node| node.parent);
                while let Some(key) = parent {
                    if !walk.shared_ancestors.insert(key) {
                        break;
                    }
                    parent = store.get(key).and_then(|node| node.parent);
                }
            }
        }
        Some(walk)
    }
}

#[derive(Debug)]
struct Capture {
    slot: Slot,
    start: usize,
    holes: Vec<Range<usize>>,
    tags: Vec<TaggedRange>,
    tiles: FxHashSet<AtlasKey>,
    complete: bool,
}

#[derive(Debug)]
struct Context {
    opacity: f32,
    own_alpha: f32,
    fade: Option<GroupBoundary>,
    contents: Option<GroupBoundary>,
    candidate: Option<(NodeKey, usize, usize)>,
}

/// Paint-walk state exists only on frames with a registered content slot.
#[derive(Debug, Default)]
pub(crate) struct Walk {
    slots: FxHashMap<BoxKey, Slot>,
    exits: FxHashMap<BoxKey, Rect<DevicePx, Device>>,
    shared: FxHashSet<BoxKey>,
    candidates: FxHashMap<BoxKey, NodeKey>,
    shared_ancestors: FxHashSet<BoxKey>,
    contexts: Vec<Context>,
    captures: Vec<Capture>,
}

impl Walk {
    pub(crate) fn exit_bounds(&self, key: BoxKey) -> Option<Rect<DevicePx, Device>> {
        self.exits.get(&key).copied()
    }

    pub(crate) fn own_alpha(&self) -> f32 {
        self.contexts
            .last()
            .map_or(1.0, |context| context.own_alpha)
    }

    pub(crate) fn capturing(&self) -> bool {
        !self.captures.is_empty()
    }

    pub(crate) fn record(&mut self, tiles: Option<&[AtlasKey]>) {
        for entry in &mut self.captures {
            if let Some(tiles) = tiles {
                entry.tiles.extend(tiles.iter().copied());
            } else {
                // The scene contains only a provisional/partial raster; don't freeze the gap.
                entry.complete = false;
            }
        }
    }

    pub(crate) fn enter(
        &mut self,
        scene: &mut Scene,
        key: BoxKey,
        fragment: Option<&Fragment>,
    ) -> bool {
        let shared = self.shared.contains(&key);
        let extends_to_shared = self.shared_ancestors.contains(&key);
        let inherited = if shared {
            1.0
        } else {
            self.contexts.last().map_or(1.0, |context| context.opacity)
        };
        if inherited <= INVISIBLE_OPACITY && !extends_to_shared {
            return false;
        }
        let candidate = self.candidates.get(&key).map(|&node| {
            (node, scene.ops().len(), self.captures.len())
        });
        let fade = (inherited < 1.0 && !extends_to_shared)
            .then_some(fragment)
            .flatten()
            .map(|fragment| {
                let marker = GroupBoundary::start(
                    bounds(fragment, scene),
                    inherited,
                    zgui_scene::peniko::BlendMode::default(),
                    Default::default(),
                )
                .clipped(fragment.clip);
                scene.push_group(marker.clone());
                marker
            });
        // A branch with shared content can fade its own decorations, but never opens a
        // transition group over the shared element. Other branches composite with one alpha.
        self.contexts.push(Context {
            opacity: self.slots.get(&key).map_or_else(
                || if fade.is_some() { 1.0 } else { inherited },
                |slot| slot.opacity,
            ),
            own_alpha: if extends_to_shared { inherited } else { 1.0 },
            fade,
            contents: None,
            candidate,
        });
        true
    }

    pub(crate) fn requires_alpha_target(&self) -> bool {
        // The just-entered fade hasn't had its opacity frame pushed yet. The previous
        // context's content group, if any, encloses the current box.
        self.capturing()
            || self
                .contexts
                .last()
                .is_some_and(|context| context.fade.is_some() || context.contents.is_some())
            || self
                .contexts
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|context| context.contents.is_some())
    }

    pub(crate) fn begin_content(
        &mut self,
        state: &mut ContentState,
        store: &LayoutStore,
        scene: &mut Scene,
        owner: &dyn ResourceOwner,
        key: BoxKey,
    ) -> usize {
        let Some(&slot) = self.slots.get(&key) else {
            return 0;
        };
        let Some(fragment) = shell(store, key) else {
            return 0;
        };
        let mut pushed = 0;
        let parent = crate::lower::transform::of(fragment);
        let clip = store.fragment_content_clip(fragment);
        let marker = |opacity| {
            let mut marker = GroupBoundary::start(
                fragment.border_box,
                opacity,
                zgui_scene::peniko::BlendMode::default(),
                Default::default(),
            )
            .clipped(clip);
            marker.transform = Some(parent);
            marker
        };
        if slot.exit_opacity > INVISIBLE_OPACITY
            && let Some(presented) = state.presented.get(&slot.node)
        {
            let start = scene.ops().len();
            let boundary = marker(slot.exit_opacity);
            scene.push_group(boundary.clone());
            let exit = ExitMotion::of(slot);
            let departing = if presented.revision == slot.revision {
                &[][..]
            } else {
                &state.staged.departing
            };
            let mut layers = smallvec::SmallVec::<[DrawLayer<'_>; MAX_EXIT_LAYERS]>::new();
            if presented.revision == slot.revision {
                layers.extend(presented.exit.iter().map(|layer| DrawLayer {
                    snapshot: &layer.snapshot, dx: layer.dx, dy: layer.dy,
                    prefix_opacity: layer.prefix_opacity,
                }));
            } else {
                let carry = presented.carry(departing);
                layers.extend(carry.exit.iter().map(|carried| {
                    let layer = &presented.exit[carried.index];
                    DrawLayer {
                        snapshot: &layer.snapshot,
                        dx: layer.dx + presented.motion.dx,
                        dy: layer.dy + presented.motion.dy,
                        prefix_opacity: carried.opacity,
                    }
                }));
                if let Some(snapshot) = presented.live.as_ref().filter(|_| carry.live) {
                    layers.push(DrawLayer { snapshot, dx: 0.0, dy: 0.0, prefix_opacity: 1.0 });
                }
            }
            // A prefix is opened before its earliest layer and ends at the layer that
            // introduced it. This replays the prior alpha composites, not independent alphas.
            for layer in layers.iter().rev().filter(|layer| layer.prefix_opacity < 1.0) {
                scene.push_group(marker(layer.prefix_opacity));
            }
            for layer in layers {
                if layer.snapshot.tiles.iter().all(|&tile| owner.contains(tile)) {
                    let mut origin = fragment.border_box.origin;
                    origin.x.0 += exit.dx + layer.dx;
                    origin.y.0 += exit.dy + layer.dy;
                    pushed += layer.snapshot.paint.replay(
                        scene, &mut state.spaces, parent, origin, clip, departing,
                    );
                }
                if layer.prefix_opacity < 1.0 {
                    group::close(scene, &marker(layer.prefix_opacity));
                }
            }
            group::close(scene, &boundary);
            for capture in &mut self.captures {
                capture.holes.push(start..scene.ops().len());
            }
        }
        if state.captured.contains_key(&slot.node) {
            self.captures.push(Capture {
                slot,
                start: scene.ops().len(),
                holes: Vec::new(),
                tags: Vec::new(),
                tiles: FxHashSet::default(),
                complete: true,
            });
        }
        if slot.opacity > INVISIBLE_OPACITY
            && slot.opacity < 1.0
            && !self.shared_ancestors.contains(&key)
            && let Some(context) = self.contexts.last_mut()
        {
            let boundary = marker(slot.opacity);
            scene.push_group(boundary.clone());
            context.contents = Some(boundary);
            context.opacity = 1.0;
        }
        pushed
    }

    pub(crate) fn end_content(
        &mut self,
        state: &mut ContentState,
        store: &LayoutStore,
        scene: &mut Scene,
        owner: &dyn ResourceOwner,
        key: BoxKey,
    ) {
        let Some(slot) = self.slots.get(&key) else {
            return;
        };
        if let Some(context) = self.contexts.last_mut()
            && let Some(boundary) = context.contents.take()
        {
            group::close(scene, &boundary);
        }
        if self
            .captures
            .last()
            .is_none_or(|capture| capture.slot.node != slot.node)
        {
            return;
        }
        let capture = self
            .captures
            .pop()
            .expect("the capture checked above is open");
        let snapshot = shell(store, key).and_then(|fragment| {
            if !capture.complete || !capture.tiles.iter().all(|&tile| owner.contains(tile)) {
                return None;
            }
            let paint = FrozenPaint::capture(
                scene,
                CaptureRange {
                    ops: capture.start..scene.ops().len(),
                    holes: &capture.holes,
                    tags: capture.tags,
                },
                fragment.clip,
                store.fragment_content_clip(fragment),
                crate::lower::transform::of(fragment),
                fragment.border_box.origin,
                !capture.tiles.is_empty(),
            )?;
            for &key in &capture.tiles {
                owner.retain(key);
            }
            Some(Snapshot {
                paint,
                tiles: capture.tiles,
                opacity: capture.slot.opacity,
            })
        });
        if let Some(Some(previous)) = state.captured.insert(slot.node, snapshot) {
            previous.release(scene, owner);
        }
    }

    pub(crate) fn leave(&mut self, scene: &mut Scene) {
        let Some(context) = self.contexts.pop() else {
            return;
        };
        if let Some(marker) = context.fade {
            group::close(scene, &marker);
        }
        if let Some((node, start, depth)) = context.candidate
            && start < scene.ops().len()
        {
            for capture in &mut self.captures[..depth] {
                capture.tags.push(TaggedRange { node, ops: start..scene.ops().len() });
            }
        }
    }
}
