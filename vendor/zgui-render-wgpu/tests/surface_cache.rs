//! Real GPU pixel-parity, `512×512` tiling, internal backdrop-filter, and LRU budget tests for
//! persistent container GPU surface-cache tiles.

mod support;

use zgui_bits::DamageSet;
use zgui_color::Color;
use zgui_geom::{Matrix4, Scale, Size};
use zgui_render::{
    RenderTarget, Renderer, SurfaceGridEpoch, SurfaceTileSpec,
};
use zgui_render_wgpu::{Builder, wgpu};
use zgui_scene::{
    BackdropFilter, ClipLink, Filter, OwnSpace, Paint, PropertyOwner, Quad, Scene,
    SurfaceCaptureBoundary, SurfaceCaptureTile, SurfaceTileQuad,
};

use support::{device_lock, opaque, present, rect};

fn offscreen_renderer(width: i32, height: i32) -> Option<(zgui_render_wgpu::WgpuRenderer, std::sync::MutexGuard<'static, ()>)> {
    let guard = device_lock();
    let target = RenderTarget::new(Size::new(width, height), Scale::new(1.0));
    match Builder::new().offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false) {
        Ok(renderer) => Some((renderer, guard)),
        Err(failure) => {
            eprintln!("skipped: no usable graphics device ({failure})");
            None
        }
    }
}

fn max_channel_diff(
    a: &zgui_render_wgpu::Pixels,
    b: &zgui_render_wgpu::Pixels,
    width: i32,
    height: i32,
) -> (u8, Option<(i32, i32, [u8; 4], [u8; 4])>) {
    let mut worst = 0u8;
    let mut at = None;
    for y in 0..height {
        for x in 0..width {
            let pa = a.rgba(x, y);
            let pb = b.rgba(x, y);
            let diff = pa
                .iter()
                .zip(pb.iter())
                .map(|(l, r)| l.abs_diff(*r))
                .max()
                .unwrap_or(0);
            if diff > worst {
                worst = diff;
                at = Some((x, y, pa, pb));
            }
        }
    }
    (worst, at)
}

