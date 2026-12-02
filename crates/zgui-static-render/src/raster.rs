use std::collections::HashMap;

use zgui_atlas::AtlasLimits;
use zgui_bits::DamageSet;
use zgui_color::Color;
use zgui_dom::host::replaced::ReplacedId;
use zgui_geom::{Device, DevicePx, Matrix4, Point, Rect, Scale, Size};
use zgui_paint::{ContentCache, PaintInput, Painter, VectorCache};
use zgui_render::{FrameOutcome, RenderTarget, Renderer};
use zgui_render_wgpu::{SharedGraphics, wgpu::TextureFormat};
use zgui_scene::{Paint, Placements, Quad};
use zgui_static_core::capture::{
    AlphaPolicy, BufferOrigin, CaptureCoreError, ClearedRegion, PixelFormat, PixelView,
    SceneGeometry, WorkingLimits,
};

use crate::{
    RasterBackground, RasterFormat, RasterImage, RasterOptions, RasterPixels,
    document::Frame,
    resources::{ImageData, Images, Resources},
    wire::{self, ColorScheme, Fault, Result, TextAa},
};

const NO_BOX: &str = "ERR_NO_LAYOUT_BOX";
const GPU_UNAVAILABLE: &str = "ERR_GPU_UNAVAILABLE";
const DEVICE_LOST: &str = "ERR_DEVICE_LOST";

type DeviceRect = Rect<DevicePx, Device>;
type PixelRect = Rect<i32, Device>;

pub(crate) struct RasterTarget {
    logical: wire::Rect,
    border_box: DeviceRect,
    crop: Option<wire::Rect>,
}

pub(crate) fn raster_target(
    frame: &Frame,
    target_key: &str,
    crop: Option<wire::Rect>,
) -> Result<RasterTarget> {
    let node = *frame
        .keys
        .get(target_key)
        .ok_or_else(|| Fault::new(NO_BOX, "unknown target key"))?;
    if frame.secure_target(node) {
        return Err(secure_denied());
    }
    let metrics = frame
        .metrics(node)
        .ok_or_else(|| Fault::new(NO_BOX, "target has no layout box"))?;
    let border_box = metrics.border_box;
    let target = wire::Rect::from_device(border_box, f64::from(frame.scale));
    if target.width <= 0.0 || target.height <= 0.0 {
        return Err(Fault::new(NO_BOX, "target has no positive layout box"));
    }
    let logical = if let Some(crop) = crop {
        if ![crop.x, crop.y, crop.width, crop.height]
            .into_iter()
            .all(f64::is_finite)
            || crop.x < 0.0
            || crop.y < 0.0
            || crop.width <= 0.0
            || crop.height <= 0.0
            || crop.x + crop.width > target.width
            || crop.y + crop.height > target.height
        {
            return Err(Fault::invalid(
                "crop must be finite, positive, and within the target box",
            ));
        }
        wire::Rect {
            x: target.x + crop.x,
            y: target.y + crop.y,
            ..crop
        }
    } else {
        target
    };
    Ok(RasterTarget {
        logical,
        border_box,
        crop,
    })
}

pub(crate) fn validate_scale(scale: f64) -> Result<f32> {
    let effective = scale as f32;
    if !effective.is_finite() || effective <= 0.0 {
        Err(Fault::invalid(
            "scale must be finite, positive, and device-representable",
        ))
    } else {
        Ok(effective)
    }
}

pub(crate) struct RasterRegion {
    logical: wire::Rect,
    scale: f64,
    interior: PixelRect,
    cleared: ClearedRegion,
}

