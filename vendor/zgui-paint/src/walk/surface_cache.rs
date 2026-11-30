//! Container GPU surface-cache oracle, eligibility checks, and `512×512` tile planning.

use smallvec::SmallVec;
use zgui_dom::NodeKey;
use zgui_geom::{Affine2, Device, DevicePx, Edges, Point, Rect, Size};
use zgui_layout::{Fragment, FragmentFlags};
use zgui_render::{
    SURFACE_TILE_SIZE, SurfaceGridEpoch, SurfaceTileInfo, SurfaceTileSpec,
};
use zgui_scene::{SurfaceCaptureTile, SurfaceTileId};

use crate::lower::PaintStyle;

/// Minimum scale ratio (`current_scale / cached_scale`) before triggering immediate re-raster.
pub const MIN_RESAMPLE_RATIO: f32 = 0.5;
/// Maximum scale ratio (`current_scale / cached_scale`) before triggering immediate re-raster.
pub const MAX_RESAMPLE_RATIO: f32 = 2.0;
/// Maximum number of visible tiles a single cached container may capture in one frame before
/// falling back to direct painting.
const MAX_VISIBLE_TILES_PER_CONTAINER: usize = 64;
/// Extra device-pixel read halo preserved during paint culling so downstream tile capture padding
/// (`seam_margin <= 128`) always sees neighboring primitives feeding internal blurs/backdrops.
const CAPTURE_READ_PAD_PX: f32 = 128.0;
/// Tolerance for declaring cached scale already equal to current device scale.
const SCALE_MATCH_EPSILON: f32 = 1e-3;
/// Tolerance (in device pixels) for declaring cached phase aligned to integer device pixels.
const PHASE_MATCH_EPSILON: f32 = 0.02;

/// Per-container cache query answered by the runtime for one opt-in DOM node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceCacheQuery {
    /// Stable identifier of the cached container surface (unique per living node).
    pub surface_id: u64,
    /// Monotonic content generation bumped on any subtree content mutation (never on ancestor
    /// transform changes).
    pub content_gen: u64,
    /// True when a settle-refresh timer fired so the container must re-rasterise at exact 1:1
    /// device scale/phase on this frame.
    pub force_refresh: bool,
}

/// Bridge between the paint walk and the renderer's persistent GPU surface-tile store.
pub trait SurfaceCacheOracle {
    /// Whether surface caching is active for this frame (both opt-in nodes exist and the renderer
    /// supports persistent GPU tile targets).
    fn is_enabled(&self) -> bool {
        false
    }

    /// Returns caching metadata for `node`, or `None` if `node` is not opted into surface caching.
    fn query_surface(&self, node: NodeKey) -> Option<SurfaceCacheQuery> {
        let _ = node;
        None
    }

    /// Returns the active tile-grid epoch held by the renderer for `surface_id`, if any.
    fn active_epoch(&self, surface_id: u64) -> Option<SurfaceGridEpoch> {
        let _ = surface_id;
        None
    }

    /// Installs a fresh tile-grid epoch for `surface_id`, retiring tiles from earlier epochs.
    fn set_epoch(&self, surface_id: u64, epoch: SurfaceGridEpoch) {
        let _ = (surface_id, epoch);
    }

    /// Probes a renderer-confirmed resident tile for `(surface_id, content_gen, tx, ty)` without
    /// pinning it.
    fn lookup_tile(
        &self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<SurfaceTileInfo> {
        let _ = (surface_id, content_gen, tx, ty);
        None
    }

    /// Pins a probed tile for the current frame once its coverage is accepted.
    fn pin_tile(&self, tile: SurfaceTileId) -> bool {
        let _ = tile;
        false
    }

    /// Reserves a tile texture matching `spec`, returning `None` if budget or limits refuse it.
    fn reserve_tile(&self, spec: SurfaceTileSpec) -> Option<SurfaceTileId> {
        let _ = spec;
        None
    }

    /// Immediately retires every cached tile belonging to `surface_id`.
    fn retire_surface(&self, surface_id: u64) {
        let _ = surface_id;
    }
}

/// Zero-cost default oracle when no renderer surface cache is attached.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSurfaceCache;

impl SurfaceCacheOracle for NoSurfaceCache {}

/// One tile to composite onto the parent target after a hit or capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositeTile {
    /// Renderer tile texture identifier.
    pub tile: SurfaceTileId,
    /// Container-local rectangle covered by this tile.
    pub local_bounds: Rect<DevicePx, Device>,
}

