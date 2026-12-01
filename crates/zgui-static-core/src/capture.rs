//! Shared offscreen pixel/PNG codecs and fragment-level Secure ink spatial guard.

use std::{error::Error, fmt, io::Write};

use zgui_geom::{Device, DevicePx, Edges, Point, Rect, Size};
use zgui_layout::{
    Fragment, FragmentKind, LayoutStore,
    fragment::{ink::shadow_extent, transform::placed},
};
use zgui_paint::read_extent_of;
use zgui_scene::Placements;

pub type DeviceRect = Rect<DevicePx, Device>;
pub type PixelRect = Rect<i32, Device>;

/// Pixel channel order and alpha representation of an input readback buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    RgbaPremul,
    BgraPremul,
    RgbaStraight,
}

/// Output alpha policy applied when converting premultiplied readback pixels to RGBA8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaPolicy {
    /// Unpremultiply into straight-alpha RGBA8 with zero alpha canonicalized to `[0, 0, 0, 0]`.
    StraightAlpha,
    /// Reject any pixel whose alpha byte is not `255` (`CaptureCoreError::NonOpaquePixel`).
    RequireOpaque,
    /// Composite premultiplied foreground over an opaque RGB background (`a = 255`).
    CompositeOver([u8; 3]),
}

/// Coordinate frame of a source pixel buffer passed to [`ClearedRegion`] crop methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferOrigin {
    /// Buffer origin is the full surface `(0, 0)`.
    Surface,
    /// Buffer origin is [`ClearedRegion::working`]'s top-left pixel.
    Working,
}

/// Tightly-packed 8-bit 4-channel pixel slice with validated non-empty extent.
#[derive(Clone, Copy, Debug)]
pub struct PixelView<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
}

impl<'a> PixelView<'a> {
    pub fn new(
        bytes: &'a [u8],
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<Self, CaptureCoreError> {
        let expected = checked_rgba_len(width, height)?;
        if bytes.len() != expected {
            return Err(CaptureCoreError::UnpackedBuffer);
        }
        Ok(Self {
            bytes,
            width,
            height,
            format,
        })
    }

    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }
}

/// Optional dimension and raw-byte ceilings for an expanded working region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkingLimits {
    pub max_axis: i32,
    pub max_bytes: usize,
}

/// Borrowed laid-out scene geometry audited by [`ClearedRegion::verify`].
pub struct SceneGeometry<'a> {
    pub layout: &'a LayoutStore,
    pub placements: &'a Placements,
    pub surface: Size<DevicePx, Device>,
    pub scale: f32,
}

/// Errors produced by shared pixel conversion, PNG encoding, and Secure ink verification.
#[derive(Debug)]
pub enum CaptureCoreError {
    InvalidExtent(&'static str),
    UnpackedBuffer,
    CropOutOfBounds,
    NonOpaquePixel,
    SecureInk,
    WorkingLimitExceeded,
    Encode(png::EncodingError),
}

impl fmt::Display for CaptureCoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExtent(msg) => f.write_str(msg),
            Self::UnpackedBuffer => {
                f.write_str("readback rows are not tightly packed at the reported extent")
            }
            Self::CropOutOfBounds => f.write_str("crop rectangle exceeds presented surface extent"),
            Self::NonOpaquePixel => {
                f.write_str("opaque capture contains a pixel whose alpha is not 255")
            }
            Self::SecureInk => f.write_str("capture region intersects secure ink"),
            Self::WorkingLimitExceeded => {
                f.write_str("working rectangle exceeds allowed axis or byte limit")
            }
            Self::Encode(err) => write!(f, "PNG encoding failed: {err}"),
        }
    }
}

impl Error for CaptureCoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Encode(err) => Some(err),
            _ => None,
        }
    }
}

impl From<png::EncodingError> for CaptureCoreError {
    fn from(value: png::EncodingError) -> Self {
        Self::Encode(value)
    }
}

/// A capture interior that has passed fragment-level Secure ink, backdrop/filter halo,
/// analytic shadow fringe, and perspective verification.
///
/// Private fields prevent cropping readback pixels without calling [`ClearedRegion::verify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearedRegion {
    interior: PixelRect,
    working: PixelRect,
}

