use std::collections::HashMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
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
    document::Frame,
    raster_socket::{self, RasterSocket},
    resources::{ImageData, Images, Resources},
    wire::{self, ColorScheme, Delivery, Fault, Raster, RasterResult, Result, TextAa},
};

const NO_BOX: &str = "ERR_NO_LAYOUT_BOX";
const GPU_UNAVAILABLE: &str = "ERR_GPU_UNAVAILABLE";
const DEVICE_LOST: &str = "ERR_DEVICE_LOST";

type DeviceRect = Rect<DevicePx, Device>;
type PixelRect = Rect<i32, Device>;

pub(crate) fn logical_rect(frame: &Frame, request: &Raster) -> Result<wire::Rect> {
    let node = *frame
        .keys
        .get(&request.target_key)
        .ok_or_else(|| Fault::new(NO_BOX, "unknown target key"))?;
    if frame.secure_target(node) {
        return Err(secure_denied());
    }
    let metrics = frame
        .metrics(node)
        .ok_or_else(|| Fault::new(NO_BOX, "target has no layout box"))?;
    let target = wire::Rect::from_device(metrics.border_box, f64::from(frame.scale));
    if target.width <= 0.0 || target.height <= 0.0 {
        return Err(Fault::new(NO_BOX, "target has no positive layout box"));
    }
    let Some(crop) = request.crop else {
        return Ok(target);
    };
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
    Ok(wire::Rect {
        x: target.x + crop.x,
        y: target.y + crop.y,
        ..crop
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

pub(crate) struct Graphics {
    gpu: Option<SharedGraphics>,
    socket: Option<RasterSocket>,
}

impl Graphics {
    pub(crate) fn new(socket: Option<RasterSocket>) -> Self {
        Self { gpu: None, socket }
    }

    pub fn raster<'a>(
        &mut self,
        frame: &mut Frame,
        resources: &Resources,
        images: &Images,
        layout_id: &'a str,
        logical: wire::Rect,
        request: &'a Raster,
    ) -> Result<RasterResult<'a>> {
        let interior = pixel_cover(logical, request.scale)?;
        let cleared = clear_region(frame, interior)?;
        let working = cleared.working();
        let pixel_width = interior.size.width as u32;
        let pixel_height = interior.size.height as u32;
        let socket_frame = match &request.delivery {
            Delivery::RasterSocket { ticket, raster_key } => {
                let frame =
                    raster_socket::image_frame(ticket, raster_key, pixel_width, pixel_height)?;
                let socket = self.socket.as_ref().ok_or_else(raster_socket::no_peer)?;
                socket.require_peer()?;
                Some((socket, frame))
            }
            _ => None,
        };
        if matches!(request.delivery, Delivery::RawRgbaBase64)
            && raw_bytes(interior).div_ceil(3) * 4 > wire::FRAME_LIMIT - 4096
        {
            return Err(Fault::limit("base64 RGBA exceeds the control frame limit"));
        }
        let size = working.size;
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
            opaque: request.opaque,
        };
        let mut renderer = graphics
            .renderer_offscreen(target, TextureFormat::Bgra8Unorm, false)
            .map_err(|error| Fault::new(GPU_UNAVAILABLE, error.to_string()))?;
        zgui_render_vector_vello::attach(&mut renderer, size);
        let mut capabilities = renderer.capabilities();
        capabilities.subpixel_text &= matches!(frame.text_aa, TextAa::Subpixel) && request.opaque;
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
        if request.opaque {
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
            opaque_surface: request.opaque,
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
        let mut output = RasterResult {
            layout_id,
            raster_key: None,
            ticket: None,
            pixel_width,
            pixel_height,
            logical_rect: logical,
            scale: request.scale,
            premultiplied: true,
            png_base64: None,
            raw_rgba_base64: None,
        };
        match &request.delivery {
            Delivery::PngBytes => {
                let png = cleared
                    .crop_png(view, BufferOrigin::Working, AlphaPolicy::StraightAlpha)
                    .map_err(map_capture_error)?;
                if png.len().div_ceil(3) * 4 > wire::FRAME_LIMIT - 4096 {
                    return Err(Fault::limit("base64 PNG exceeds the control frame limit"));
                }
                output.png_base64 = Some(STANDARD.encode(png));
                output.premultiplied = false;
            }
            Delivery::RawRgbaBase64 => {
                let raw = cleared
                    .crop_premultiplied_rgba(view, BufferOrigin::Working)
                    .map_err(map_capture_error)?;
                output.raw_rgba_base64 = Some(STANDARD.encode(raw));
            }
            Delivery::RasterSocket { ticket, raster_key } => {
                let raw = cleared
                    .crop_premultiplied_rgba(view, BufferOrigin::Working)
                    .map_err(map_capture_error)?;
                let (socket, frame) =
                    socket_frame.expect("rasterSocket delivery was checked before rendering");
                socket.send(&frame, &raw)?;
                output.raster_key = Some(raster_key);
                output.ticket = Some(ticket);
            }
        }
        Ok(output)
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

fn pixel_cover(rect: wire::Rect, scale: f64) -> Result<PixelRect> {
    let [left, top, right, bottom] = [
        (rect.x * scale).floor(),
        (rect.y * scale).floor(),
        ((rect.x + rect.width) * scale).ceil(),
        ((rect.y + rect.height) * scale).ceil(),
    ];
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