/// Result of planning visible tiles for an eligible cached container.
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceTilePlan {
    /// The container has no visible intersection with the surface this frame.
    Empty,
    /// Every visible tile is renderer-confirmed resident and valid: composite directly and skip
    /// descendant traversal.
    Hit {
        /// Tiles to composite in container-local coordinates.
        tiles: SmallVec<[CompositeTile; 4]>,
        /// Whether scale or subpixel phase drifted from 1:1 so a post-settle refresh is owed.
        settle_owed: bool,
    },
    /// One or more visible tiles are cold/stale and were reserved: capture descendants once into
    /// `capture_tiles`, then composite `composite_tiles`.
    Capture {
        /// Newly reserved tiles to render descendants into.
        capture_tiles: SmallVec<[SurfaceCaptureTile; 4]>,
        /// All visible tiles (resident hits + newly captured misses) to composite afterwards.
        composite_tiles: SmallVec<[CompositeTile; 4]>,
        /// Union of `capture_tiles` in current device pixels, used to cull descendant emission.
        capture_cull_device: Rect<DevicePx, Device>,
        /// Whether scale or phase differs from exact 1:1 (true only if reusing an existing epoch).
        settle_owed: bool,
    },
    /// Tile budget or limits prevented caching this frame: fall back cleanly to direct painting.
    FallbackDirect,
}

/// Returns whether a container with `style`, `fragment`, and resolved `affine` transform is
/// eligible for GPU surface caching without altering visual semantics.
pub fn is_surface_cache_eligible(
    style: &PaintStyle,
    fragment: &Fragment,
    affine: Affine2,
    capture_local: Rect<DevicePx, Device>,
) -> bool {
    use zgui_scene::peniko::{BlendMode, Compose, Mix};

    if !(affine.b == 0.0
        && affine.c == 0.0
        && affine.a > 0.0
        && affine.d > 0.0
        && affine.a.is_finite()
        && affine.d.is_finite()
        && affine.tx.is_finite()
        && affine.ty.is_finite())
    {
        return false;
    }
    if !(capture_local.size.width.0 > 0.0
        && capture_local.size.height.0 > 0.0
        && capture_local.origin.x.0.is_finite()
        && capture_local.origin.y.0.is_finite()
        && capture_local.size.width.0.is_finite()
        && capture_local.size.height.0.is_finite())
    {
        return false;
    }
    if style.group.blend != BlendMode::new(Mix::Normal, Compose::SrcOver)
        || !style.group.filters.is_empty()
        || !style.group.backdrop.is_empty()
        || style.shader.is_some()
        || style.clip_path.shape().is_some()
        || style.outline.is_some()
        || fragment.flags.contains(FragmentFlags::FILTERS_BACKDROP)
    {
        return false;
    }
    // Internal `backdrop-filter` or `mix-blend-mode` descendants are safe to cache only when the
    // container isolates them from whatever lies behind the container (either via explicit CSS
    // `isolation: isolate` / backdrop-root isolation, or by clipping descendants over an opaque
    // container background).
    if fragment.flags.contains(FragmentFlags::READS_BACKDROP_BELOW)
        || fragment
            .flags
            .contains(FragmentFlags::HAS_BLENDING_DESCENDANT)
    {
        let opaque_clipped = fragment.flags.contains(FragmentFlags::CLIPS_CHILDREN)
            && style.background.is_opaque();
        if !style.group.isolated && !style.group.isolates_blending && !opaque_clipped {
            return false;
        }
    }
    true
}