impl ClearedRegion {
    /// Expand `interior` across transitive `read_extent_of` halos and shadow fringes, then reject
    /// any intersection with Secure ink (including unbounded perspective transforms).
    ///
    /// Invariant: Secure ink rejection is always evaluated before `WorkingLimitExceeded`.
    pub fn verify(
        scene: &SceneGeometry<'_>,
        interior: PixelRect,
        limits: Option<WorkingLimits>,
        mut is_secure: impl FnMut(&Fragment) -> bool,
    ) -> Result<Self, CaptureCoreError> {
        if interior.size.width <= 0 || interior.size.height <= 0 {
            return Err(CaptureCoreError::InvalidExtent(
                "capture interior must have positive width and height",
            ));
        }
        let window = PixelRect::new(
            Point::new(0, 0),
            Size::new(
                (scene.surface.width.0.round() as i32).max(interior.right()),
                (scene.surface.height.0.round() as i32).max(interior.bottom()),
            ),
        );
        let mut working = interior;
        let mut reads = Vec::new();
        let mut secure = Vec::new();
        let target = device_rect(interior);

        scene.layout.each_fragment(|fragment| {
            if let Some(extent) = read_extent_of(scene.layout, fragment.key, scene.scale) {
                let bounds = fragment.on_device(extent.bounds, scene.placements);
                let source = fragment.on_device(extent.source, scene.placements);
                reads.push((bounds, source));
            }
            if let Some(box_) = scene.layout.get(fragment.box_)
                && matches!(fragment.kind, FragmentKind::Box)
                && let Some(shadow) = shadow_extent(&box_.style, fragment.border_box, scene.scale)
            {
                let shadow = placed::onto_device(shadow, fragment.transform, scene.placements);
                if shadow.intersects(target) {
                    // The caster need not be resident: the shader evaluates it analytically. Keep
                    // the coverage fringe where it reaches this region, not the whole caster.
                    let fringe = PixelRect::from_corners(
                        Point::new(interior.left() - 1, interior.top() - 1),
                        Point::new(interior.right() + 1, interior.bottom() + 1),
                    );
                    if let Some(extra) = rounded_out(shadow)
                        .intersection(fringe)
                        .and_then(|r| r.intersection(window))
                    {
                        working = working.union(extra);
                    }
                }
            }
            if is_secure(fragment) {
                let matrix = fragment.transform.and_then(|id| scene.placements.get(id));
                // A perspective transform crossing the eye is not bounded by its corners.
                let unbounded = matrix.is_some_and(|m| {
                    m.columns[0][3] != 0.0 || m.columns[1][3] != 0.0 || m.columns[3][3] <= 0.0
                });
                let ink = fragment.device_ink(scene.placements);
                secure.push((ink, unbounded));
            }
        });

        let seed = working;
        let mut halo: Edges<DevicePx> = Edges::ZERO;
        loop {
            let region = device_rect(working);
            let mut reached = false;
            reads.retain(|(bounds, source)| {
                if !bounds.intersects(region) {
                    return true;
                }
                halo.left.0 += (bounds.left().0 - source.left().0).max(0.0);
                halo.top.0 += (bounds.top().0 - source.top().0).max(0.0);
                halo.right.0 += (source.right().0 - bounds.right().0).max(0.0);
                halo.bottom.0 += (source.bottom().0 - bounds.bottom().0).max(0.0);
                reached = true;
                false
            });
            if !reached {
                break;
            }
            if let Some(source) = rounded_out(device_rect(seed).outset(halo)).intersection(window) {
                working = working.union(source);
            }
            // A translated odd origin would rephase half-resolution blur and group sampling.
            working = PixelRect::from_corners(
                Point::new(working.left() & !1, working.top() & !1),
                Point::new(working.right(), working.bottom()),
            );
            if let Some(lim) = limits
                && !within_limits(working, lim)
            {
                break;
            }
        }

        if secure
            .into_iter()
            .any(|(ink, unbounded)| unbounded || !finite(ink) || ink.intersects(device_rect(working)))
        {
            return Err(CaptureCoreError::SecureInk);
        }
        if let Some(lim) = limits
            && !within_limits(working, lim)
        {
            return Err(CaptureCoreError::WorkingLimitExceeded);
        }

        Ok(Self { interior, working })
    }

    #[must_use]
    pub const fn interior(&self) -> PixelRect {
        self.interior
    }