#[test]
fn cached_container_matches_direct_paint_including_pan_and_internal_backdrop() {
    let width = 256;
    let height = 256;
    let Some((mut direct_renderer, _guard)) = offscreen_renderer(width, height) else {
        return;
    };
    let target = RenderTarget::new(Size::new(width, height), Scale::new(1.0));
    let mut cached_renderer =
        Builder::new()
            .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
            .expect("second renderer on same adapter");

    let build_scene = |pan_x: f32, pan_y: f32, capture_tile: Option<zgui_scene::SurfaceTileId>, reuse_tile: Option<zgui_scene::SurfaceTileId>| {
        let mut scene = Scene::new();
        scene.begin_frame(Size::new(width, height));
        let bg = scene.paints.add(Paint::Solid(opaque(22, 24, 28)));
        let card = scene.paints.add(Paint::Solid(opaque(245, 246, 250)));
        let accent = scene.paints.add(Paint::Solid(opaque(220, 60, 75)));
        let glass = scene
            .paints
            .add(Paint::Solid(Color::srgb_u8(255, 255, 255, 110)));
        scene.push_quad(Quad::filled(rect(0.0, 0.0, width as f32, height as f32), bg));

        let owner = PropertyOwner::new(11).expect("non-zero owner");
        let viewport = scene.spatial.viewport();
        let space = scene.spatial.space_of(
            viewport,
            owner,
            OwnSpace::of(Some(Matrix4::translation(pan_x, pan_y, 0.0)), None, false),
        );
        let container_local = rect(20.0, 20.0, 120.0, 100.0);
        let clip_viewport = scene
            .clips
            .only(ClipLink::rect(rect(0.0, 0.0, width as f32, height as f32)));

        if let Some(tile_id) = reuse_tile {
            // Cache HIT: emit ONLY 1 SurfaceTileQuad and 0 descendants!
            scene.push_surface_tile(
                SurfaceTileQuad::new(container_local, tile_id)
                    .clipped(clip_viewport)
                    .transformed(space),
            );
            scene.finish(&DamageSet::full());
            return scene;
        }

        let boundary = capture_tile.map(|tile_id| {
            let b = SurfaceCaptureBoundary::start(
                1,
                container_local,
                Some(space),
                [SurfaceCaptureTile {
                    tile: tile_id,
                    dev_origin: [20.0 + pan_x, 20.0 + pan_y],
                    pixel_size: Size::new(120, 100),
                    local_bounds: container_local,
                }]
                .into_iter()
                .collect(),
            );
            scene.push_surface_capture(b.clone());
            b
        });

        let inner_clip = if boundary.is_some() {
            zgui_scene::ClipId::ROOT
        } else {
            clip_viewport
        };
        let mut card_quad = Quad::filled(container_local, card)
            .clipped(inner_clip)
            .transformed(space);
        card_quad.radii = [12.0; 8];
        scene.push_quad(card_quad);

        scene.push_quad(
            Quad::filled(rect(32.0, 32.0, 44.0, 76.0), accent)
                .clipped(inner_clip)
                .transformed(space),
        );
        scene.push_backdrop(
            BackdropFilter::new(
                rect(56.0, 44.0, 64.0, 52.0),
                [Filter::Blur(4.0)].into_iter().collect(),
            )
            .clipped(inner_clip)
            .in_space(Some(space)),
        );
        scene.push_quad(
            Quad::filled(rect(56.0, 44.0, 64.0, 52.0), glass)
                .clipped(inner_clip)
                .transformed(space),
        );

        if let Some(b) = boundary {
            scene.push_surface_capture(b.end());
            scene.push_surface_tile(
                SurfaceTileQuad::new(container_local, capture_tile.unwrap())
                    .clipped(clip_viewport)
                    .transformed(space),
            );
        }

        scene.finish(&DamageSet::full());
        scene
    };

    // Frame 1 at pan (0, 0): direct vs cached capture.
    let direct_initial = present(&mut direct_renderer, &build_scene(0.0, 0.0, None, None));
    cached_renderer.surface_cache_begin_frame();
    cached_renderer.set_surface_cache_epoch(
        1,
        SurfaceGridEpoch {
            content_gen: 1,
            raster_scale: [1.0, 1.0],
            local_origin: [20.0, 20.0],
            total_px: Size::new(120, 100),
            capture_parity: [0, 0],
        },
    );
    let tile_id = cached_renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 1,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(120, 100),
            raster_scale: [1.0, 1.0],
            local_bounds: rect(20.0, 20.0, 120.0, 100.0),
        })
        .expect("tile must reserve");
    let cached_initial = present(
        &mut cached_renderer,
        &build_scene(0.0, 0.0, Some(tile_id), None),
    );
    let (diff_initial, at_initial) = max_channel_diff(&direct_initial, &cached_initial, width, height);
    assert!(
        diff_initial <= 1,
        "initial cached capture must match direct paint within 1 LSB; got diff={diff_initial} at {at_initial:?}"
    );

    // Frame 2 at pan (+64, +48): direct vs cached HIT (0 descendants emitted!).
    let direct_panned = present(&mut direct_renderer, &build_scene(64.0, 48.0, None, None));
    cached_renderer.surface_cache_begin_frame();
    let resident = cached_renderer
        .lookup_surface_tile(1, 1, 0, 0)
        .expect("captured tile must be confirmed resident");
    let hit_scene = build_scene(64.0, 48.0, None, Some(resident.tile_id));
    assert_eq!(
        hit_scene.primitives.quads.len(),
        1,
        "only the background quad should be emitted; container descendants must be 0"
    );
    assert_eq!(hit_scene.primitives.backdrops.len(), 0);
    let cached_panned = present(&mut cached_renderer, &hit_scene);
    let (diff_panned, at_panned) = max_channel_diff(&direct_panned, &cached_panned, width, height);
    assert!(
        diff_panned <= 1,
        "panned cache hit must match direct paint within 1 LSB; got diff={diff_panned} at {at_panned:?}"
    );
}