/// Computes visible `512×512` tiles for a cached container and resolves HIT vs CAPTURE vs FALLBACK.
pub fn plan_surface_tiles(
    oracle: &dyn SurfaceCacheOracle,
    query: SurfaceCacheQuery,
    capture_local: Rect<DevicePx, Device>,
    affine: Affine2,
    surface: Option<Rect<i32, Device>>,
    require_even_parity: bool,
) -> SurfaceTilePlan {
    let sx = affine.a;
    let sy = affine.d;
    let tx_off = affine.tx;
    let ty_off = affine.ty;

    let capture_device: Rect<DevicePx, Device> = Rect::new(
        Point::new(
            DevicePx(sx * capture_local.origin.x.0 + tx_off),
            DevicePx(sy * capture_local.origin.y.0 + ty_off),
        ),
        Size::new(
            DevicePx(sx * capture_local.size.width.0),
            DevicePx(sy * capture_local.size.height.0),
        ),
    );
    let visible_device: Rect<DevicePx, Device> = match surface {
        Some(surface) => {
            let surf: Rect<DevicePx, Device> = Rect::new(
                Point::new(
                    DevicePx(surface.origin.x as f32),
                    DevicePx(surface.origin.y as f32),
                ),
                Size::new(
                    DevicePx(surface.size.width as f32),
                    DevicePx(surface.size.height as f32),
                ),
            );
            match capture_device.intersection(surf) {
                Some(vis) if !vis.is_empty() => vis,
                _ => return SurfaceTilePlan::Empty,
            }
        }
        None => capture_device,
    };

    let visible_local: Rect<DevicePx, Device> = Rect::new(
        Point::new(
            DevicePx((visible_device.origin.x.0 - tx_off) / sx),
            DevicePx((visible_device.origin.y.0 - ty_off) / sy),
        ),
        Size::new(
            DevicePx(visible_device.size.width.0 / sx),
            DevicePx(visible_device.size.height.0 / sy),
        ),
    );
    let Some(visible_local) = visible_local.intersection(capture_local) else {
        return SurfaceTilePlan::Empty;
    };
    if visible_local.is_empty() {
        return SurfaceTilePlan::Empty;
    }

    // Attempt to reuse the active grid epoch first.
    if !query.force_refresh
        && let Some(epoch) = oracle.active_epoch(query.surface_id)
        && epoch_usable(epoch, query.content_gen, capture_local, sx, sy)
    {
        if let Some((tx_range, ty_range)) = visible_tile_ranges(epoch, visible_local) {
            let count = tile_range_count(&tx_range, &ty_range);
            if count > MAX_VISIBLE_TILES_PER_CONTAINER {
                return SurfaceTilePlan::FallbackDirect;
            }
            let scale_differs = scale_differs(sx, sy, epoch.raster_scale);
            let phase_drifted =
                phase_drifted(epoch, sx, sy, tx_off, ty_off, require_even_parity);

            let mut hits: SmallVec<[CompositeTile; 4]> = SmallVec::new();
            let mut misses: SmallVec<[(i32, i32, Size<i32, Device>, Rect<DevicePx, Device>); 4]> =
                SmallVec::new();
            let grid_eps = 0.5 / epoch.raster_scale[0].min(epoch.raster_scale[1]);

            for ty in ty_range.clone() {
                for tx in tx_range.clone() {
                    let (pixel_size, tile_local) = tile_geometry(epoch, tx, ty);
                    let required_visible = tile_local.intersection(visible_local);
                    let resident = oracle
                        .lookup_tile(query.surface_id, query.content_gen, tx, ty)
                        .filter(|info| {
                            tile_matches_epoch(info, epoch, tile_local, grid_eps)
                                && required_visible.is_none_or(|req| {
                                    covers_with_epsilon(info.valid_local, req, 0.75 / sx.min(sy))
                                })
                        });
                    if let Some(info) = resident {
                        hits.push(CompositeTile {
                            tile: info.tile_id,
                            local_bounds: info.local_bounds,
                        });
                    } else {
                        misses.push((tx, ty, pixel_size, tile_local));
                    }
                }
            }

            if misses.is_empty() {
                if hits.iter().all(|hit| oracle.pin_tile(hit.tile)) {
                    return SurfaceTilePlan::Hit {
                        tiles: hits,
                        settle_owed: scale_differs || phase_drifted,
                    };
                }
                return SurfaceTilePlan::FallbackDirect;
            }

            // If scale still matches the active epoch (pure pan brought new tile(s) into view),
            // lazily capture ONLY the missing tile(s) and reuse all resident neighbours!
            if !scale_differs {
                // Pin accepted hits first so LRU eviction during `reserve_tile` cannot evict them,
                // while rejected partial tiles remain unpinned and can be re-reserved cleanly.
                if !hits.iter().all(|hit| oracle.pin_tile(hit.tile)) {
                    return SurfaceTilePlan::FallbackDirect;
                }
                let mut capture_tiles: SmallVec<[SurfaceCaptureTile; 4]> = SmallVec::new();
                let mut composite_tiles = hits;
                let mut cull_union: Option<Rect<DevicePx, Device>> = None;
                let mut all_reserved = true;
                for (tx, ty, pixel_size, tile_local) in misses {
                    let spec = SurfaceTileSpec {
                        surface_id: query.surface_id,
                        content_gen: query.content_gen,
                        tx,
                        ty,
                        pixel_size,
                        raster_scale: epoch.raster_scale,
                        local_bounds: tile_local,
                    };
                    let Some(tile_id) = oracle.reserve_tile(spec) else {
                        all_reserved = false;
                        break;
                    };
                    let dev_origin = [
                        sx * tile_local.origin.x.0 + tx_off,
                        sy * tile_local.origin.y.0 + ty_off,
                    ];
                    let tile_dev = Rect::new(
                        Point::new(DevicePx(dev_origin[0]), DevicePx(dev_origin[1])),
                        Size::new(
                            DevicePx(pixel_size.width as f32),
                            DevicePx(pixel_size.height as f32),
                        ),
                    );
                    cull_union = Some(match cull_union {
                        Some(acc) => acc.union(tile_dev),
                        None => tile_dev,
                    });
                    capture_tiles.push(SurfaceCaptureTile {
                        tile: tile_id,
                        dev_origin,
                        pixel_size,
                        local_bounds: tile_local,
                    });
                    composite_tiles.push(CompositeTile {
                        tile: tile_id,
                        local_bounds: tile_local,
                    });
                }
                if all_reserved && let Some(capture_cull_device) = cull_union {
                    return SurfaceTilePlan::Capture {
                        capture_tiles,
                        composite_tiles,
                        capture_cull_device: capture_cull_device
                            .outset(Edges::uniform(DevicePx(CAPTURE_READ_PAD_PX))),
                        settle_owed: phase_drifted,
                    };
                }
                return SurfaceTilePlan::FallbackDirect;
            }
            // Otherwise (scale drifted AND a missing tile needs capture), fall through to start a
            // fresh uniform-scale epoch at the current `(sx, sy)` so all visible tiles agree.
        }
    }

    // Start a fresh grid epoch snapped to integer device pixels at current `(sx, sy)`.
    let dev_left = (sx * capture_local.left().0 + tx_off).floor();
    let dev_top = (sy * capture_local.top().0 + ty_off).floor();
    let dev_right = (sx * capture_local.right().0 + tx_off).ceil();
    let dev_bottom = (sy * capture_local.bottom().0 + ty_off).ceil();
    let total_w = (dev_right - dev_left).max(1.0);
    let total_h = (dev_bottom - dev_top).max(1.0);
    if !total_w.is_finite() || !total_h.is_finite() || total_w > 65536.0 || total_h > 65536.0 {
        return SurfaceTilePlan::FallbackDirect;
    }
    let epoch = SurfaceGridEpoch {
        content_gen: query.content_gen,
        raster_scale: [sx, sy],
        local_origin: [(dev_left - tx_off) / sx, (dev_top - ty_off) / sy],
        total_px: Size::new(total_w as i32, total_h as i32),
        capture_parity: [
            (dev_left as i64).rem_euclid(2) as u8,
            (dev_top as i64).rem_euclid(2) as u8,
        ],
    };
    let Some((tx_range, ty_range)) = visible_tile_ranges(epoch, visible_local) else {
        return SurfaceTilePlan::Empty;
    };
    let count = tile_range_count(&tx_range, &ty_range);
    if count == 0 || count > MAX_VISIBLE_TILES_PER_CONTAINER {
        return SurfaceTilePlan::FallbackDirect;
    }

    // Evict stale tiles from any earlier epoch first to free VRAM budget before reserving.
    oracle.set_epoch(query.surface_id, epoch);

    let mut capture_tiles: SmallVec<[SurfaceCaptureTile; 4]> = SmallVec::new();
    let mut composite_tiles: SmallVec<[CompositeTile; 4]> = SmallVec::new();
    let mut cull_union: Option<Rect<DevicePx, Device>> = None;

    for ty in ty_range {
        for tx in tx_range.clone() {
            let (pixel_size, tile_local) = tile_geometry(epoch, tx, ty);
            let spec = SurfaceTileSpec {
                surface_id: query.surface_id,
                content_gen: query.content_gen,
                tx,
                ty,
                pixel_size,
                raster_scale: epoch.raster_scale,
                local_bounds: tile_local,
            };
            let Some(tile_id) = oracle.reserve_tile(spec) else {
                return SurfaceTilePlan::FallbackDirect;
            };
            let dev_origin = [
                dev_left + (tx * SURFACE_TILE_SIZE) as f32,
                dev_top + (ty * SURFACE_TILE_SIZE) as f32,
            ];
            let tile_dev = Rect::new(
                Point::new(DevicePx(dev_origin[0]), DevicePx(dev_origin[1])),
                Size::new(
                    DevicePx(pixel_size.width as f32),
                    DevicePx(pixel_size.height as f32),
                ),
            );
            cull_union = Some(match cull_union {
                Some(acc) => acc.union(tile_dev),
                None => tile_dev,
            });
            capture_tiles.push(SurfaceCaptureTile {
                tile: tile_id,
                dev_origin,
                pixel_size,
                local_bounds: tile_local,
            });
            composite_tiles.push(CompositeTile {
                tile: tile_id,
                local_bounds: tile_local,
            });
        }
    }

    let Some(capture_cull_device) = cull_union else {
        return SurfaceTilePlan::Empty;
    };
    SurfaceTilePlan::Capture {
        capture_tiles,
        composite_tiles,
        capture_cull_device: capture_cull_device
            .outset(Edges::uniform(DevicePx(CAPTURE_READ_PAD_PX))),
        settle_owed: false,
    }
}

