//! Which target a planned pass draws into.

use zgui_geom::{Device, Point, Size};
use zgui_scene::SurfaceTileId;

use crate::target::group_pool::GroupSlot;
use crate::target::scale::TargetScale;

/// Descriptor of one cached container surface tile target written during a capture pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceTileTarget {
    /// The resident tile texture in [`SurfaceTileStore`](crate::target::surface_cache::SurfaceTileStore).
    pub id: SurfaceTileId,
    /// Rounded integer device-pixel origin (used for scissor and texture copy coordinates).
    pub origin_px: Point<i32, Device>,
    /// Exact floating-point device-pixel origin encoded as `f32::to_bits` so `TargetRef` stays `Eq`.
    pub origin_bits: [u32; 2],
    /// Exact texel dimensions of the tile (`1..=512` on each axis).
    pub extent: Size<i32, Device>,
    /// Texture format of the tile attachment.
    pub format: wgpu::TextureFormat,
}

impl SurfaceTileTarget {
    /// Builds a tile target descriptor from a floating-point device origin.
    pub fn new(
        id: SurfaceTileId,
        origin: [f32; 2],
        extent: Size<i32, Device>,
        format: wgpu::TextureFormat,
    ) -> Self {
        Self {
            id,
            origin_px: Point::new(origin[0].round() as i32, origin[1].round() as i32),
            origin_bits: [origin[0].to_bits(), origin[1].to_bits()],
            extent,
            format,
        }
    }

    /// The exact floating-point device origin written into `Globals::origin`.
    pub fn origin_f32(self) -> [f32; 2] {
        [
            f32::from_bits(self.origin_bits[0]),
            f32::from_bits(self.origin_bits[1]),
        ]
    }
}

/// Where a pass writes.
///
/// A frame writes into the composed target, into targets lent by the pool, and into cached
/// container surface tiles; every one of them is addressed in device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetRef {
    /// The persistent target the frame is composed into.
    Composed,
    /// A target lent by the pool for one group, one backdrop capture, or one blur pass.
    Pool(GroupSlot),
    /// One page of the bins union marks write their coverage into.
    MarksPage(u32),
    /// A persistent cached container surface tile captured once and reused across frames.
    SurfaceTile(SurfaceTileTarget),
}

impl TargetRef {
    /// How many texels of this target one device pixel covers.
    pub fn scale(self) -> TargetScale {
        match self {
            Self::Composed | Self::MarksPage(_) | Self::SurfaceTile(_) => TargetScale::Full,
            Self::Pool(slot) => slot.scale(),
        }
    }

    /// The device pixel this target's first texel holds.
    ///
    /// The composed target and a bin page start at the surface origin. A pool target or surface
    /// tile starts wherever its descriptor says.
    pub fn origin(self) -> Point<i32, Device> {
        match self {
            Self::Composed | Self::MarksPage(_) => Point::ORIGIN,
            Self::Pool(slot) => slot.origin(),
            Self::SurfaceTile(tile) => tile.origin_px,
        }
    }

    /// The pool target this names, if it is one.
    pub fn slot(self) -> Option<GroupSlot> {
        match self {
            Self::Composed | Self::MarksPage(_) | Self::SurfaceTile(_) => None,
            Self::Pool(slot) => Some(slot),
        }
    }

    /// The surface tile this names, if it is one.
    pub fn surface_tile(self) -> Option<SurfaceTileTarget> {
        match self {
            Self::SurfaceTile(tile) => Some(tile),
            Self::Composed | Self::Pool(_) | Self::MarksPage(_) => None,
        }
    }
}
