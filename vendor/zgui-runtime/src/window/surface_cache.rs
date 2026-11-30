//! Per-window container GPU surface-cache tracking, subtree invalidation, and settle refresh.

use std::cell::RefCell;

use rustc_hash::FxHashMap;
use web_time::{Duration, Instant};
use zgui_bits::{DamageSet, Dirty};
use zgui_dom::side::BoxKey;
use zgui_dom::{Document, NodeIndex, NodeKey};
use zgui_layout::tree::store::LayoutStore;
use zgui_paint::{SurfaceCacheOracle, SurfaceCacheQuery};
use zgui_render::{
    Renderer, SubpixelOrder, SurfaceGridEpoch, SurfaceTileInfo, SurfaceTileSpec,
};
use zgui_scene::{Placements, SurfaceTileId};
use zgui_style::ColorScheme;
use zgui_view_dom::DocumentDom;

/// Post-motion debounce delay before re-rasterising resampled or phase-drifted tiles at exact 1:1
/// device scale (ADR-0007 target window: 120–150ms).
pub(crate) const SURFACE_CACHE_SETTLE_DELAY: Duration = Duration::from_millis(140);

/// Every DOM dirty bit that can change painted content inside a cached container subtree.
///
/// Ancestor imperative `setTransformOverride` writes touch none of these bits on cached container
/// nodes or their descendants.
const CONTENT_DIRTY: Dirty = Dirty::RESTYLE
    .union(Dirty::RECASCADE)
    .union(Dirty::REBUILD_BOX)
    .union(Dirty::RELAYOUT)
    .union(Dirty::RESHAPE)
    .union(Dirty::REBREAK)
    .union(Dirty::REPOSITION)
    .union(Dirty::REPAINT)
    .union(Dirty::CHILDREN)
    .union(Dirty::SCROLL)
    .union(Dirty::REFRAGMENT)
    .union(Dirty::RESTACK)
    .union(Dirty::ANIMATING);

/// Runtime tracking state for one opted-in cached container node.
#[derive(Clone, Copy, Debug)]
struct TrackedSurface {
    surface_id: u64,
    content_gen: u64,
    last_explicit_gen: u64,
    last_box_key: Option<BoxKey>,
    needs_settle_refresh: bool,
    force_refresh: bool,
}

/// Tracks opted-in cached containers, subtree invalidation generations, and post-settle refresh.
#[derive(Debug)]
pub(crate) struct SurfaceCacheTracker {
    next_surface_id: u64,
    entries: FxHashMap<NodeKey, TrackedSurface>,
    last_scale_bits: u32,
    last_scheme: ColorScheme,
    last_subpixel_order: Option<SubpixelOrder>,
    settle_due: Option<Instant>,
    last_hits: usize,
    last_misses: usize,
}

impl Default for SurfaceCacheTracker {
    fn default() -> Self {
        Self {
            next_surface_id: 1,
            entries: FxHashMap::default(),
            last_scale_bits: 0,
            last_scheme: ColorScheme::Light,
            last_subpixel_order: None,
            settle_due: None,
            last_hits: 0,
            last_misses: 0,
        }
    }
}

impl SurfaceCacheTracker {
    /// Whether any DOM node is currently opted into GPU surface caching.
    pub(crate) fn has_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Reconciles enabled nodes and explicit invalidation generations from `dom`, immediately
    /// retiring GPU tiles for any disabled or unmounted container.
    pub(crate) fn sync_enabled(
        &mut self,
        dom: &DocumentDom,
        document: &Document,
        renderer: &mut dyn Renderer,
    ) {
        let enabled = dom.surface_cache_entries();
        if enabled.is_empty() && self.entries.is_empty() {
            return;
        }
        let mut live: FxHashMap<NodeKey, u64> = FxHashMap::default();
        for (node, explicit_gen) in enabled {
            if document.store().index_of(node).is_some() {
                live.insert(node, explicit_gen);
            }
        }
        // Retire disabled or unmounted containers immediately so VRAM stays tightly bounded.
        let removed: Vec<(NodeKey, u64)> = self
            .entries
            .iter()
            .filter(|(node, _)| !live.contains_key(*node))
            .map(|(&node, entry)| (node, entry.surface_id))
            .collect();
        for (node, surface_id) in removed {
            self.entries.remove(&node);
            renderer.retire_surface_cache(surface_id);
        }
        for (node, explicit_gen) in live {
            if let Some(entry) = self.entries.get_mut(&node) {
                if entry.last_explicit_gen != explicit_gen {
                    entry.last_explicit_gen = explicit_gen;
                    entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                    entry.force_refresh = false;
                }
            } else {
                let surface_id = self.next_surface_id;
                self.next_surface_id = self.next_surface_id.wrapping_add(1).max(1);
                self.entries.insert(
                    node,
                    TrackedSurface {
                        surface_id,
                        content_gen: 1,
                        last_explicit_gen: explicit_gen,
                        last_box_key: None,
                        needs_settle_refresh: false,
                        force_refresh: false,
                    },
                );
            }
        }
        if self.entries.is_empty() {
            self.settle_due = None;
        }
    }