fn tile_matches_epoch(
    info: &SurfaceTileInfo,
    epoch: SurfaceGridEpoch,
    expected_local: Rect<DevicePx, Device>,
    eps: f32,
) -> bool {
    (info.raster_scale[0] - epoch.raster_scale[0]).abs() <= SCALE_MATCH_EPSILON
        && (info.raster_scale[1] - epoch.raster_scale[1]).abs() <= SCALE_MATCH_EPSILON
        && covers_with_epsilon(info.local_bounds, expected_local, eps)
        && covers_with_epsilon(expected_local, info.local_bounds, eps)
}

fn epoch_usable(
    epoch: SurfaceGridEpoch,
    content_gen: u64,
    capture_local: Rect<DevicePx, Device>,
    sx: f32,
    sy: f32,
) -> bool {
    if epoch.content_gen != content_gen
        || epoch.raster_scale[0] <= 0.0
        || epoch.raster_scale[1] <= 0.0
        || epoch.total_px.width <= 0
        || epoch.total_px.height <= 0
    {
        return false;
    }
    let rx = sx / epoch.raster_scale[0];
    let ry = sy / epoch.raster_scale[1];
    if !(MIN_RESAMPLE_RATIO..=MAX_RESAMPLE_RATIO).contains(&rx)
        || !(MIN_RESAMPLE_RATIO..=MAX_RESAMPLE_RATIO).contains(&ry)
    {
        return false;
    }
    let epoch_local = Rect::new(
        Point::new(
            DevicePx(epoch.local_origin[0]),
            DevicePx(epoch.local_origin[1]),
        ),
        Size::new(
            DevicePx(epoch.total_px.width as f32 / epoch.raster_scale[0]),
            DevicePx(epoch.total_px.height as f32 / epoch.raster_scale[1]),
        ),
    );
    let tol = 1.5 / epoch.raster_scale[0].min(epoch.raster_scale[1]);
    covers_with_epsilon(epoch_local, capture_local, tol)
}