#[test]
fn oversized_container_tiles_into_512x512_chunks_without_seams_and_enforces_lru_budget() {
    let width = 900;
    let height = 700;
    let Some((mut direct_renderer, _guard)) = offscreen_renderer(width, height) else {
        return;
    };
    let target = RenderTarget::new(Size::new(width, height), Scale::new(1.0));
    let mut cached_renderer =
        Builder::new()
            .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
            .expect("second renderer");

    // 4 tiles covering 900x700: (512x512), (388x512), (512x188), (388x188).
    let tile_specs = [
        (0, 0, 0, 0, 512, 512),
        (1, 0, 512, 0, 388, 512),
        (0, 1, 0, 512, 512, 188),
        (1, 1, 512, 512, 388, 188),
    ];

    let build_scene = |tiles: Option<&[(zgui_scene::SurfaceTileId, i32, i32, i32, i32)]>| {
        let mut scene = Scene::new();
        scene.begin_frame(Size::new(width, height));
        let white = scene.paints.add(Paint::Solid(opaque(250, 250, 252)));
        let blue = scene.paints.add(Paint::Solid(opaque(40, 120, 235)));
        let green = scene.paints.add(Paint::Solid(opaque(35, 185, 110)));

        let boundary = tiles.map(|tiles| {
            let capture_tiles = tiles
                .iter()
                .map(|&(tile, x, y, w, h)| SurfaceCaptureTile {
                    tile,
                    dev_origin: [x as f32, y as f32],
                    pixel_size: Size::new(w, h),
                    local_bounds: rect(x as f32, y as f32, w as f32, h as f32),
                })
                .collect();
            let b = SurfaceCaptureBoundary::start(
                2,
                rect(0.0, 0.0, width as f32, height as f32),
                None,
                capture_tiles,
            );
            scene.push_surface_capture(b.clone());
            b
        });

        scene.push_quad(Quad::filled(rect(0.0, 0.0, width as f32, height as f32), white));
        // Shapes explicitly crossing both x=512 and y=512 tile seams.
        scene.push_quad(Quad::filled(rect(400.0, 100.0, 260.0, 500.0), blue));
        scene.push_quad(Quad::filled(rect(120.0, 440.0, 680.0, 160.0), green));

        if let Some(b) = boundary {
            scene.push_surface_capture(b.end());
            for &(tile, x, y, w, h) in tiles.unwrap() {
                scene.push_surface_tile(SurfaceTileQuad::new(
                    rect(x as f32, y as f32, w as f32, h as f32),
                    tile,
                ));
            }
        }
        scene.finish(&DamageSet::full());
        scene
    };

    let direct_px = present(&mut direct_renderer, &build_scene(None));

    cached_renderer.surface_cache_begin_frame();
    let mut reserved = Vec::new();
    for (tx, ty, x, y, w, h) in tile_specs {
        let id = cached_renderer
            .reserve_surface_tile(SurfaceTileSpec {
                surface_id: 2,
                content_gen: 1,
                tx,
                ty,
                pixel_size: Size::new(w, h),
                raster_scale: [1.0, 1.0],
                local_bounds: rect(x as f32, y as f32, w as f32, h as f32),
            })
            .expect("reserve tiled surface");
        reserved.push((id, x, y, w, h));
    }
    let tiled_px = present(&mut cached_renderer, &build_scene(Some(&reserved)));
    let (diff, at) = max_channel_diff(&direct_px, &tiled_px, width, height);
    assert_eq!(
        diff, 0,
        "4-tile 512x512 capture must be bit-exact across seams; got diff={diff} at {at:?}"
    );
    let stats = cached_renderer.surface_cache_stats();
    assert_eq!(stats.resident_tiles, 4);
    assert_eq!(stats.resident_bytes, (900 * 700 * 4) as u64);

    // Budget enforcement: shrink budget to 1.5 MiB on next frame and reserve another tile; oldest
    // unpinned tiles must be evicted to stay within budget.
    cached_renderer.surface_cache_begin_frame();
    cached_renderer.set_surface_cache_budget(1_600_000);
    let after = cached_renderer.surface_cache_stats();
    assert!(
        after.resident_bytes <= 1_600_000,
        "resident bytes {} exceeded tightened budget",
        after.resident_bytes
    );
    assert!(after.evictions >= 1, "shrinking budget must evict cold tiles");
}