    /// Observes propagated DOM dirty bits (`own | subtree`) in O(1) per cached container.
    pub(crate) fn observe_dirty(&mut self, document: &Document) {
        if self.entries.is_empty() {
            return;
        }
        let store = document.store();
        for (&node, entry) in &mut self.entries {
            let Some(index) = store.index_of(node) else {
                continue;
            };
            let dirty = store.core(index).dirty();
            if (dirty.own() | dirty.subtree()).intersects(CONTENT_DIRTY) {
                entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                entry.force_refresh = false;
            }
        }
    }

    /// Invalidates any cached container that contains a restyled element (handles inherited CSS
    /// property cascades from ancestors into a cached container).
    pub(crate) fn observe_restyled(
        &mut self,
        document: &Document,
        restyled: impl IntoIterator<Item = NodeIndex>,
    ) {
        if self.entries.is_empty() {
            return;
        }
        let store = document.store();
        let mut bumped = Vec::new();
        for mut cursor in restyled {
            loop {
                let key = store.key_of(cursor);
                if self.entries.contains_key(&key) {
                    if !bumped.contains(&key) {
                        bumped.push(key);
                    }
                    break;
                }
                let Some(parent) = store.core(cursor).parent() else {
                    break;
                };
                cursor = parent;
            }
        }
        for key in bumped {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                entry.force_refresh = false;
            }
        }
    }

    /// Invalidates every strict cached ancestor of `node` without invalidating `node` itself or
    /// its descendants (used when an imperative transform override moves a child inside a
    /// stationary cached container).
    pub(crate) fn invalidate_strict_ancestors(&mut self, document: &Document, node: NodeKey) {
        if self.entries.is_empty() {
            return;
        }
        let store = document.store();
        let Some(index) = store.index_of(node) else {
            return;
        };
        let mut cursor = store.core(index).parent();
        while let Some(parent_index) = cursor {
            let key = store.key_of(parent_index);
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                entry.force_refresh = false;
            }
            cursor = store.core(parent_index).parent();
        }
    }

    /// Invalidates every cached container (used on whole-tree box rebuilds, scale/scheme changes,
    /// text brush mutations, or device recovery).
    pub(crate) fn invalidate_all(&mut self) {
        for entry in self.entries.values_mut() {
            entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
            entry.force_refresh = false;
            entry.needs_settle_refresh = false;
        }
        self.settle_due = None;
    }

    /// Invalidates all containers if global rendering environment changed, and per-container if
    /// box identity changed or post-layout transient damage (carets, overlay scrollbars, embeds)
    /// intersects the container's current device ink.
    pub(crate) fn sync_before_paint(
        &mut self,
        scale: f32,
        scheme: ColorScheme,
        subpixel_order: Option<SubpixelOrder>,
        brushes_moved: bool,
        layout: &LayoutStore,
        placements: &Placements,
        damage_after_layout: &DamageSet,
    ) {
        if self.entries.is_empty() {
            self.last_scale_bits = scale.to_bits();
            self.last_scheme = scheme;
            self.last_subpixel_order = subpixel_order;
            return;
        }
        let env_changed = self.last_scale_bits != scale.to_bits()
            || self.last_scheme != scheme
            || self.last_subpixel_order != subpixel_order
            || brushes_moved;
        self.last_scale_bits = scale.to_bits();
        self.last_scheme = scheme;
        self.last_subpixel_order = subpixel_order;
        if env_changed {
            self.invalidate_all();
        }
        let check_transient = !damage_after_layout.is_empty();
        for (&node, entry) in &mut self.entries {
            let box_key = layout.boxes_of(node).first().copied();
            if entry.last_box_key != box_key {
                entry.last_box_key = box_key;
                entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                entry.force_refresh = false;
                continue;
            }
            if check_transient
                && let Some(box_key) = box_key
                && let Some(ink) = container_device_ink(layout, placements, box_key)
                && damage_after_layout.intersects(ink)
            {
                entry.content_gen = entry.content_gen.wrapping_add(1).max(1);
                entry.force_refresh = false;
            }
        }
    }

    /// Fires the post-motion settle-refresh deadline if `now >= settle_due`, returning the nodes
    /// that must be damaged and re-rasterised at exact 1:1 device scale on this frame.
    pub(crate) fn take_due_settle(&mut self, now: Instant) -> Vec<NodeKey> {
        let Some(due) = self.settle_due else {
            return Vec::new();
        };
        if now < due {
            return Vec::new();
        }
        self.settle_due = None;
        let mut nodes = Vec::new();
        for (&node, entry) in &mut self.entries {
            if entry.needs_settle_refresh {
                entry.needs_settle_refresh = false;
                entry.force_refresh = true;
                nodes.push(node);
            }
        }
        nodes
    }

    /// Records the result of one paint pass and updates the debounced settle-refresh deadline.
    pub(crate) fn finish_paint(
        &mut self,
        hits: usize,
        misses: usize,
        settle_nodes: &[NodeKey],
        now: Instant,
    ) {
        self.last_hits = hits;
        self.last_misses = misses;
        for entry in self.entries.values_mut() {
            entry.force_refresh = false;
        }
        if !settle_nodes.is_empty() {
            for &node in settle_nodes {
                if let Some(entry) = self.entries.get_mut(&node) {
                    entry.needs_settle_refresh = true;
                }
            }
            // Push deadline forward while camera motion continues so settle refresh fires once
            // 140ms after motion stops.
            self.settle_due = Some(now + SURFACE_CACHE_SETTLE_DELAY);
        } else if !self.entries.values().any(|entry| entry.needs_settle_refresh) {
            self.settle_due = None;
        }
    }

    /// Current post-motion settle deadline, if any resampled container owes a crisp redraw.
    pub(crate) fn settle_due(&self) -> Option<Instant> {
        self.settle_due
    }

    /// Surface-cache hit count recorded on the most recent paint pass.
    pub(crate) fn last_hits(&self) -> usize {
        self.last_hits
    }

    /// Surface-cache miss count recorded on the most recent paint pass.
    pub(crate) fn last_misses(&self) -> usize {
        self.last_misses
    }

    /// Returns the query metadata for `node`, if it is opted into surface caching.
    pub(crate) fn query(&self, node: NodeKey) -> Option<SurfaceCacheQuery> {
        let entry = self.entries.get(&node)?;
        Some(SurfaceCacheQuery {
            surface_id: entry.surface_id,
            content_gen: entry.content_gen,
            force_refresh: entry.force_refresh,
        })
    }
}