fn visible_tile_ranges(
    epoch: SurfaceGridEpoch,
    visible_local: Rect<DevicePx, Device>,
) -> Option<(core::ops::RangeInclusive<i32>, core::ops::RangeInclusive<i32>)> {
    if epoch.total_px.width <= 0 || epoch.total_px.height <= 0 {
        return None;
    }
    let px_left =
        ((visible_local.left().0 - epoch.local_origin[0]) * epoch.raster_scale[0]).floor() as i32;
    let px_top =
        ((visible_local.top().0 - epoch.local_origin[1]) * epoch.raster_scale[1]).floor() as i32;
    let px_right =
        ((visible_local.right().0 - epoch.local_origin[0]) * epoch.raster_scale[0]).ceil() as i32;
    let px_bottom =
        ((visible_local.bottom().0 - epoch.local_origin[1]) * epoch.raster_scale[1]).ceil() as i32;

    if px_right <= 0
        || px_bottom <= 0
        || px_left >= epoch.total_px.width
        || px_top >= epoch.total_px.height
    {
        return None;
    }
    let tx_start = px_left.clamp(0, epoch.total_px.width - 1) / SURFACE_TILE_SIZE;
    let tx_end = (px_right - 1).clamp(0, epoch.total_px.width - 1) / SURFACE_TILE_SIZE;
    let ty_start = px_top.clamp(0, epoch.total_px.height - 1) / SURFACE_TILE_SIZE;
    let ty_end = (px_bottom - 1).clamp(0, epoch.total_px.height - 1) / SURFACE_TILE_SIZE;
    Some((tx_start..=tx_end, ty_start..=ty_end))
}