impl RasterRegion {
    pub(crate) fn verify_prepared(frame: &Frame, target: RasterTarget) -> Result<Self> {
        let scale = f64::from(frame.scale);
        let origin = target.border_box.origin;
        let (x, y) = (f64::from(origin.x.0), f64::from(origin.y.0));
        // Preserve the device-space edges of the prepared box: dividing by a fractional scale
        // and multiplying back can move an integral pixel edge across a floor/ceil boundary.
        let bounds = if let Some(crop) = target.crop {
            [
                x + crop.x * scale,
                y + crop.y * scale,
                x + (crop.x + crop.width) * scale,
                y + (crop.y + crop.height) * scale,
            ]
        } else {
            let size = target.border_box.size;
            [
                x,
                y,
                x + f64::from(size.width.0),
                y + f64::from(size.height.0),
            ]
        };
        Self::verify(frame, target.logical, scale, bounds)
    }

    pub(crate) fn verify_scaled(frame: &Frame, target: RasterTarget, scale: f64) -> Result<Self> {
        let rect = target.logical;
        Self::verify(
            frame,
            rect,
            scale,
            [
                rect.x * scale,
                rect.y * scale,
                (rect.x + rect.width) * scale,
                (rect.y + rect.height) * scale,
            ],
        )
    }

    fn verify(frame: &Frame, logical: wire::Rect, scale: f64, bounds: [f64; 4]) -> Result<Self> {
        let interior = pixel_cover(bounds)?;
        let cleared = clear_region(frame, interior)?;
        Ok(Self {
            logical,
            scale,
            interior,
            cleared,
        })
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (
            self.interior.size.width as u32,
            self.interior.size.height as u32,
        )
    }

    pub(crate) fn raw_bytes(&self) -> usize {
        raw_bytes(self.interior)
    }
}

#[derive(Default)]
pub(crate) struct Graphics {
    gpu: Option<SharedGraphics>,
}

