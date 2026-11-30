//! Renderer-side contract for cached container GPU surface tiles.
//!
//! Tiles are owned by the renderer in a byte-bounded LRU store (capped at `512×512` device pixels
//! per tile). The paint stage queries residency through [`Renderer`](crate::Renderer) and only
//! omits descendant emission when every visible tile is renderer-confirmed resident.

use zgui_geom::{Device, DevicePx, Rect, Size};
use zgui_scene::SurfaceTileId;

/// Maximum edge length of one cached container surface tile, in device pixels.
pub const SURFACE_TILE_SIZE: i32 = 512;

/// Default soft GPU memory cap for cached container surface tiles (192 MiB).
pub const DEFAULT_SURFACE_CACHE_BUDGET_BYTES: u64 = 192 * 1024 * 1024;

/// Active tile-grid epoch for one cached container surface.
///
/// Anchoring the grid in container-local space keeps tile boundaries invariant across pans so
/// lazily rasterised tiles align seamlessly with already-resident neighbours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceGridEpoch {
    /// Content generation of the container when this epoch started.
    pub content_gen: u64,
    /// Capture scale `(sx, sy)` mapping container-local units to device pixels.
    pub raster_scale: [f32; 2],
    /// Container-local origin of tile `(0, 0)` (device-pixel snapped when the epoch began).
    pub local_origin: [f32; 2],
    /// Total extent of the container capture in device pixels at `raster_scale`.
    pub total_px: Size<i32, Device>,
    /// Device-pixel parity (`0` or `1` modulo 2) of tile `(0, 0)`'s captured near corner, used to
    /// detect odd-pixel pans that shift half-resolution blur lattices.
    pub capture_parity: [u8; 2],
}

/// Specification for reserving one cached tile texture in the renderer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceTileSpec {
    /// Stable identifier of the cached container surface.
    pub surface_id: u64,
    /// Content generation this tile represents.
    pub content_gen: u64,
    /// Tile grid X index (`>= 0`).
    pub tx: i32,
    /// Tile grid Y index (`>= 0`).
    pub ty: i32,
    /// Exact texel dimensions (`1..=SURFACE_TILE_SIZE` on each axis).
    pub pixel_size: Size<i32, Device>,
    /// Capture scale `(sx, sy)` at which this tile is rasterised.
    pub raster_scale: [f32; 2],
    /// Container-local rectangle covered by this tile.
    pub local_bounds: Rect<DevicePx, Device>,
}

/// Metadata reported by the renderer for a confirmed-resident tile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceTileInfo {
    /// Renderer tile texture identifier.
    pub tile_id: SurfaceTileId,
    /// Capture scale `(sx, sy)` at which this tile was rasterised.
    pub raster_scale: [f32; 2],
    /// Container-local rectangle covered by this tile.
    pub local_bounds: Rect<DevicePx, Device>,
    /// Portion of `local_bounds` guaranteed accurately rasterised (equals `local_bounds` unless a
    /// viewport-bounded pass clipped an edge tile).
    pub valid_local: Rect<DevicePx, Device>,
}

/// Residency and budget counters for the renderer's container surface-cache tile store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceCacheStats {
    /// Number of tiles currently resident in GPU memory.
    pub resident_tiles: u32,
    /// Total GPU memory held by resident tiles, in bytes.
    pub resident_bytes: u64,
    /// Configured soft byte budget for the tile store.
    pub budget_bytes: u64,
    /// Number of confirmed tile lookup hits.
    pub hits: u64,
    /// Number of tile lookup misses.
    pub misses: u64,
    /// Number of tiles evicted to stay within budget.
    pub evictions: u64,
}