fn tile_range_count(
    tx: &core::ops::RangeInclusive<i32>,
    ty: &core::ops::RangeInclusive<i32>,
) -> usize {
    let nx = (*tx.end() - *tx.start() + 1).max(0) as usize;
    let ny = (*ty.end() - *ty.start() + 1).max(0) as usize;
    nx.saturating_mul(ny)
}

fn tile_geometry(epoch: SurfaceGridEpoch, tx: i32, ty: i32) -> (Size<i32, Device>, Rect<DevicePx, Device>) {
    let x0 = tx * SURFACE_TILE_SIZE;
    let y0 = ty * SURFACE_TILE_SIZE;
    let x1 = (x0 + SURFACE_TILE_SIZE).min(epoch.total_px.width);
    let y1 = (y0 + SURFACE_TILE_SIZE).min(epoch.total_px.height);
    let pixel_size = Size::new((x1 - x0).max(1), (y1 - y0).max(1));
    let local = Rect::new(
        Point::new(
            DevicePx(epoch.local_origin[0] + x0 as f32 / epoch.raster_scale[0]),
            DevicePx(epoch.local_origin[1] + y0 as f32 / epoch.raster_scale[1]),
        ),
        Size::new(
            DevicePx(pixel_size.width as f32 / epoch.raster_scale[0]),
            DevicePx(pixel_size.height as f32 / epoch.raster_scale[1]),
        ),
    );
    (pixel_size, local)
}

fn scale_differs(sx: f32, sy: f32, raster: [f32; 2]) -> bool {
    (sx - raster[0]).abs() > SCALE_MATCH_EPSILON || (sy - raster[1]).abs() > SCALE_MATCH_EPSILON
}

fn phase_drifted(
    epoch: SurfaceGridEpoch,
    sx: f32,
    sy: f32,
    tx_off: f32,
    ty_off: f32,
    require_even_parity: bool,
) -> bool {
    let dev_x = sx * epoch.local_origin[0] + tx_off;
    let dev_y = sy * epoch.local_origin[1] + ty_off;
    let rx = dev_x.round();
    let ry = dev_y.round();
    if (dev_x - rx).abs() > PHASE_MATCH_EPSILON || (dev_y - ry).abs() > PHASE_MATCH_EPSILON {
        return true;
    }
    if require_even_parity {
        let px = (rx as i64).rem_euclid(2) as u8;
        let py = (ry as i64).rem_euclid(2) as u8;
        if px != epoch.capture_parity[0] || py != epoch.capture_parity[1] {
            return true;
        }
    }
    false
}

