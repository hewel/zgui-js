//! Container GPU surface-cache capture boundaries and cached tile composites.
//!
//! A cached container can be rasterised once into one or more renderer-owned `<= 512×512` GPU
//! tiles and composited back on subsequent pan/zoom frames as plain textured quads without walking
//! or re-emitting its descendants.

use smallvec::SmallVec;
use zgui_geom::{Device, DevicePx, Rect, Size};

use crate::id::{ClipId, DrawOrder};
use crate::spatial::SpatialId;

/// Opaque identifier of a renderer-owned surface-cache tile texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceTileId(pub u64);

/// A rectangle compositing one cached GPU surface tile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceTileQuad {
    /// Where this draws in the painting order.
    pub order: DrawOrder,
    /// Where the tile lands, in the coordinates of [`SurfaceTileQuad::transform`].
    pub bounds: Rect<DevicePx, Device>,
    /// Which cached tile texture to sample.
    pub tile: SurfaceTileId,
    /// A multiplier on the tile's own alpha.
    pub opacity: f32,
    /// The clip chain this draws through.
    pub clip: ClipId,
    /// The coordinate system this draws under.
    pub transform: SpatialId,
}

impl SurfaceTileQuad {
    /// A fully opaque, unclipped quad compositing `tile` over `bounds`.
    pub fn new(bounds: Rect<DevicePx, Device>, tile: SurfaceTileId) -> Self {
        Self {
            order: 0,
            bounds,
            tile,
            opacity: 1.0,
            clip: ClipId::ROOT,
            transform: SpatialId::VIEWPORT,
        }
    }

    /// The same quad drawn through `clip`.
    pub fn clipped(mut self, clip: ClipId) -> Self {
        self.clip = clip;
        self
    }

    /// The same quad drawn under `transform`.
    pub fn transformed(mut self, transform: SpatialId) -> Self {
        self.transform = transform;
        self
    }

    /// The same quad multiplied by `opacity`.
    pub fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    /// The rectangle this paints, in its own coordinate system.
    pub fn ink(&self) -> Rect<DevicePx, Device> {
        self.bounds
    }
}

/// One tile target populated by a [`SurfaceCaptureBoundary`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceCaptureTile {
    /// The reserved tile texture to render into.
    pub tile: SurfaceTileId,
    /// The device-pixel coordinate mapped to texel `(0, 0)` of this tile.
    pub dev_origin: [f32; 2],
    /// The tile's exact texel dimensions (`1..=512` on each axis).
    pub pixel_size: Size<i32, Device>,
    /// The container-local rectangle this tile covers, in the container's coordinate system.
    pub local_bounds: Rect<DevicePx, Device>,
}

/// Matched start/end markers bracketing primitives captured into cached GPU tile textures.
///
/// Primitives between the start and end markers are rasterised by the renderer into every tile
/// listed in [`SurfaceCaptureBoundary::tiles`] (once per frame, ahead of damage-rect replays) and
/// are skipped when compositing directly into the parent target; the caller emits matching
/// [`SurfaceTileQuad`] primitives immediately after the end marker to display the tiles in paint
/// order.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceCaptureBoundary {
    /// Where this marker sits in the painting order.
    pub order: DrawOrder,
    /// The cached surface's stable identifier.
    pub surface_id: u64,
    /// The container's local capture bounds, in [`SurfaceCaptureBoundary::transform`].
    pub bounds: Rect<DevicePx, Device>,
    /// The container's coordinate system.
    pub transform: Option<SpatialId>,
    /// The tile targets to populate on the opening marker (empty on the closing marker).
    pub tiles: SmallVec<[SurfaceCaptureTile; 4]>,
    /// Whether this is the opening marker.
    pub is_start: bool,
}

impl SurfaceCaptureBoundary {
    /// An opening capture marker for `surface_id` covering `bounds` into `tiles`.
    pub fn start(
        surface_id: u64,
        bounds: Rect<DevicePx, Device>,
        transform: Option<SpatialId>,
        tiles: SmallVec<[SurfaceCaptureTile; 4]>,
    ) -> Self {
        Self {
            order: 0,
            surface_id,
            bounds,
            transform,
            tiles,
            is_start: true,
        }
    }

    /// The matching closing capture marker.
    pub fn end(&self) -> Self {
        Self {
            order: 0,
            surface_id: self.surface_id,
            bounds: self.bounds,
            transform: self.transform,
            tiles: SmallVec::new(),
            is_start: false,
        }
    }
}