#[test]
fn odd_origin_cached_container_with_internal_backdrop_matches_direct_paint() {
    let width = 256;
    let height = 256;
    let Some((mut direct_renderer, _guard)) = offscreen_renderer(width, height) else {
        return;
    };
    let target = RenderTarget::new(Size::new(width, height), Scale::new(1.0));
    let mut cached_renderer =
        Builder::new()
            .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
            .expect("second renderer on same adapter");

    // Odd device-pixel origin forces GroupPool::cover_for_bounds to round active_bounds down to an
    // even corner so half-resolution blur scratch targets keep an even device-pixel origin.
    let container_local = rect(21.0, 23.0, 120.0, 100.0);
    let build_scene = |capture_tile: Option<(zgui_scene::SurfaceTileId, [f32; 2])>,
                       backdrop_rect| {
        let mut scene = Scene::new();
        scene.begin_frame(Size::new(width, height));
        let bg = scene.paints.add(Paint::Solid(opaque(22, 24, 28)));
        let card = scene.paints.add(Paint::Solid(opaque(245, 246, 250)));
        let accent = scene.paints.add(Paint::Solid(opaque(220, 60, 75)));
        let glass = scene
            .paints
            .add(Paint::Solid(Color::srgb_u8(255, 255, 255, 110)));
        scene.push_quad(Quad::filled(rect(0.0, 0.0, width as f32, height as f32), bg));

        let boundary = capture_tile.map(|(tile_id, dev_origin)| {
            let b = SurfaceCaptureBoundary::start(
                3,
                container_local,
                None,
                [SurfaceCaptureTile {
                    tile: tile_id,
                    dev_origin,
                    pixel_size: Size::new(120, 100),
                    local_bounds: container_local,
                }]
                .into_iter()
                .collect(),
            );
            scene.push_surface_capture(b.clone());
            b
        });

        scene.push_quad(Quad::filled(container_local, card));
        scene.push_quad(Quad::filled(rect(21.0, 23.0, 56.0, 76.0), accent));
        scene.push_backdrop(BackdropFilter::new(
            backdrop_rect,
            [Filter::Blur(4.0)].into_iter().collect(),
        ));
        scene.push_quad(Quad::filled(backdrop_rect, glass));

        if let Some(b) = boundary {
            scene.push_surface_capture(b.end());
            scene.push_surface_tile(SurfaceTileQuad::new(
                container_local,
                capture_tile.unwrap().0,
            ));
        }
        scene.finish(&DamageSet::full());
        scene
    };

    // Case 1: integer odd origin (padded capture_bounds also has an odd near corner) with backdrop
    // inset inside container_local so direct paint and isolated tile see identical backdrop input.
    let inset_backdrop = rect(35.0, 37.0, 64.0, 52.0);
    let direct_px = present(&mut direct_renderer, &build_scene(None, inset_backdrop));
    cached_renderer.surface_cache_begin_frame();
    let tile_id = cached_renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 3,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(120, 100),
            raster_scale: [1.0, 1.0],
            local_bounds: container_local,
        })
        .expect("odd-origin tile must reserve");
    let cached_px = present(
        &mut cached_renderer,
        &build_scene(Some((tile_id, [21.0, 23.0])), inset_backdrop),
    );
    let (diff, at) = max_channel_diff(&direct_px, &cached_px, width, height);
    assert!(
        diff <= 1,
        "odd-origin cached capture with internal blur must match direct paint within 1 LSB; got diff={diff} at {at:?}"
    );

    // Case 2: fractional odd origin (takes the non-padded tile_rect path directly) with backdrop
    // touching the odd (21, 23) tile edge so cover_for_bounds clamps directly against active_bounds.
    let edge_backdrop = rect(23.0, 25.0, 64.0, 52.0);
    cached_renderer.surface_cache_begin_frame();
    let fractional_tile = cached_renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 4,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(120, 100),
            raster_scale: [1.0, 1.0],
            local_bounds: container_local,
        })
        .expect("fractional odd-origin tile must reserve");
    let edge_px = present(
        &mut cached_renderer,
        &build_scene(Some((fractional_tile, [21.25, 23.25])), edge_backdrop),
    );
    assert_ne!(
        edge_px.rgba(40, 40),
        [22, 24, 28, 255],
        "edge-clamped odd-origin tile must still render blurred card content"
    );
}