fn covers_with_epsilon(
    outer: Rect<DevicePx, Device>,
    inner: Rect<DevicePx, Device>,
    eps: f32,
) -> bool {
    !outer.is_empty()
        && outer.left().0 <= inner.left().0 + eps
        && outer.top().0 <= inner.top().0 + eps
        && outer.right().0 + eps >= inner.right().0
        && outer.bottom().0 + eps >= inner.bottom().0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lower::background::{BackgroundStyle, GradientShape, GradientSpec, SpecStop};
    use crate::lower::lower;
    use zgui_color::{Color, Interpolation};
    use zgui_css::StyleDraft;
    use zgui_layout::FragmentKind;

    fn key<T>(index: u32) -> zgui_arena::Key<T> {
        zgui_arena::Key::new(
            index,
            zgui_arena::Generation::new(1).expect("one is a generation"),
            zgui_arena::DomainId::FIRST,
        )
    }

    fn gradient_with_stops(colors: &[Color]) -> BackgroundStyle {
        let mut stops = smallvec::SmallVec::new();
        for &color in colors {
            stops.push(SpecStop {
                color,
                position: None,
            });
        }
        let mut layers = smallvec::SmallVec::new();
        layers.push(GradientSpec {
            shape: GradientShape::Linear { angle: 0.0 },
            stops,
            interpolation: Interpolation::default(),
            repeating: false,
        });
        BackgroundStyle {
            color: Color::TRANSPARENT,
            layers,
        }
    }

    #[test]
    fn backdrop_descendant_eligibility_accepts_isolation_and_opaque_gradient_backgrounds() {
        let opaque_grad = gradient_with_stops(&[
            Color::srgb_u8(27, 34, 48, 255),
            Color::srgb_u8(18, 23, 34, 255),
        ]);
        assert!(opaque_grad.is_opaque());

        let translucent_grad = gradient_with_stops(&[
            Color::srgb_u8(27, 34, 48, 255),
            Color::srgb_u8(18, 23, 34, 180),
        ]);
        assert!(!translucent_grad.is_opaque());

        let mut fragment = Fragment::new(key(0), key(0), FragmentKind::Box);
        fragment.flags = FragmentFlags::READS_BACKDROP_BELOW.union(FragmentFlags::CLIPS_CHILDREN);
        let bounds = Rect::new(
            Point::new(DevicePx(0.0), DevicePx(0.0)),
            Size::new(DevicePx(360.0), DevicePx(460.0)),
        );

        let mut style = lower(&StyleDraft::initial().build(), 1.0);
        style.background = opaque_grad;
        assert!(is_surface_cache_eligible(
            &style,
            &fragment,
            Affine2::IDENTITY,
            bounds,
        ));

        style.background = translucent_grad;
        assert!(!is_surface_cache_eligible(
            &style,
            &fragment,
            Affine2::IDENTITY,
            bounds,
        ));

        style.group.isolated = true;
        assert!(is_surface_cache_eligible(
            &style,
            &fragment,
            Affine2::IDENTITY,
            bounds,
        ));
    }

    #[test]
    fn filtered_container_flags_odd_whole_pixel_pan_for_settle_refresh() {
        let epoch = SurfaceGridEpoch {
            content_gen: 1,
            raster_scale: [1.0, 1.0],
            local_origin: [20.0, 20.0],
            total_px: Size::new(200, 200),
            capture_parity: [0, 0],
        };
        // Even pan (+2, +4): aligned for both plain and filtered containers.
        assert!(!phase_drifted(epoch, 1.0, 1.0, 2.0, 4.0, false));
        assert!(!phase_drifted(epoch, 1.0, 1.0, 2.0, 4.0, true));
        // Odd 1-pixel pan (+1, 0): integer-aligned for plain, parity-drifted for filtered.
        assert!(!phase_drifted(epoch, 1.0, 1.0, 1.0, 0.0, false));
        assert!(phase_drifted(epoch, 1.0, 1.0, 1.0, 0.0, true));
    }
}