    #[must_use]
    pub const fn working(&self) -> PixelRect {
        self.working
    }

    /// Crop `self.interior` out of `src`, swizzling BGRA to RGBA while preserving premultiplied
    /// alpha values (used for raw image delivery).
    pub fn crop_premultiplied_rgba(
        &self,
        src: PixelView<'_>,
        origin: BufferOrigin,
    ) -> Result<Vec<u8>, CaptureCoreError> {
        let (x, y, width, height) = self.crop_bounds(src, origin)?;
        let out_len = checked_rgba_len(width, height)?;
        let mut out = Vec::with_capacity(out_len);
        let stride = src.width as usize * 4;
        let bgra = src.format == PixelFormat::BgraPremul;
        for row in y..y + height {
            let start = row as usize * stride + x as usize * 4;
            let end = start + width as usize * 4;
            if bgra {
                for pixel in src.bytes[start..end].as_chunks::<4>().0 {
                    out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            } else {
                out.extend_from_slice(&src.bytes[start..end]);
            }
        }
        Ok(out)
    }

    /// Crop `self.interior` out of `src` and apply `policy` into straight-alpha RGBA8 bytes.
    pub fn crop_rgba(
        &self,
        src: PixelView<'_>,
        origin: BufferOrigin,
        policy: AlphaPolicy,
    ) -> Result<Vec<u8>, CaptureCoreError> {
        let (x, y, width, height) = self.crop_bounds(src, origin)?;
        let out_len = checked_rgba_len(width, height)?;
        let mut out = Vec::with_capacity(out_len);
        let stride = src.width as usize * 4;
        for row in y..y + height {
            let start = row as usize * stride + x as usize * 4;
            let end = start + width as usize * 4;
            convert_row(&src.bytes[start..end], src.format, policy, &mut out)?;
        }
        Ok(out)
    }

    /// Crop `self.interior` out of `src`, apply `policy`, and stream an 8-bit RGBA PNG into `out`.
    pub fn crop_png_into<W: Write>(
        &self,
        src: PixelView<'_>,
        origin: BufferOrigin,
        policy: AlphaPolicy,
        out: W,
    ) -> Result<(), CaptureCoreError> {
        let width = u32::try_from(self.interior.size.width)
            .map_err(|_| CaptureCoreError::InvalidExtent("capture width must be positive"))?;
        let height = u32::try_from(self.interior.size.height)
            .map_err(|_| CaptureCoreError::InvalidExtent("capture height must be positive"))?;
        let rgba = self.crop_rgba(src, origin, policy)?;
        encode_rgba_png_into(&rgba, width, height, out)
    }

    /// Crop `self.interior` out of `src`, apply `policy`, and return encoded 8-bit RGBA PNG bytes.
    pub fn crop_png(
        &self,
        src: PixelView<'_>,
        origin: BufferOrigin,
        policy: AlphaPolicy,
    ) -> Result<Vec<u8>, CaptureCoreError> {
        let mut png = Vec::new();
        self.crop_png_into(src, origin, policy, &mut png)?;
        Ok(png)
    }

    fn crop_bounds(
        &self,
        src: PixelView<'_>,
        origin: BufferOrigin,
    ) -> Result<(u32, u32, u32, u32), CaptureCoreError> {
        let (rel_x, rel_y) = match origin {
            BufferOrigin::Surface => (self.interior.origin.x, self.interior.origin.y),
            BufferOrigin::Working => (
                self.interior.origin.x - self.working.origin.x,
                self.interior.origin.y - self.working.origin.y,
            ),
        };
        let x = u32::try_from(rel_x).map_err(|_| CaptureCoreError::CropOutOfBounds)?;
        let y = u32::try_from(rel_y).map_err(|_| CaptureCoreError::CropOutOfBounds)?;
        let width = u32::try_from(self.interior.size.width)
            .map_err(|_| CaptureCoreError::InvalidExtent("capture width must be positive"))?;
        let height = u32::try_from(self.interior.size.height)
            .map_err(|_| CaptureCoreError::InvalidExtent("capture height must be positive"))?;
        if width == 0 || height == 0 {
            return Err(CaptureCoreError::InvalidExtent(
                "capture interior must have positive width and height",
            ));
        }
        if x.checked_add(width).is_none_or(|end| end > src.width)
            || y.checked_add(height).is_none_or(|end| end > src.height)
        {
            return Err(CaptureCoreError::CropOutOfBounds);
        }
        Ok((x, y, width, height))
    }
}

/// Round `numerator / denominator` to the nearest byte, returning `0` when `denominator == 0`.
#[must_use]
pub fn round_ratio_to_byte(numerator: u32, denominator: u32) -> u8 {
    let Some(rounded) = numerator
        .saturating_add(denominator / 2)
        .checked_div(denominator)
    else {
        return 0;
    };
    u8::try_from(rounded.min(u32::from(u8::MAX))).unwrap_or(u8::MAX)
}

/// Unpremultiply a single color channel by `alpha`; alpha zero maps to canonical black (`0`).
#[must_use]
pub fn straight_channel(channel: u8, alpha: u8) -> u8 {
    round_ratio_to_byte(u32::from(channel) * 255, u32::from(alpha))
}

/// Convert a full validated pixel view to straight-alpha RGBA8 under `policy`.
pub fn convert_full_rgba(
    view: PixelView<'_>,
    policy: AlphaPolicy,
) -> Result<Vec<u8>, CaptureCoreError> {
    let mut out = Vec::with_capacity(view.bytes.len());
    convert_row(view.bytes, view.format, policy, &mut out)?;
    Ok(out)
}

/// Encode tightly packed straight-alpha RGBA8 bytes as an 8-bit RGBA PNG into `out`.
pub fn encode_rgba_png_into<W: Write>(
    rgba: &[u8],
    width: u32,
    height: u32,
    out: W,
) -> Result<(), CaptureCoreError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(CaptureCoreError::UnpackedBuffer);
    }
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(())
}

