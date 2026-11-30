//! End-to-end runtime tests for restyle-free `setTransformOverride` and container GPU surface
//! caching (`setSurfaceCache`, `invalidateSurfaceCache`, 0 descendant emissions on cache hit,
//! 140ms post-zoom settle refresh, >2x immediate refresh, and subtree vs sibling invalidation).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashMap;
use zgui_bits::DamageSet;
use zgui_geom::{Device, DevicePx, Rect};
use zgui_platform::Surface;
use zgui_render::{
    ExternalTexture, FrameOutcome, FrameStats, MemoryReport, RenderCapabilities, RenderTarget,
    Renderer, SurfaceCacheStats, SurfaceGridEpoch, SurfaceTileInfo, SurfaceTileSpec,
    TextureHandle,
};
use zgui_runtime::{App, AppError, FrameProbe, Window};
use zgui_scene::{Scene, SurfaceTileId};
use zgui_view::{Anchor, BuildCx, ClassName, DomHandle, ElementName, NodeId, TransformOverride};

const CSS: &str = "
.viewport {
    display: block;
    position: relative;
    width: 800px;
    height: 600px;
    overflow: hidden;
    background-color: #181a1f;
}
.stage {
    display: block;
    position: absolute;
    left: 0px;
    top: 0px;
    width: 800px;
    height: 600px;
    transform: translate(0px, 0px);
    transform-origin: 0px 0px;
}
.artboard {
    position: absolute;
    left: 40px;
    top: 40px;
    width: 320px;
    height: 240px;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    background-color: #ffffff;
}
.child {
    display: block;
    width: 100px;
    height: 20px;
    margin-top: 4px;
    background-color: #2b6cb0;
}
.child.edited {
    background-color: #e53e3e;
}
.overlay {
    display: block;
    position: absolute;
    left: 100px;
    top: 80px;
    width: 80px;
    height: 20px;
    background-color: rgba(45, 55, 72, 0.5);
}
.overlay.active {
    background-color: rgba(56, 161, 105, 0.5);
}
";

#[derive(Clone, Debug)]
struct MockTile {
    id: SurfaceTileId,
    surface_id: u64,
    content_gen: u64,
    tx: i32,
    ty: i32,
    raster_scale: [f32; 2],
    local_bounds: Rect<DevicePx, Device>,
    bytes: u64,
    captured: bool,
}

#[derive(Default)]
struct RecordedScene {
    quads: usize,
    surface_tiles: usize,
    surface_captures: usize,
}

struct MockSurfaceCacheRenderer {
    target: Option<RenderTarget>,
    atlas: zgui_atlas::MemorySink,
    next_tile_id: u64,
    epochs: FxHashMap<u64, SurfaceGridEpoch>,
    tiles: FxHashMap<SurfaceTileId, MockTile>,
    by_key: FxHashMap<(u64, i32, i32), SurfaceTileId>,
    hits: u64,
    misses: u64,
    last_scene: Rc<RefCell<RecordedScene>>,
}

impl MockSurfaceCacheRenderer {
    fn new(last_scene: Rc<RefCell<RecordedScene>>) -> Self {
        Self {
            target: None,
            atlas: zgui_atlas::MemorySink::default(),
            next_tile_id: 1,
            epochs: FxHashMap::default(),
            tiles: FxHashMap::default(),
            by_key: FxHashMap::default(),
            hits: 0,
            misses: 0,
            last_scene,
        }
    }
}

impl Renderer for MockSurfaceCacheRenderer {
    fn capabilities(&self) -> RenderCapabilities {
        RenderCapabilities::MINIMAL
    }

    fn configure(&mut self, target: RenderTarget) {
        self.target = Some(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.target
    }

    fn draw(&mut self, scene: &Scene, _damage: &DamageSet) -> FrameOutcome {
        // Commit every tile captured in this scene, just like WgpuRenderer::draw.
        for boundary in &scene.primitives.surface_captures {
            if boundary.is_start {
                for tile in &boundary.tiles {
                    if let Some(entry) = self.tiles.get_mut(&tile.tile) {
                        entry.captured = true;
                    }
                }
            }
        }
        *self.last_scene.borrow_mut() = RecordedScene {
            quads: scene.primitives.quads.len(),
            surface_tiles: scene.primitives.surface_tiles.len(),
            surface_captures: scene.primitives.surface_captures.len(),
        };
        FrameOutcome::Presented(FrameStats {
            draw_calls: 1,
            memory: MemoryReport::ZERO,
            ..FrameStats::default()
        })
    }

    fn register_external(&mut self, _texture: ExternalTexture) -> TextureHandle {
        TextureHandle(0)
    }

    fn release_external(&mut self, _handle: TextureHandle) {}

    fn memory(&self) -> MemoryReport {
        MemoryReport::ZERO
    }

    fn texture_sink(&mut self) -> &mut dyn zgui_atlas::TextureSink {
        &mut self.atlas
    }

    fn surface_cache_supported(&self) -> bool {
        true
    }

    fn surface_cache_begin_frame(&mut self) {
        let stale: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|t| !t.captured)
            .map(|t| t.id)
            .collect();
        for id in stale {
            if let Some(removed) = self.tiles.remove(&id) {
                self.by_key
                    .remove(&(removed.surface_id, removed.tx, removed.ty));
            }
        }
    }

