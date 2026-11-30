//! Release-build GPU performance benchmark and post-settle pixel parity verification for ADR-0007
//! Phase 1 (`setTransformOverride`, persistent container GPU surface caching, `512×512` tiling,
//! `140ms` post-zoom settle refresh, `> 2×` intermediate refresh, and `<= 192 MiB` VRAM bound).
//!
//! Run with:
//! `cargo test --release -p zgui-host --test phase1_bench --offline -- --ignored --nocapture`

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use zgui::atlas::TextureSink;
use zgui::bits::DamageSet;
use zgui::geom::{DevicePx, Size};
use zgui::platform::{Surface, SurfaceEvent};
use zgui::render::{
    ExternalTexture, FrameOutcome, MemoryReport, RenderCapabilities, RenderTarget, Renderer,
    SurfaceCacheStats, SurfaceGridEpoch, SurfaceTileInfo, SurfaceTileSpec, TextureHandle,
};
use zgui::runtime::{App, AppError, FrameProbe, Runtime, Window};
use zgui::scene::{Scene, SurfaceTileId};
use zgui::view::{Anchor, BuildCx, ClassName, Dom, DomHandle, ElementName, NodeId, TransformOverride};
use zgui_platform_headless::Harness;
use zgui_render_wgpu::{Builder, Pixels, WgpuRenderer, wgpu};

const VIEWPORT_W: u32 = 1440;
const VIEWPORT_H: u32 = 900;
const SURFACE_CACHE_BUDGET_BYTES: u64 = 192 * 1024 * 1024;