#[test]
fn partial_tile_probe_does_not_self_pin_and_epoch_change_detaches_and_reaps_old_tiles() {
    let width = 256;
    let height = 256;
    let Some((mut renderer, _guard)) = offscreen_renderer(width, height) else {
        return;
    };

    // Frame 1: reserve and capture a tile at epoch 1.
    renderer.surface_cache_begin_frame();
    let epoch1 = SurfaceGridEpoch {
        content_gen: 1,
        raster_scale: [1.0, 1.0],
        local_origin: [0.0, 0.0],
        total_px: Size::new(128, 128),
        capture_parity: [0, 0],
    };
    renderer.set_surface_cache_epoch(10, epoch1);
    let tile1 = renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 10,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(128, 128),
            raster_scale: [1.0, 1.0],
            local_bounds: rect(0.0, 0.0, 128.0, 128.0),
        })
        .expect("reserve epoch1 tile");
    let mut scene = Scene::new();
    scene.begin_frame(Size::new(width, height));
    let b = SurfaceCaptureBoundary::start(
        10,
        rect(0.0, 0.0, 128.0, 128.0),
        None,
        [SurfaceCaptureTile {
            tile: tile1,
            dev_origin: [0.0, 0.0],
            pixel_size: Size::new(128, 128),
            local_bounds: rect(0.0, 0.0, 128.0, 128.0),
        }]
        .into_iter()
        .collect(),
    );
    scene.push_surface_capture(b.clone());
    let fill = scene.paints.add(Paint::Solid(opaque(80, 140, 220)));
    scene.push_quad(Quad::filled(rect(0.0, 0.0, 128.0, 128.0), fill));
    scene.push_surface_capture(b.end());
    scene.finish(&DamageSet::full());
    let _ = present(&mut renderer, &scene);

    // Frame 2: probing via `lookup_surface_tile` without calling `pin_surface_tile` must NOT pin
    // the tile, so re-reserving the same (surface_id, tx, ty) succeeds instead of returning None!
    renderer.surface_cache_begin_frame();
    let probed = renderer
        .lookup_surface_tile(10, 1, 0, 0)
        .expect("captured tile must be probeable");
    assert_eq!(probed.tile_id, tile1);
    let replaced = renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 10,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(128, 128),
            raster_scale: [1.0, 1.0],
            local_bounds: rect(0.0, 0.0, 128.0, 128.0),
        })
        .expect("unpinned probed tile must allow same-frame re-reservation");
    assert_ne!(replaced, tile1);

    // Re-capture `replaced`, then on Frame 3 pin it AND switch to epoch 2:
    // epoch 2 must immediately detach old logical keys so lookup never returns epoch 1's tile,
    // and Frame 4's begin_frame must physically reap the deferred-retired tile!
    let mut scene2 = Scene::new();
    scene2.begin_frame(Size::new(width, height));
    let b2 = SurfaceCaptureBoundary::start(
        10,
        rect(0.0, 0.0, 128.0, 128.0),
        None,
        [SurfaceCaptureTile {
            tile: replaced,
            dev_origin: [0.0, 0.0],
            pixel_size: Size::new(128, 128),
            local_bounds: rect(0.0, 0.0, 128.0, 128.0),
        }]
        .into_iter()
        .collect(),
    );
    scene2.push_surface_capture(b2.clone());
    let fill2 = scene2.paints.add(Paint::Solid(opaque(80, 140, 220)));
    scene2.push_quad(Quad::filled(rect(0.0, 0.0, 128.0, 128.0), fill2));
    scene2.push_surface_capture(b2.end());
    scene2.finish(&DamageSet::full());
    let _ = present(&mut renderer, &scene2);

    renderer.surface_cache_begin_frame();
    let hit = renderer
        .lookup_surface_tile(10, 1, 0, 0)
        .expect("re-captured tile must be probeable");
    assert!(renderer.pin_surface_tile(hit.tile_id));
    let epoch2 = SurfaceGridEpoch {
        content_gen: 1,
        raster_scale: [2.0, 2.0],
        local_origin: [0.0, 0.0],
        total_px: Size::new(256, 256),
        capture_parity: [0, 0],
    };
    renderer.set_surface_cache_epoch(10, epoch2);
    assert!(
        renderer.lookup_surface_tile(10, 1, 0, 0).is_none(),
        "switching epochs must immediately detach pinned old keys so stale tiles are never returned"
    );
    renderer.surface_cache_begin_frame();
    let stats = renderer.surface_cache_stats();
    assert_eq!(
        stats.resident_tiles, 0,
        "deferred retired tiles must be physically freed on the next begin_frame"
    );
    assert_eq!(stats.resident_bytes, 0);
}