impl Graphics {
    pub(crate) fn raster(
        &mut self,
        frame: &mut Frame,
        resources: &Resources,
        images: &Images,
        region: RasterRegion,
        options: RasterOptions,
    ) -> Result<RasterImage> {
        let (pixel_width, pixel_height) = region.dimensions();
        let working = region.cleared.working();
        let size = working.size;
        let opaque = matches!(options.background, RasterBackground::Opaque);
        let graphics = self.gpu.get_or_insert_with(SharedGraphics::new);
        let gpu = graphics
            .open_gpu()
            .map_err(|error| Fault::new(GPU_UNAVAILABLE, error.to_string()))?;
        let dimension = gpu.device().limits().max_texture_dimension_2d;
        if size.width as u32 > dimension || size.height as u32 > dimension {
            return Err(Fault::limit(
                "working rectangle exceeds the adapter texture limit",
            ));
        }
        let target = RenderTarget {
            size,
            scale: Scale::new(frame.scale),
            opaque,
        };
        let mut renderer = graphics
            .renderer_offscreen(target, TextureFormat::Bgra8Unorm, false)
            .map_err(|error| Fault::new(GPU_UNAVAILABLE, error.to_string()))?;
        zgui_render_vector_vello::attach(&mut renderer, size);
        let mut capabilities = renderer.capabilities();
        capabilities.subpixel_text &= matches!(frame.text_aa, TextAa::Subpixel) && opaque;
        if capabilities.subpixel_text {
            renderer.set_subpixel_order(zgui_render_wgpu::SubpixelOrder::RedToBlue);
        }
        let mut content = ContentCache::new(AtlasLimits {
            max_texture_size: capabilities.max_texture_size,
            max_textures_per_pool: 512,
            ..AtlasLimits::default()
        });
        bind_images(frame, images, &mut content, dimension, working)?;

        let document_space = frame.scene.spatial.document();
        let original = frame
            .scene
            .spatial
            .resolve(document_space)
            .unwrap_or(Matrix4::IDENTITY);
        frame.scene.spatial.place(
            document_space,
            original.then(&Matrix4::translation(
                -(working.origin.x as f32),
                -(working.origin.y as f32),
                0.0,
            )),
        );
        let shifted = Placements::of(&frame.scene.spatial);
        let damage = DamageSet::full();
        let surface = PixelRect::new(Point::new(0, 0), size);
        frame.scene.begin_frame(size);
        if opaque {
            let black = frame.scene.paints.add(Paint::Solid(Color::BLACK));
            frame
                .scene
                .push_quad(Quad::filled(device_rect(surface), black));
        }
        content.begin_frame();
        let vectors = VectorCache::new();
        let vectors = vectors.frame(&frame.document);
        let content_frame = content.frame(&frame.layout, &frame.text, &resources.raster);
        let input = PaintInput {
            scale: frame.scale,
            capabilities,
            surface: Some(surface),
            opaque_surface: opaque,
            glyphs: &content_frame,
            glyph_placements: &content_frame,
            replaced: &content_frame,
            vectors: &vectors,
            vector_masks: &content_frame,
            resources: &content_frame,
            shaders: &zgui_paint::content::shader::DeclaredShaders::new(
                capabilities.custom_shaders,
            ),
            placements: Some(&shifted),
            scrollbars: zgui_paint::emit::scrollbar::paint_for(matches!(
                frame.scheme,
                ColorScheme::Dark
            )),
            ..PaintInput::new(&frame.layout, &damage)
        };
        let report = Painter::new().emit(&input, &mut frame.scene);
        let pixels = (|| {
            if !report.layers_owed.is_empty()
                && !content.settle_layers(&mut frame.scene, &damage).is_empty()
            {
                return Err(Fault::limit(
                    "vector layers exceed the offscreen tile budget",
                ));
            }
            frame.scene.resolve_resources(content.registry());
            frame.scene.finish(&damage);
            content
                .flush(renderer.texture_sink())
                .map_err(|error| Fault::new(DEVICE_LOST, error.to_string()))?;
            let outcome = renderer.draw(&frame.scene, &damage);
            if !matches!(outcome, FrameOutcome::Presented(_)) {
                return Err(Fault::new(
                    DEVICE_LOST,
                    format!("offscreen frame was not presented: {outcome:?}"),
                ));
            }
            renderer
                .read_presented()
                .ok_or_else(|| Fault::new(DEVICE_LOST, "offscreen readback failed"))
        })();
        frame.scene.spatial.place(document_space, original);
        let readback = pixels?;
        let format = if readback.is_bgra() {
            PixelFormat::BgraPremul
        } else {
            PixelFormat::RgbaPremul
        };
        let view = PixelView::new(
            readback.bytes(),
            readback.size().width as u32,
            readback.size().height as u32,
            format,
        )
        .map_err(map_capture_error)?;
        let pixels = match options.format {
            RasterFormat::Png => RasterPixels::Png(
                region
                    .cleared
                    .crop_png(view, BufferOrigin::Working, AlphaPolicy::StraightAlpha)
                    .map_err(map_capture_error)?,
            ),
            RasterFormat::PremultipliedRgba => RasterPixels::PremultipliedRgba(
                region
                    .cleared
                    .crop_premultiplied_rgba(view, BufferOrigin::Working)
                    .map_err(map_capture_error)?,
            ),
        };
        Ok(RasterImage {
            pixel_x: region.interior.origin.x,
            pixel_y: region.interior.origin.y,
            pixel_width,
            pixel_height,
            logical_rect: region.logical,
            scale: region.scale,
            pixels,
        })
    }
}