/// Computes the current device-pixel bounding box of `box_key`'s subtree for damage absorption.
pub(crate) fn container_device_ink(
    layout: &LayoutStore,
    placements: &Placements,
    box_key: BoxKey,
) -> Option<zgui_geom::Rect<i32, zgui_geom::Device>> {
    let mut union: Option<zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device>> = None;
    for &frag_key in layout.fragments_of_box(box_key) {
        let Some(fragment) = layout.fragment(frag_key) else {
            continue;
        };
        let built = fragment.on_device(fragment.subtree_ink, placements);
        let ink = match fragment.transform {
            Some(space) if placements.has_placed_delta() => {
                placements.reproject(fragment.anchor, space, built)
            }
            _ => built,
        };
        if !ink.is_empty() {
            union = Some(match union {
                Some(held) => held.union(ink),
                None => ink,
            });
        }
    }
    union.map(zgui_scene::place::ink::whole)
}

/// Per-frame bridge implementing [`SurfaceCacheOracle`] over `SurfaceCacheTracker` + `Renderer`.
pub(crate) struct RuntimeSurfaceCacheOracle<'a> {
    tracker: &'a SurfaceCacheTracker,
    renderer: RefCell<&'a mut dyn Renderer>,
    enabled: bool,
}

impl<'a> RuntimeSurfaceCacheOracle<'a> {
    /// Creates an oracle for one paint pass.
    pub(crate) fn new(tracker: &'a SurfaceCacheTracker, renderer: &'a mut dyn Renderer) -> Self {
        let enabled = tracker.has_entries() && renderer.surface_cache_supported();
        Self {
            tracker,
            renderer: RefCell::new(renderer),
            enabled,
        }
    }
}

impl SurfaceCacheOracle for RuntimeSurfaceCacheOracle<'_> {
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn query_surface(&self, node: NodeKey) -> Option<SurfaceCacheQuery> {
        self.tracker.query(node)
    }

    fn active_epoch(&self, surface_id: u64) -> Option<SurfaceGridEpoch> {
        self.renderer.borrow().surface_cache_epoch(surface_id)
    }

    fn set_epoch(&self, surface_id: u64, epoch: SurfaceGridEpoch) {
        self.renderer
            .borrow_mut()
            .set_surface_cache_epoch(surface_id, epoch);
    }

    fn lookup_tile(
        &self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<SurfaceTileInfo> {
        self.renderer
            .borrow_mut()
            .lookup_surface_tile(surface_id, content_gen, tx, ty)
    }

    fn pin_tile(&self, tile: SurfaceTileId) -> bool {
        self.renderer.borrow_mut().pin_surface_tile(tile)
    }

    fn reserve_tile(&self, spec: SurfaceTileSpec) -> Option<SurfaceTileId> {
        self.renderer.borrow_mut().reserve_surface_tile(spec)
    }

    fn retire_surface(&self, surface_id: u64) {
        self.renderer.borrow_mut().retire_surface_cache(surface_id);
    }
}