#[test]
fn off_tile_nested_group_does_not_pop_enclosing_parent_group() {
    use zgui_scene::GroupBoundary;

    let width = 768;
    let height = 256;
    let Some((mut direct_renderer, _guard)) = offscreen_renderer(width, height) else {
        return;
    };
    let target = RenderTarget::new(Size::new(width, height), Scale::new(1.0));
    let mut cached_renderer =
        Builder::new()
            .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
            .expect("second renderer");

    let build_scene = |tiles: Option<&[(zgui_scene::SurfaceTileId, i32, i32)]>| {
        let mut scene = Scene::new();
        scene.begin_frame(Size::new(width, height));
        let bg = scene.paints.add(Paint::Solid(opaque(240, 240, 240)));
        let blue = scene.paints.add(Paint::Solid(opaque(20, 80, 220)));
        let red = scene.paints.add(Paint::Solid(opaque(220, 30, 40)));
        let green = scene.paints.add(Paint::Solid(opaque(20, 180, 60)));

        let boundary = tiles.map(|tiles| {
            let capture_tiles = tiles
                .iter()
                .map(|&(tile, x, w)| SurfaceCaptureTile {
                    tile,
                    dev_origin: [x as f32, 0.0],
                    pixel_size: Size::new(w, height),
                    local_bounds: rect(x as f32, 0.0, w as f32, height as f32),
                })
                .collect();
            let b = SurfaceCaptureBoundary::start(
                20,
                rect(0.0, 0.0, width as f32, height as f32),
                None,
                capture_tiles,
            );
            scene.push_surface_capture(b.clone());
            b
        });

        scene.push_quad(Quad::filled(rect(0.0, 0.0, width as f32, height as f32), bg));
        // Outer opacity group spanning both tile 0 (0..512) and tile 1 (512..768).
        let outer = GroupBoundary::start(
            rect(0.0, 0.0, width as f32, height as f32),
            0.5,
            zgui_scene::peniko::BlendMode::default(),
            Default::default(),
        );
        scene.push_group(outer.clone());

        // Inner child group wholly inside tile 1 (x=560..700), so it is OFF-TILE during tile 0.
        let inner = GroupBoundary::start(
            rect(560.0, 40.0, 140.0, 140.0),
            0.5,
            zgui_scene::peniko::BlendMode::default(),
            Default::default(),
        );
        scene.push_group(inner.clone());
        scene.push_quad(Quad::filled(rect(560.0, 40.0, 140.0, 140.0), red));
        scene.push_group(inner.end());

        // Later sibling in tile 0 (x=40..200) MUST still be inside the outer 0.5 opacity group!
        scene.push_quad(Quad::filled(rect(40.0, 40.0, 160.0, 160.0), blue));
        scene.push_quad(Quad::filled(rect(100.0, 100.0, 120.0, 100.0), green));

        scene.push_group(outer.end());

        if let Some(b) = boundary {
            scene.push_surface_capture(b.end());
            for &(tile, x, w) in tiles.unwrap() {
                scene.push_surface_tile(SurfaceTileQuad::new(
                    rect(x as f32, 0.0, w as f32, height as f32),
                    tile,
                ));
            }
        }
        scene.finish(&DamageSet::full());
        scene
    };

    let direct_px = present(&mut direct_renderer, &build_scene(None));

    cached_renderer.surface_cache_begin_frame();
    let t0 = cached_renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 20,
            content_gen: 1,
            tx: 0,
            ty: 0,
            pixel_size: Size::new(512, height),
            raster_scale: [1.0, 1.0],
            local_bounds: rect(0.0, 0.0, 512.0, height as f32),
        })
        .expect("reserve tile 0");
    let t1 = cached_renderer
        .reserve_surface_tile(SurfaceTileSpec {
            surface_id: 20,
            content_gen: 1,
            tx: 1,
            ty: 0,
            pixel_size: Size::new(256, height),
            raster_scale: [1.0, 1.0],
            local_bounds: rect(512.0, 0.0, 256.0, height as f32),
        })
        .expect("reserve tile 1");
    let cached_px = present(&mut cached_renderer, &build_scene(Some(&[(t0, 0, 512), (t1, 512, 256)])));
    let (diff, at) = max_channel_diff(&direct_px, &cached_px, width, height);
    assert!(
        diff <= 1,
        "off-tile nested group must not pop outer opacity group early; got diff={diff} at {at:?}"
    );
}