fn bind_images(
    frame: &Frame,
    images: &Images,
    content: &mut ContentCache,
    dimension: u32,
    working: PixelRect,
) -> Result<()> {
    let work = device_rect(working);
    let mut variants = HashMap::new();
    for (node, src) in &frame.image_nodes {
        let Some(Ok(image)) = images.get(src) else {
            continue;
        };
        if !frame
            .layout
            .fragments_of(*node)
            .iter()
            .filter_map(|key| frame.layout.fragment(*key))
            .any(|frag| frag.device_ink(&frame.placements).intersects(work))
        {
            continue;
        }
        let natural = image.data.natural();
        let demand =
            zgui_layout::metrics::image_demand(&frame.layout, *node, Some(natural), frame.scale);
        if demand == 0 {
            continue;
        }
        let max = dimension
            .saturating_sub(2)
            .clamp(1, wire::MAX_RAW_DIMENSION as u32 - 2);
        let edge = zgui_static_core::image_decode_class(
            demand,
            Some(natural.width.max(natural.height)),
            matches!(image.data, ImageData::Svg(_)),
            max,
        );
        let handle = image.handle << 32 | u64::from(edge);
        let (decoded, mips) = match variants.entry(handle) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let decoded = match &image.data {
                    ImageData::Raster {
                        decoded,
                        encoded,
                        validation_edge,
                        ..
                    } => {
                        if edge == *validation_edge || encoded.is_none() {
                            decoded.clone()
                        } else {
                            zgui_image::decode_scaled(
                                encoded.as_deref().unwrap_or_default(),
                                edge,
                                zgui_image::Limits { max_dimension: max },
                            )
                            .map_err(|error| Fault::denied(error.to_string()))?
                        }
                    }
                    ImageData::Svg(svg) => svg
                        .rasterize(edge)
                        .map_err(|error| Fault::denied(error.to_string()))?,
                };
                let mips: Vec<_> = zgui_static_core::image_mips(&decoded)
                    .into_iter()
                    .map(|level| zgui_paint::content::MipLevel {
                        size: level.size,
                        texels: level.texels,
                    })
                    .collect();
                entry.insert((decoded, mips))
            }
        };
        content
            .set_image_shared_mipped(
                ReplacedId::new(*node),
                handle,
                decoded.size,
                natural,
                decoded.texels.clone(),
                mips.clone(),
            )
            .map_err(|error| Fault::denied(error.to_string()))?;
    }
    Ok(())
}

fn secure_denied() -> Fault {
    Fault::new(
        "ERR_SECURE_CAPTURE_DENIED",
        "capture target or sampled pixels overlap a secure subtree",
    )
}

fn clear_region(frame: &Frame, interior: PixelRect) -> Result<ClearedRegion> {
    let scene = SceneGeometry {
        layout: &frame.layout,
        placements: &frame.placements,
        surface: frame.content_surface(),
        scale: frame.scale,
    };
    let limits = WorkingLimits {
        max_axis: wire::MAX_RAW_DIMENSION,
        max_bytes: wire::MAX_RASTER_BYTES,
    };
    ClearedRegion::verify(&scene, interior, Some(limits), |fragment| {
        frame.secure_fragment(fragment)
    })
    .map_err(map_capture_error)
}

fn map_capture_error(error: CaptureCoreError) -> Fault {
    match error {
        CaptureCoreError::SecureInk => secure_denied(),
        CaptureCoreError::WorkingLimitExceeded => {
            Fault::limit("raster working rectangle exceeds 8192 pixels per axis or 64 MiB")
        }
        other => Fault::invalid(other.to_string()),
    }
}

fn pixel_cover([left, top, right, bottom]: [f64; 4]) -> Result<PixelRect> {
    let [left, top, right, bottom] = [left.floor(), top.floor(), right.ceil(), bottom.ceil()];
    // This also bounds signed differences when a write and a read extent are unioned.
    const MAX_COORD: f64 = (1 << 24) as f64;
    if ![left, top, right, bottom]
        .into_iter()
        .all(|v| v.abs() <= MAX_COORD)
    {
        return Err(Fault::limit("raster coordinates exceed device pixel range"));
    }
    let out = PixelRect::from_corners(
        Point::new(left as i32, top as i32),
        Point::new(right as i32, bottom as i32),
    );
    if !allowed_size(out) {
        return Err(Fault::limit(
            "requested raster exceeds 8192 pixels per axis or 64 MiB",
        ));
    }
    Ok(out)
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

fn raw_bytes(rect: PixelRect) -> usize {
    rect.size.width as usize * rect.size.height as usize * 4
}

fn allowed_size(rect: PixelRect) -> bool {
    (1..=wire::MAX_RAW_DIMENSION).contains(&rect.size.width)
        && (1..=wire::MAX_RAW_DIMENSION).contains(&rect.size.height)
        && raw_bytes(rect) <= wire::MAX_RASTER_BYTES
}