/// Convert a full validated pixel view under `policy` and encode as an 8-bit RGBA PNG.
pub fn encode_full_png(
    view: PixelView<'_>,
    policy: AlphaPolicy,
) -> Result<Vec<u8>, CaptureCoreError> {
    let rgba = convert_full_rgba(view, policy)?;
    let mut png = Vec::new();
    encode_rgba_png_into(&rgba, view.width, view.height, &mut png)?;
    Ok(png)
}

/// Whether `index` or any ancestor carries the DOM `secure` attribute.
#[must_use]
pub fn has_secure_attr_ancestor(
    document: &zgui_dom::Document,
    index: zgui_dom::NodeIndex,
) -> bool {
    let mut cursor = Some(index);
    while let Some(node_idx) = cursor {
        let record = document.store().core(node_idx);
        if zgui_dom::Node::new(record).attr("secure").is_some() {
            return true;
        }
        cursor = record.parent();
    }
    false
}

fn checked_rgba_len(width: u32, height: u32) -> Result<usize, CaptureCoreError> {
    if width == 0 || height == 0 {
        return Err(CaptureCoreError::InvalidExtent("invalid readback extent"));
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(CaptureCoreError::InvalidExtent(
            "RGBA buffer exceeds addressable size",
        ))
}

fn convert_row(
    bytes: &[u8],
    format: PixelFormat,
    policy: AlphaPolicy,
    out: &mut Vec<u8>,
) -> Result<(), CaptureCoreError> {
    let bgra = format == PixelFormat::BgraPremul;
    let already_straight = format == PixelFormat::RgbaStraight;
    for pixel in bytes.as_chunks::<4>().0 {
        let [r, g, b, a] = if bgra {
            [pixel[2], pixel[1], pixel[0], pixel[3]]
        } else {
            [pixel[0], pixel[1], pixel[2], pixel[3]]
        };
        match policy {
            AlphaPolicy::RequireOpaque => {
                if a != 255 {
                    return Err(CaptureCoreError::NonOpaquePixel);
                }
                out.extend_from_slice(&[r, g, b, 255]);
            }
            AlphaPolicy::StraightAlpha => {
                if already_straight || a == 255 {
                    out.extend_from_slice(&[r, g, b, a]);
                } else {
                    out.extend_from_slice(&[
                        straight_channel(r, a),
                        straight_channel(g, a),
                        straight_channel(b, a),
                        a,
                    ]);
                }
            }
            AlphaPolicy::CompositeOver([bg_r, bg_g, bg_b]) => {
                let (pr, pg, pb) = if already_straight && a != 255 {
                    (
                        round_ratio_to_byte(u32::from(r) * u32::from(a), 255),
                        round_ratio_to_byte(u32::from(g) * u32::from(a), 255),
                        round_ratio_to_byte(u32::from(b) * u32::from(a), 255),
                    )
                } else {
                    (r, g, b)
                };
                let inv = u32::from(255_u8.saturating_sub(a));
                out.extend_from_slice(&[
                    pr.saturating_add(round_ratio_to_byte(u32::from(bg_r) * inv, 255)),
                    pg.saturating_add(round_ratio_to_byte(u32::from(bg_g) * inv, 255)),
                    pb.saturating_add(round_ratio_to_byte(u32::from(bg_b) * inv, 255)),
                    255,
                ]);
            }
        }
    }
    Ok(())
}

fn finite(rect: DeviceRect) -> bool {
    [rect.left(), rect.top(), rect.right(), rect.bottom()]
        .into_iter()
        .all(|v| v.0.is_finite())
}

fn rounded_out(rect: DeviceRect) -> PixelRect {
    let bound = |v: f32| v.clamp(-(1 << 25) as f32, (1 << 25) as f32) as i32;
    PixelRect::from_corners(
        Point::new(bound(rect.left().0.floor()), bound(rect.top().0.floor())),
        Point::new(bound(rect.right().0.ceil()), bound(rect.bottom().0.ceil())),
    )
}

fn device_rect(rect: PixelRect) -> DeviceRect {
    Rect::new(
        Point::new(
            DevicePx(rect.origin.x as f32),
            DevicePx(rect.origin.y as f32),
        ),
        Size::new(
            DevicePx(rect.size.width as f32),
            DevicePx(rect.size.height as f32),
        ),
    )
}

fn within_limits(rect: PixelRect, limits: WorkingLimits) -> bool {
    if rect.size.width < 1
        || rect.size.height < 1
        || rect.size.width > limits.max_axis
        || rect.size.height > limits.max_axis
    {
        return false;
    }
    (rect.size.width as usize)
        .checked_mul(rect.size.height as usize)
        .and_then(|n| n.checked_mul(4))
        .is_some_and(|bytes| bytes <= limits.max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_conversion_handles_odd_widths_and_rejects_unpacked_buffers() {
        for width in [1_u32, 3, 257] {
            let mut bytes = vec![0_u8; width as usize * 2 * 4];
            for (index, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                pixel.copy_from_slice(&[
                    (index % 251) as u8,
                    (index / width as usize) as u8,
                    93,
                    255,
                ]);
            }
            let view = PixelView::new(&bytes, width, 2, PixelFormat::BgraPremul).unwrap();
            let rgba = convert_full_rgba(view, AlphaPolicy::RequireOpaque).unwrap();
            for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(
                    *pixel,
                    [93, (index / width as usize) as u8, (index % 251) as u8, 255]
                );
            }
        }
        assert!(matches!(
            PixelView::new(&[0; 32], 3, 2, PixelFormat::BgraPremul),
            Err(CaptureCoreError::UnpackedBuffer)
        ));
    }

    #[test]
    fn straight_alpha_and_white_composite_policies_preserve_channel_invariants() {
        let bytes = [
            99, 2, 1, 0, 1, 0, 1, 1, 64, 32, 128, 128, 128, 128, 128, 255,
        ];
        let view = PixelView::new(&bytes, 4, 1, PixelFormat::RgbaPremul).unwrap();
        assert_eq!(
            convert_full_rgba(view, AlphaPolicy::StraightAlpha).unwrap(),
            [
                0, 0, 0, 0, 255, 0, 255, 1, 128, 64, 255, 128, 128, 128, 128, 255
            ]
        );
        assert!(matches!(
            convert_full_rgba(view, AlphaPolicy::RequireOpaque),
            Err(CaptureCoreError::NonOpaquePixel)
        ));
        assert_eq!(
            convert_full_rgba(view, AlphaPolicy::CompositeOver([255, 255, 255])).unwrap(),
            [
                255, 255, 255, 255, 255, 254, 255, 255, 191, 159, 255, 255, 128, 128, 128, 255
            ]
        );
        assert!(matches!(
            PixelView::new(&[], 0, 1, PixelFormat::RgbaPremul),
            Err(CaptureCoreError::InvalidExtent(_))
        ));
    }
}