const BENCH_CSS: &str = "
.viewport {
    display: block;
    position: relative;
    width: 1440px;
    height: 900px;
    overflow: hidden;
    background-color: #111318;
}
.stage {
    display: block;
    position: absolute;
    left: 0px;
    top: 0px;
    width: 1700px;
    height: 1600px;
    transform: translate(0px, 0px);
    transform-origin: 0px 0px;
}
.artboard {
    position: absolute;
    width: 360px;
    height: 460px;
    display: flex;
    flex-direction: column;
    padding: 12px;
    gap: 6px;
    overflow: hidden;
    border-radius: 12px;
    border: 1px solid #2b3446;
    background: linear-gradient(180deg, #1b2230, #121722);
    transform: translate(0px, 0px);
    transform-origin: 0px 0px;
}
.card {
    display: flex;
    flex-direction: column;
    width: 100%;
    padding: 6px 8px;
    gap: 3px;
    border-radius: 8px;
    border: 1px solid rgba(255, 255, 255, 0.14);
    background: linear-gradient(135deg, #273248, #1b2232);
    box-shadow: 0 3px 8px rgba(0, 0, 0, 0.35);
}
.card.blur {
    background: rgba(255, 255, 255, 0.14);
    backdrop-filter: blur(8px);
}
.row {
    display: flex;
    flex-direction: row;
    justify-content: space-between;
    align-items: center;
    gap: 6px;
}
.swatch {
    width: 56px;
    height: 8px;
    border-radius: 4px;
    background-color: #60a5fa;
}
.badge {
    width: 36px;
    height: 10px;
    border-radius: 5px;
    background-color: #3b82f6;
}
.bar {
    width: 72%;
    height: 4px;
    border-radius: 2px;
    background-color: #38bdf8;
}
.dot {
    width: 8px;
    height: 8px;
    border-radius: 4px;
    background-color: #f472b6;
}
.chip {
    width: 28px;
    height: 6px;
    border-radius: 3px;
    background-color: #a78bfa;
}
.parity-board {
    position: absolute;
    left: 48px;
    top: 40px;
    width: 240px;
    height: 180px;
    display: flex;
    flex-direction: column;
    padding: 14px;
    gap: 10px;
    overflow: hidden;
    border-radius: 14px;
    border: 2px solid #93c5fd;
    background: linear-gradient(135deg, #1e3a8a, #7c3aed);
}
.parity-shadow-box {
    width: 140px;
    height: 48px;
    border-radius: 10px;
    background: linear-gradient(90deg, #f97316, #ec4899);
    box-shadow: 0 6px 14px rgba(0, 0, 0, 0.45);
}
.parity-glass {
    width: 180px;
    height: 54px;
    border-radius: 10px;
    border: 1px solid rgba(255, 255, 255, 0.35);
    background-color: rgba(255, 255, 255, 0.2);
    backdrop-filter: blur(6px);
}
";

#[derive(Clone, Copy, Default)]
struct FrameTelemetry {
    wall_us: u64,
    paint_us: u64,
    style_passes: u64,
    relayouts: u64,
    quads: usize,
    surface_tiles: usize,
    surface_captures: usize,
    stats: SurfaceCacheStats,
}

#[derive(Default)]
struct SharedCounters {
    quads: usize,
    surface_tiles: usize,
    surface_captures: usize,
    stats: SurfaceCacheStats,
    last_pixels: Option<Pixels>,
    capture_next: bool,
    sync_gpu: bool,
}

struct BenchRenderer {
    inner: WgpuRenderer,
    counters: Rc<RefCell<SharedCounters>>,
}

impl Renderer for BenchRenderer {
    fn capabilities(&self) -> RenderCapabilities {
        self.inner.capabilities()
    }

    fn configure(&mut self, target: RenderTarget) {
        self.inner.configure(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.inner.target()
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        let quads = scene.primitives.quads.len();
        let surface_tiles = scene.primitives.surface_tiles.len();
        let surface_captures = scene.primitives.surface_captures.len();
        let outcome = self.inner.draw(scene, damage);
        let (sync_gpu, capture_next) = {
            let c = self.counters.borrow();
            (c.sync_gpu, c.capture_next)
        };
        if sync_gpu {
            self.inner.gpu().wait();
        }
        let pixels = if capture_next {
            self.inner.read_presented()
        } else {
            None
        };
        let stats = self.inner.surface_cache_stats();
        let mut c = self.counters.borrow_mut();
        c.quads = quads;
        c.surface_tiles = surface_tiles;
        c.surface_captures = surface_captures;
        c.stats = stats;
        if capture_next {
            c.capture_next = false;
            c.last_pixels = pixels;
        }
        outcome
    }

    fn register_external(&mut self, texture: ExternalTexture) -> TextureHandle {
        self.inner.register_external(texture)
    }

    fn release_external(&mut self, handle: TextureHandle) {
        self.inner.release_external(handle);
    }

    fn memory(&self) -> MemoryReport {
        self.inner.memory()
    }

    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self.inner.texture_sink()
    }

    fn surface_cache_supported(&self) -> bool {
        self.inner.surface_cache_supported()
    }

    fn surface_cache_begin_frame(&mut self) {
        self.inner.surface_cache_begin_frame();
    }

    fn surface_cache_epoch(&self, surface_id: u64) -> Option<SurfaceGridEpoch> {
        self.inner.surface_cache_epoch(surface_id)
    }

    fn set_surface_cache_epoch(&mut self, surface_id: u64, epoch: SurfaceGridEpoch) {
        self.inner.set_surface_cache_epoch(surface_id, epoch);
    }

    fn lookup_surface_tile(
        &mut self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<SurfaceTileInfo> {
        self.inner
            .lookup_surface_tile(surface_id, content_gen, tx, ty)
    }

    fn pin_surface_tile(&mut self, id: SurfaceTileId) -> bool {
        self.inner.pin_surface_tile(id)
    }

    fn reserve_surface_tile(&mut self, spec: SurfaceTileSpec) -> Option<SurfaceTileId> {
        self.inner.reserve_surface_tile(spec)
    }

    fn retire_surface_cache(&mut self, surface_id: u64) {
        self.inner.retire_surface_cache(surface_id);
    }

    fn surface_cache_stats(&self) -> SurfaceCacheStats {
        self.inner.surface_cache_stats()
    }

    fn set_surface_cache_budget(&mut self, bytes: u64) {
        self.inner.set_surface_cache_budget(bytes);
    }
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

struct ProbeRecorder {
    last: RefCell<Option<FrameTelemetry>>,
    counters: Rc<RefCell<SharedCounters>>,
}

impl FrameProbe for ProbeRecorder {
    fn frame_ended(&self, window: &Window) {
        let Some(cf) = window.completed_frame() else {
            return;
        };
        let c = self.counters.borrow();
        *self.last.borrow_mut() = Some(FrameTelemetry {
            wall_us: cf.phases.total_us,
            paint_us: cf.phases.paint_us,
            style_passes: cf.style_passes,
            relayouts: cf.relayouts,
            quads: c.quads,
            surface_tiles: c.surface_tiles,
            surface_captures: c.surface_captures,
            stats: c.stats,
        });
    }
}

struct BenchNodes {
    stage: NodeId,
    artboards: Vec<NodeId>,
    total_nodes: usize,
}

fn build_bench_tree(
    cx: &mut BuildCx<'_>,
    all_blur: bool,
    cache_enabled: bool,
) -> (RootNode, BenchNodes) {
    let dom = cx.dom_handle();
    let viewport = dom.create_element(ElementName::new("div"));
    dom.toggle_class(viewport, ClassName::new("viewport"), true);

    let stage = dom.create_element(ElementName::new("div"));
    dom.toggle_class(stage, ClassName::new("stage"), true);
    dom.insert(viewport, stage, None);

    let mut total_nodes = 2usize; // viewport + stage
    let mut artboards = Vec::with_capacity(12);

    // 12 artboards × 100 nodes = 1,200 + 2 (viewport + stage) = 1,202 live DOM nodes!
    for i in 0..12usize {
        let col = (i % 4) as i32;
        let row = (i / 4) as i32;
        let board = dom.create_element(ElementName::new("div"));
        dom.toggle_class(board, ClassName::new("artboard"), true);
        dom.set_style_text(
            board,
            Some(&format!("left: {}px; top: {}px;", col * 400 + 20, row * 500 + 20)),
        );
        if cache_enabled {
            dom.set_surface_cache(board, true);
        }
        dom.insert(stage, board, None);
        total_nodes += 1;

        // 11 cards × 9 nodes = 99 nodes per artboard -> 100 nodes per artboard including board itself
        for c in 0..11usize {
            let card = dom.create_element(ElementName::new("div"));
            dom.toggle_class(card, ClassName::new("card"), true);
            if all_blur || c % 4 == 0 {
                dom.toggle_class(card, ClassName::new("blur"), true);
            }
            dom.insert(board, card, None);

            let top_row = dom.create_element(ElementName::new("div"));
            dom.toggle_class(top_row, ClassName::new("row"), true);
            dom.insert(card, top_row, None);

            for cls in ["swatch", "badge", "dot"] {
                let n = dom.create_element(ElementName::new("div"));
                dom.toggle_class(n, ClassName::new(cls), true);
                dom.insert(top_row, n, None);
            }

            let bot_row = dom.create_element(ElementName::new("div"));
            dom.toggle_class(bot_row, ClassName::new("row"), true);
            dom.insert(card, bot_row, None);

            for cls in ["bar", "chip", "dot"] {
                let n = dom.create_element(ElementName::new("div"));
                dom.toggle_class(n, ClassName::new(cls), true);
                dom.insert(bot_row, n, None);
            }
            total_nodes += 9;
        }
        artboards.push(board);
    }

    (
        RootNode(viewport),
        BenchNodes {
            stage,
            artboards,
            total_nodes,
        },
    )
}

fn spawn_bench_app(
    width: u32,
    height: u32,
    scale: f64,
    sync_gpu: bool,
    builder: impl FnOnce(&mut BuildCx<'_>) -> RootNode + 'static,
) -> (
    Harness<Runtime>,
    Rc<RefCell<SharedCounters>>,
    Rc<ProbeRecorder>,
    String,
) {
    let counters = Rc::new(RefCell::new(SharedCounters {
        sync_gpu,
        ..SharedCounters::default()
    }));
    let probe = Rc::new(ProbeRecorder {
        last: RefCell::new(None),
        counters: Rc::clone(&counters),
    });
    let adapter_name = Rc::new(RefCell::new(String::new()));
    let adapter_slot = Rc::clone(&adapter_name);
    let counters_factory = Rc::clone(&counters);

    let builder_cell = RefCell::new(Some(builder));
    let handler = App::new()
        .with_size(width as f32 / scale as f32, height as f32 / scale as f32)
        .with_stylesheet(BENCH_CSS)
        .with_probe(Rc::clone(&probe) as Rc<dyn FrameProbe>)
        .with_renderer(Box::new(
            move |_surface: &Arc<dyn Surface>, target: RenderTarget| {
                let renderer = Builder::new()
                    .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
                    .map_err(AppError::GpuUnavailable)?;
                *adapter_slot.borrow_mut() = renderer.gpu().describe();
                Ok(Box::new(BenchRenderer {
                    inner: renderer,
                    counters: Rc::clone(&counters_factory),
                }))
            },
        ))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let f = builder_cell.borrow_mut().take().expect("single build");
            Box::new(f(cx))
        })
        .expect("runtime builds");
    let mut app = Harness::new(handler);
    app.settle(4);
    if (scale - 1.0).abs() > 1e-4 {
        app.deliver_to_first(SurfaceEvent::ScaleFactorChanged {
            scale_factor: scale,
            size: Size::new(DevicePx(width as f32), DevicePx(height as f32)),
        });
        app.settle(4);
    }
    let name = adapter_name.borrow().clone();
    (app, counters, probe, name)
}

fn drive_one_frame(app: &mut Harness<Runtime>, probe: &ProbeRecorder) -> FrameTelemetry {
    *probe.last.borrow_mut() = None;
    app.app().windows()[0].request_frame();
    let t0 = Instant::now();
    app.settle(4);
    let elapsed_us = t0.elapsed().as_micros() as u64;
    let mut tel = probe.last.borrow().expect("frame must complete");
    if tel.wall_us == 0 {
        tel.wall_us = elapsed_us;
    }
    tel
}

fn percentiles(samples: &[u64]) -> (f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len().max(1);
    let p50 = sorted[n / 2] as f64 / 1000.0;
    let p95 = sorted[((n * 95) / 100).min(n - 1)] as f64 / 1000.0;
    let max = sorted[n - 1] as f64 / 1000.0;
    (p50, p95, max)
}

fn run_scene_benchmark(label: &str, all_blur: bool, cache_enabled: bool) {
    let nodes_slot: Rc<RefCell<Option<BenchNodes>>> = Rc::new(RefCell::new(None));
    let slot_clone = Rc::clone(&nodes_slot);
    let (mut app, _counters, probe, adapter) = spawn_bench_app(
        VIEWPORT_W,
        VIEWPORT_H,
        1.0,
        true,
        move |cx| {
            let (root, nodes) = build_bench_tree(cx, all_blur, cache_enabled);
            *slot_clone.borrow_mut() = Some(nodes);
            root
        },
    );
    let nodes = nodes_slot.borrow_mut().take().expect("built nodes");
    let dom = app.app().windows()[0].dom().clone();

    // Warmup frame to populate initial surface cache tiles.
    let warmup = drive_one_frame(&mut app, &probe);
    let mode_tag = if cache_enabled { "CACHED" } else { "DIRECT" };
    println!(
        "\n=== [{label} | {mode_tag}] adapter={adapter} nodes={} warmup={:.2}ms tiles={} vram={:.2} MiB ===",
        nodes.total_nodes,
        warmup.wall_us as f64 / 1000.0,
        warmup.stats.resident_tiles,
        warmup.stats.resident_bytes as f64 / (1024.0 * 1024.0),
    );

    // 1. Continuous Pan (60 frames)
    let pan_before = warmup;
    let mut pan_total = Vec::with_capacity(60);
    let mut pan_paint = Vec::with_capacity(60);
    let mut pan_quads = Vec::with_capacity(60);
    let mut pan_tile_quads = Vec::with_capacity(60);
    let mut pan_peak_vram = 0u64;
    let mut last_pan = pan_before;
    for i in 1..=60u32 {
        let x = -(i as f32) * 3.0;
        let y = -(i as f32) * 2.0;
        dom.set_transform_override(nodes.stage, TransformOverride::new(x, y, 1.0));
        app.advance(Duration::from_millis(8));
        let tel = drive_one_frame(&mut app, &probe);
        pan_total.push(tel.wall_us);
        pan_paint.push(tel.paint_us);
        pan_quads.push(tel.quads as u64);
        pan_tile_quads.push(tel.surface_tiles as u64);
        pan_peak_vram = pan_peak_vram.max(tel.stats.resident_bytes);
        last_pan = tel;
    }
    let (p50, p95, pmax) = percentiles(&pan_total);
    let (pp50, _, _) = percentiles(&pan_paint);
    pan_quads.sort_unstable();
    pan_tile_quads.sort_unstable();
    let median_quads = pan_quads[pan_quads.len() / 2];
    let median_tiles = pan_tile_quads[pan_tile_quads.len() / 2];
    println!(
        "  Pan (60f):        total p50={p50:.2}ms p95={p95:.2}ms max={pmax:.2}ms | paint p50={pp50:.2}ms | Δstyle={} Δlayout={} | p50Quads={median_quads} p50TileQuads={median_tiles} hits={} peakVRAM={:.2}MiB",
        last_pan.style_passes - pan_before.style_passes,
        last_pan.relayouts - pan_before.relayouts,
        last_pan.stats.hits - pan_before.stats.hits,
        pan_peak_vram as f64 / (1024.0 * 1024.0),
    );
    assert_eq!(last_pan.style_passes, pan_before.style_passes, "pan must trigger 0 Stylo restyles");
    assert_eq!(last_pan.relayouts, pan_before.relayouts, "pan must trigger 0 Taffy relayouts");
    assert!(pan_peak_vram <= SURFACE_CACHE_BUDGET_BYTES, "pan VRAM exceeded 192 MiB");

    // 2. Continuous Zoom (1.0x -> 4.0x across 60 frames + 140ms settle)
    let zoom_before = last_pan;
    let mut zoom_total = Vec::with_capacity(60);
    let mut zoom_paint = Vec::with_capacity(60);
    let mut zoom_captures = 0usize;
    let mut zoom_peak_vram = 0u64;
    let mut last_zoom = zoom_before;
    for i in 1..=60u32 {
        let z = 1.0 + (i as f32) * (3.0 / 60.0);
        dom.set_transform_override(nodes.stage, TransformOverride::new(-180.0, -120.0, z));
        app.advance(Duration::from_millis(8));
        let tel = drive_one_frame(&mut app, &probe);
        zoom_total.push(tel.wall_us);
        zoom_paint.push(tel.paint_us);
        if tel.surface_captures > 0 {
            zoom_captures += 1;
        }
        zoom_peak_vram = zoom_peak_vram.max(tel.stats.resident_bytes);
        last_zoom = tel;
    }
    // Advance exactly 140ms so the runtime's automatic post-zoom settle timer fires!
    *probe.last.borrow_mut() = None;
    app.advance(Duration::from_millis(140));
    app.settle(4);
    let settled = *probe.last.borrow();
    let settle_tel = settled.unwrap_or_else(|| drive_one_frame(&mut app, &probe));
    zoom_peak_vram = zoom_peak_vram.max(settle_tel.stats.resident_bytes);
    let (zp50, zp95, zmax) = percentiles(&zoom_total);
    let (zpp50, _, _) = percentiles(&zoom_paint);
    println!(
        "  Zoom 1→4x (60f):  total p50={zp50:.2}ms p95={zp95:.2}ms max={zmax:.2}ms | paint p50={zpp50:.2}ms | Δstyle={} Δlayout={} | midRefreshes={zoom_captures} settleCaptures={} settleMs={:.2}ms peakVRAM={:.2}MiB",
        last_zoom.style_passes - zoom_before.style_passes,
        last_zoom.relayouts - zoom_before.relayouts,
        settle_tel.surface_captures,
        settle_tel.wall_us as f64 / 1000.0,
        zoom_peak_vram as f64 / (1024.0 * 1024.0),
    );
    assert_eq!(last_zoom.style_passes, zoom_before.style_passes, "zoom must trigger 0 Stylo restyles");
    assert_eq!(last_zoom.relayouts, zoom_before.relayouts, "zoom must trigger 0 Taffy relayouts");
    if cache_enabled {
        assert!(zoom_captures >= 1, "1x->4x sweep must trigger >2x intermediate crisp refresh");
        assert!(settle_tel.surface_captures > 0, "140ms post-zoom settle must re-rasterize crisp tiles");
    }
    assert!(zoom_peak_vram <= SURFACE_CACHE_BUDGET_BYTES, "zoom VRAM exceeded 192 MiB");

    // 3. Reset to 1.0x and measure continuous move-artboards (60 frames dragging board 0)
    dom.set_transform_override(nodes.stage, TransformOverride::new(0.0, 0.0, 1.0));
    app.advance(Duration::from_millis(150));
    let move_before = drive_one_frame(&mut app, &probe);
    let mut move_total = Vec::with_capacity(60);
    let mut last_move = move_before;
    for i in 1..=60u32 {
        dom.set_transform_override(
            nodes.artboards[0],
            TransformOverride::new((i as f32) * 2.5, (i as f32) * 1.5, 1.0),
        );
        app.advance(Duration::from_millis(8));
        let tel = drive_one_frame(&mut app, &probe);
        move_total.push(tel.wall_us);
        last_move = tel;
    }
    let (mp50, mp95, mmax) = percentiles(&move_total);
    println!(
        "  Move-Board (60f): total p50={mp50:.2}ms p95={mp95:.2}ms max={mmax:.2}ms | Δstyle={} Δlayout={}",
        last_move.style_passes - move_before.style_passes,
        last_move.relayouts - move_before.relayouts,
    );
    assert_eq!(last_move.style_passes, move_before.style_passes, "move-artboards must trigger 0 Stylo restyles");
    assert_eq!(last_move.relayouts, move_before.relayouts, "move-artboards must trigger 0 Taffy relayouts");

    // 4. High-Zoom (4x -> 16x) Tiled Inspection + Off-Overscan Eviction (cached mode)
    if cache_enabled {
        dom.set_transform_override(nodes.artboards[0], None);
        let mut hz_total = Vec::with_capacity(60);
        let mut hz_peak_vram = 0u64;
        let mut hz_max_tiles = 0u32;
        let mut last_hz = last_move;
        for i in 0..60u32 {
            let z = 4.0 + ((i % 30) as f32) * (12.0 / 29.0);
            let pan_x = -((i as f32) * 18.0);
            let pan_y = -((i as f32) * 12.0);
            dom.set_transform_override(nodes.stage, TransformOverride::new(pan_x, pan_y, z));
            app.advance(Duration::from_millis(8));
            let tel = drive_one_frame(&mut app, &probe);
            hz_total.push(tel.wall_us);
            hz_peak_vram = hz_peak_vram.max(tel.stats.resident_bytes);
            hz_max_tiles = hz_max_tiles.max(tel.stats.resident_tiles);
            last_hz = tel;
        }
        // Settle at 16x zoom!
        dom.set_transform_override(nodes.stage, TransformOverride::new(-320.0, -320.0, 16.0));
        app.advance(Duration::from_millis(150));
        let settle_16x = drive_one_frame(&mut app, &probe);
        hz_peak_vram = hz_peak_vram.max(settle_16x.stats.resident_bytes);
        let (hp50, hp95, hmax) = percentiles(&hz_total);
        println!(
            "  HighZoom 4→16x:   total p50={hp50:.2}ms p95={hp95:.2}ms max={hmax:.2}ms | 16x settle={:.2}ms tiles={} evictions={} peakVRAM={:.2}MiB (cap 192MiB)",
            settle_16x.wall_us as f64 / 1000.0,
            hz_max_tiles.max(settle_16x.stats.resident_tiles),
            settle_16x.stats.evictions,
            hz_peak_vram as f64 / (1024.0 * 1024.0),
        );
        assert_eq!(last_hz.style_passes, last_move.style_passes);
        assert!(hz_peak_vram <= SURFACE_CACHE_BUDGET_BYTES, "high-zoom VRAM exceeded 192 MiB");

        // 5. Continuous Artboard Resize Drag (cache bypass -> live Taffy reflow, 30 frames)
        dom.set_transform_override(nodes.stage, TransformOverride::new(0.0, 0.0, 1.0));
        dom.set_surface_cache(nodes.artboards[0], false);
        app.advance(Duration::from_millis(150));
        let resize_before = drive_one_frame(&mut app, &probe);
        let mut resize_total = Vec::with_capacity(30);
        let mut last_resize = resize_before;
        for i in 1..=30u32 {
            let w = 360 + i * 4;
            let h = 460 + i * 2;
            dom.set_style_text(
                nodes.artboards[0],
                Some(&format!("left: 20px; top: 20px; width: {w}px; height: {h}px;")),
            );
            app.advance(Duration::from_millis(16));
            let tel = drive_one_frame(&mut app, &probe);
            resize_total.push(tel.wall_us);
            last_resize = tel;
        }
        let (rp50, rp95, rmax) = percentiles(&resize_total);
        println!(
            "  Resize (30f):     total p50={rp50:.2}ms p95={rp95:.2}ms max={rmax:.2}ms | Δrelayouts={} (live Taffy reflow)",
            last_resize.relayouts - resize_before.relayouts,
        );
        assert!(last_resize.relayouts > resize_before.relayouts, "resize must run live Taffy reflow");
    }
}

fn build_parity_tree(cx: &mut BuildCx<'_>, cache_enabled: bool) -> (RootNode, NodeId, NodeId) {
    let dom = cx.dom_handle();
    let viewport = dom.create_element(ElementName::new("div"));
    dom.toggle_class(viewport, ClassName::new("viewport"), true);

    let stage = dom.create_element(ElementName::new("div"));
    dom.toggle_class(stage, ClassName::new("stage"), true);
    dom.insert(viewport, stage, None);

    let board = dom.create_element(ElementName::new("div"));
    dom.toggle_class(board, ClassName::new("parity-board"), true);
    if cache_enabled {
        dom.set_surface_cache(board, true);
    }
    dom.insert(stage, board, None);

    let shadow_box = dom.create_element(ElementName::new("div"));
    dom.toggle_class(shadow_box, ClassName::new("parity-shadow-box"), true);
    dom.insert(board, shadow_box, None);

    let glass = dom.create_element(ElementName::new("div"));
    dom.toggle_class(glass, ClassName::new("parity-glass"), true);
    dom.insert(board, glass, None);

    (RootNode(viewport), stage, board)
}

#[test]
#[ignore = "release GPU performance benchmark (run with --release -- --ignored --nocapture)"]
fn phase1_release_gpu_benchmarks_and_parity() {
    run_scene_benchmark("Mixed 1,202 nodes (36 blur)", false, false);
    run_scene_benchmark("Mixed 1,202 nodes (36 blur)", false, true);
    run_scene_benchmark("All-Blur 1,202 nodes (132 blur)", true, false);
    run_scene_benchmark("All-Blur 1,202 nodes (132 blur)", true, true);

    // Post-settle GPU pixel parity at fractional DPR 1.75 + >2x zoom + DPI change 1.75 -> 2.0!
    let make_pair = |scale: f64, cache_enabled: bool| {
        let ids: Rc<RefCell<Option<(NodeId, NodeId)>>> = Rc::new(RefCell::new(None));
        let ids_c = Rc::clone(&ids);
        let (app, counters, probe, _) = spawn_bench_app(700, 525, scale, true, move |cx| {
            let (root, stage, board) = build_parity_tree(cx, cache_enabled);
            *ids_c.borrow_mut() = Some((stage, board));
            root
        });
        let (stage, board) = ids.borrow().expect("parity ids");
        (app, counters, probe, stage, board)
    };

    let (mut direct_app, direct_c, direct_p, direct_stage, _) = make_pair(1.75, false);
    let (mut cached_app, cached_c, cached_p, cached_stage, _) = make_pair(1.75, true);

    let capture_both = |d_app: &mut Harness<Runtime>,
                        c_app: &mut Harness<Runtime>,
                        d_c: &Rc<RefCell<SharedCounters>>,
                        c_c: &Rc<RefCell<SharedCounters>>,
                        d_p: &ProbeRecorder,
                        c_p: &ProbeRecorder| {
        d_c.borrow_mut().capture_next = true;
        c_c.borrow_mut().capture_next = true;
        drive_one_frame(d_app, d_p);
        drive_one_frame(c_app, c_p);
        let dp = d_c.borrow_mut().last_pixels.take().expect("direct pixels");
        let cp = c_c.borrow_mut().last_pixels.take().expect("cached pixels");
        dp.max_difference(&cp)
    };

    // Case 1: Fractional DPR 1.75 pan
    direct_app.app().windows()[0].dom().set_transform_override(direct_stage, TransformOverride::new(27.5, 19.25, 1.0));
    cached_app.app().windows()[0].dom().set_transform_override(cached_stage, TransformOverride::new(27.5, 19.25, 1.0));
    direct_app.advance(Duration::from_millis(16));
    cached_app.advance(Duration::from_millis(16));
    let pan_diff = capture_both(&mut direct_app, &mut cached_app, &direct_c, &cached_c, &direct_p, &cached_p);

    // Case 2: >2x zoom (1.0 -> 2.4x) + 140ms settle
    direct_app.app().windows()[0].dom().set_transform_override(direct_stage, TransformOverride::new(12.0, 8.0, 2.4));
    cached_app.app().windows()[0].dom().set_transform_override(cached_stage, TransformOverride::new(12.0, 8.0, 2.4));
    direct_app.advance(Duration::from_millis(16));
    cached_app.advance(Duration::from_millis(16));
    drive_one_frame(&mut direct_app, &direct_p);
    drive_one_frame(&mut cached_app, &cached_p);
    direct_app.advance(Duration::from_millis(150));
    cached_app.advance(Duration::from_millis(150));
    let zoom_diff = capture_both(&mut direct_app, &mut cached_app, &direct_c, &cached_c, &direct_p, &cached_p);

    // Case 3: Dynamic DPI change (1.75 -> 2.0)
    for app in [&mut direct_app, &mut cached_app] {
        app.deliver_to_first(SurfaceEvent::ScaleFactorChanged {
            scale_factor: 2.0,
            size: Size::new(DevicePx(800.0), DevicePx(600.0)),
        });
        app.settle(4);
    }
    let dpi_diff = capture_both(&mut direct_app, &mut cached_app, &direct_c, &cached_c, &direct_p, &cached_p);

    println!(
        "\n=== [GPU Pixel Parity (Direct vs Cached)] dpr1.75_pan={pan_diff} LSB | zoom_2.4x_settled={zoom_diff} LSB | dpi_1.75->2.0={dpi_diff} LSB ==="
    );
    assert!(pan_diff <= 2, "fractional DPR 1.75 pan parity diff {pan_diff} > 2 LSB");
    assert!(zoom_diff <= 2, "settled 2.4x zoom parity diff {zoom_diff} > 2 LSB");
    assert!(dpi_diff <= 2, "DPI 1.75->2.0 change parity diff {dpi_diff} > 2 LSB");
}