    fn surface_cache_epoch(&self, surface_id: u64) -> Option<SurfaceGridEpoch> {
        self.epochs.get(&surface_id).copied()
    }

    fn set_surface_cache_epoch(&mut self, surface_id: u64, epoch: SurfaceGridEpoch) {
        self.epochs.insert(surface_id, epoch);
        let old: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|t| t.surface_id == surface_id)
            .map(|t| t.id)
            .collect();
        for id in old {
            if let Some(removed) = self.tiles.remove(&id) {
                self.by_key
                    .remove(&(removed.surface_id, removed.tx, removed.ty));
            }
        }
    }

    fn lookup_surface_tile(
        &mut self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<SurfaceTileInfo> {
        let id = match self.by_key.get(&(surface_id, tx, ty)).copied() {
            Some(id) => id,
            None => {
                self.misses += 1;
                return None;
            }
        };
        let entry = self.tiles.get(&id)?;
        if !entry.captured || entry.content_gen != content_gen {
            self.misses += 1;
            return None;
        }
        Some(SurfaceTileInfo {
            tile_id: entry.id,
            raster_scale: entry.raster_scale,
            local_bounds: entry.local_bounds,
            valid_local: entry.local_bounds,
        })
    }

    fn pin_surface_tile(&mut self, id: SurfaceTileId) -> bool {
        if self.tiles.get(&id).is_some_and(|entry| entry.captured) {
            self.hits += 1;
            true
        } else {
            false
        }
    }

    fn reserve_surface_tile(&mut self, spec: SurfaceTileSpec) -> Option<SurfaceTileId> {
        let id = SurfaceTileId(self.next_tile_id);
        self.next_tile_id += 1;
        let bytes =
            4 * spec.pixel_size.width.max(1) as u64 * spec.pixel_size.height.max(1) as u64;
        if let Some(old) = self
            .by_key
            .insert((spec.surface_id, spec.tx, spec.ty), id)
        {
            self.tiles.remove(&old);
        }
        self.tiles.insert(
            id,
            MockTile {
                id,
                surface_id: spec.surface_id,
                content_gen: spec.content_gen,
                tx: spec.tx,
                ty: spec.ty,
                raster_scale: spec.raster_scale,
                local_bounds: spec.local_bounds,
                bytes,
                captured: false,
            },
        );
        Some(id)
    }

    fn retire_surface_cache(&mut self, surface_id: u64) {
        self.epochs.remove(&surface_id);
        let ids: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|t| t.surface_id == surface_id)
            .map(|t| t.id)
            .collect();
        for id in ids {
            if let Some(removed) = self.tiles.remove(&id) {
                self.by_key
                    .remove(&(removed.surface_id, removed.tx, removed.ty));
            }
        }
    }

    fn surface_cache_stats(&self) -> SurfaceCacheStats {
        SurfaceCacheStats {
            resident_tiles: self.tiles.len() as u32,
            resident_bytes: self.tiles.values().map(|t| t.bytes).sum(),
            budget_bytes: 192 * 1024 * 1024,
            hits: self.hits,
            misses: self.misses,
            evictions: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct FrameObs {
    restyled: usize,
    relayouts: u64,
    hits: usize,
    misses: usize,
    quads: usize,
    surface_tiles: usize,
    surface_captures: usize,
}

struct ObsProbe {
    last_scene: Rc<RefCell<RecordedScene>>,
    frames: RefCell<Vec<FrameObs>>,
}

impl FrameProbe for ObsProbe {
    fn frame_ended(&self, window: &Window) {
        let Some(report) = window.last_frame_report() else {
            return;
        };
        let relayouts = window.completed_frame().map_or(0, |c| c.relayouts);
        let sc = self.last_scene.borrow();
        self.frames.borrow_mut().push(FrameObs {
            restyled: report.restyled,
            relayouts,
            hits: window.last_surface_cache_hits(),
            misses: window.last_surface_cache_misses(),
            quads: sc.quads,
            surface_tiles: sc.surface_tiles,
            surface_captures: sc.surface_captures,
        });
    }
}

struct Nodes {
    dom: DomHandle,
    stage: NodeId,
    artboard: NodeId,
    child: NodeId,
    overlay: NodeId,
}

struct RootNode(NodeId);

impl Anchor for RootNode {
    fn mount(&mut self, dom: &DomHandle, parent: NodeId, before: Option<NodeId>) {
        dom.insert(parent, self.0, before);
    }

    fn unmount(&mut self, dom: &DomHandle) {
        dom.detach(self.0);
    }

    fn first_node(&self) -> Option<NodeId> {
        Some(self.0)
    }
}

#[test]
fn transform_override_and_surface_cache_end_to_end_contract() {
    let last_scene = Rc::new(RefCell::new(RecordedScene::default()));
    let probe = Rc::new(ObsProbe {
        last_scene: Rc::clone(&last_scene),
        frames: RefCell::new(Vec::new()),
    });
    let nodes: Rc<RefCell<Option<Nodes>>> = Rc::new(RefCell::new(None));
    let nodes_build = Rc::clone(&nodes);
    let scene_for_renderer = Rc::clone(&last_scene);

    let handler = App::new()
        .with_title("surface cache contract")
        .with_size(800.0, 600.0)
        .with_stylesheet(CSS)
        .with_probe(Rc::clone(&probe) as Rc<dyn FrameProbe>)
        .with_renderer(Box::new(
            move |_surface: &Arc<dyn Surface>, target: RenderTarget| {
                let mut r = MockSurfaceCacheRenderer::new(Rc::clone(&scene_for_renderer));
                r.configure(target);
                Ok::<Box<dyn Renderer>, AppError>(Box::new(r))
            },
        ))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let dom = cx.dom_handle();
            let viewport = dom.create_element(ElementName::new("div"));
            dom.toggle_class(viewport, ClassName::new("viewport"), true);

            let stage = dom.create_element(ElementName::new("div"));
            dom.toggle_class(stage, ClassName::new("stage"), true);
            dom.insert(viewport, stage, None);

            let artboard = dom.create_element(ElementName::new("div"));
            dom.toggle_class(artboard, ClassName::new("artboard"), true);
            dom.insert(stage, artboard, None);

            let mut first_child = None;
            for i in 0..8 {
                let child = dom.create_element(ElementName::new("div"));
                dom.toggle_class(child, ClassName::new("child"), true);
                dom.insert(artboard, child, None);
                if i == 0 {
                    first_child = Some(child);
                }
            }

            let overlay = dom.create_element(ElementName::new("div"));
            dom.toggle_class(overlay, ClassName::new("overlay"), true);
            dom.insert(viewport, overlay, None);

            dom.set_surface_cache(artboard, true);

            *nodes_build.borrow_mut() = Some(Nodes {
                dom,
                stage,
                artboard,
                child: first_child.unwrap(),
                overlay,
            });
            Box::new(RootNode(viewport))
        })
        .expect("reactive runtime installs");

    let mut app = zgui_platform_headless::Harness::new(handler);
    app.settle(4);

    // Frame 1 captured the cold artboard surface (1 miss, 1 tile, 8 child quads + artboard inside capture).
    {
        let frames = probe.frames.borrow();
        let f1 = frames.last().expect("initial frame");
        assert_eq!(f1.misses, 1, "initial frame must capture the cold surface");
        assert_eq!(f1.hits, 0);
        assert_eq!(f1.surface_tiles, 1);
        assert_eq!(f1.surface_captures, 2, "matched start/end capture markers");
        assert!(
            f1.quads >= 9,
            "initial capture emits artboard + 8 children (got {} quads)",
            f1.quads
        );
    }

    let handles = nodes
        .borrow()
        .as_ref()
        .map(|n| (n.dom.clone(), n.stage, n.artboard, n.child, n.overlay))
        .expect("nodes built");
    let (dom, stage, artboard, child, overlay) = handles;

    let drive = |app: &mut zgui_platform_headless::Harness<zgui_runtime::Runtime>| {
        let before = probe.frames.borrow().len();
        app.app().windows()[0].request_frame();
        app.settle(4);
        assert!(
            probe.frames.borrow().len() > before,
            "requested frame must actually run"
        );
    };

    // Step 1: First imperative setTransformOverride bootstraps Travel::unbounded; subsequent pan
    // frames must do 0 restyles, 0 Taffy relayouts, and hit the surface cache with 0 descendant quads!
    dom.set_transform_override(stage, TransformOverride::new(24.0, 12.0, 1.0));
    drive(&mut app);
    let relayouts_before_pan = probe.frames.borrow().last().unwrap().relayouts;

    dom.set_transform_override(stage, TransformOverride::new(48.0, 24.0, 1.0));
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let pan = frames.last().unwrap();
        assert_eq!(
            pan.restyled, 0,
            "pan via setTransformOverride must do 0 Stylo restyles"
        );
        assert_eq!(
            pan.relayouts, relayouts_before_pan,
            "pan via setTransformOverride must do 0 Taffy relayouts"
        );
        assert_eq!(pan.hits, 1, "panned artboard must hit GPU surface cache");
        assert_eq!(pan.misses, 0);
        assert_eq!(pan.surface_captures, 0, "cache hit must emit 0 capture markers");
        assert_eq!(pan.surface_tiles, 1, "cache hit composites 1 cached tile");
        assert!(
            pan.quads <= 3,
            "cache hit must skip all 8 descendant quads (only viewport/stage/overlay quads remain, got {})",
            pan.quads
        );
    }

    // Step 2: Mutating a sibling OUTSIDE the cached artboard (overlay) must NOT invalidate the artboard!
    dom.toggle_class(overlay, ClassName::new("active"), true);
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let sib = frames.last().unwrap();
        assert_eq!(
            sib.hits, 1,
            "sibling overlay edit must not invalidate artboard cache (sib={sib:?})"
        );
        assert_eq!(sib.misses, 0, "sib={sib:?}");
    }

    // Step 3: Zoom to 1.5x (inside [0.5, 2.0]) hits resampled cache AND arms 140ms settle deadline!
    let relayouts_before_zoom = probe.frames.borrow().last().unwrap().relayouts;
    dom.set_transform_override(stage, TransformOverride::new(48.0, 24.0, 1.5));
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let zoom = frames.last().unwrap();
        assert_eq!(
            zoom.restyled, 0,
            "zoom via setTransformOverride must do 0 restyles"
        );
        assert_eq!(
            zoom.relayouts, relayouts_before_zoom,
            "zoom must do 0 relayouts"
        );
        assert_eq!(zoom.hits, 1, "1.5x zoom must hit resampled surface cache");
        assert_eq!(zoom.misses, 0);
    }
    // Advance clock past 140ms settle delay WITHOUT manually requesting a frame:
    // the runtime's own settle deadline must fire automatically and capture crisp 1.5x tile!
    let before_settle = probe.frames.borrow().len();
    app.advance(Duration::from_millis(160));
    app.settle(4);
    assert!(
        probe.frames.borrow().len() > before_settle,
        "140ms settle deadline must wake and run a frame automatically"
    );
    {
        let frames = probe.frames.borrow();
        let settled = frames.last().unwrap();
        assert_eq!(
            settled.misses, 1,
            "140ms settle deadline must trigger crisp exact-scale re-capture"
        );
        assert_eq!(settled.hits, 0);
        assert_eq!(settled.surface_captures, 2);
    }

    // Step 4: Large zoom jump > 2x ratio (1.5x -> 3.5x) must immediately re-capture without waiting!
    dom.set_transform_override(stage, TransformOverride::new(48.0, 24.0, 3.5));
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let jump = frames.last().unwrap();
        assert_eq!(
            jump.misses, 1,
            ">2x zoom ratio must trigger immediate capture"
        );
        assert_eq!(jump.hits, 0);
    }

    // Step 5: Mutating a child INSIDE the cached artboard invalidates content_gen automatically!
    dom.toggle_class(child, ClassName::new("edited"), true);
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let edited = frames.last().unwrap();
        assert_eq!(
            edited.misses, 1,
            "child edit inside cached container must invalidate cache (edited={edited:?})"
        );
        assert_eq!(edited.hits, 0, "edited={edited:?}");
    }

    // Step 5b: Imperatively moving a child INSIDE a stationary cached artboard must invalidate its
    // strict cached ancestor so cached pixels stay in sync with the child's moved hit region!
    dom.set_transform_override(child, TransformOverride::new(12.0, 6.0, 1.0));
    drive(&mut app);
    dom.set_transform_override(child, TransformOverride::new(24.0, 10.0, 1.0));
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let moved_child = frames.last().unwrap();
        assert_eq!(
            moved_child.misses, 1,
            "imperative transform override on interior child must invalidate strict cached parent (moved_child={moved_child:?})"
        );
        assert_eq!(moved_child.hits, 0, "moved_child={moved_child:?}");
    }

    // Step 6: Disabling setSurfaceCache(artboard, false) immediately retires tiles and falls back to direct paint!
    dom.set_surface_cache(artboard, false);
    drive(&mut app);
    {
        let frames = probe.frames.borrow();
        let disabled = frames.last().unwrap();
        assert_eq!(disabled.hits, 0);
        assert_eq!(disabled.misses, 0);
        assert_eq!(disabled.surface_tiles, 0);
        assert_eq!(disabled.surface_captures, 0);
        assert_eq!(
            app.app().windows()[0].surface_cache_stats().resident_tiles,
            0,
            "disabling surface cache must immediately retire GPU tiles"
        );
    }
}
