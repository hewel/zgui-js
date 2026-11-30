use std::collections::HashMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use zgui_atlas::AtlasLimits;
use zgui_bits::DamageSet;
use zgui_color::Color;
use zgui_dom::host::replaced::ReplacedId;
use zgui_geom::{Device, DevicePx, Edges, Matrix4, Point, Rect, Scale, Size};
use zgui_layout::fragment::{ink::shadow_extent, transform::placed};
use zgui_paint::{ContentCache, PaintInput, Painter, VectorCache, read_extent_of};
use zgui_render::{FrameOutcome, RenderTarget, Renderer};
use zgui_render_wgpu::{SharedGraphics, wgpu::TextureFormat};
use zgui_scene::{Paint, Placements, Quad};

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
        let working = working_rect(frame, interior)?;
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
        let mut pixels = crop_rgba(pixels?, working, interior);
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
                output.png_base64 = Some(encode_png(&mut pixels, pixel_width, pixel_height)?);
                output.premultiplied = false;
            }
            Delivery::RawRgbaBase64 => output.raw_rgba_base64 = Some(STANDARD.encode(pixels)),
            Delivery::RasterSocket { ticket, raster_key } => {
                let (socket, frame) =
                    socket_frame.expect("rasterSocket delivery was checked before rendering");
                socket.send(&frame, &pixels)?;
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

fn working_rect(frame: &Frame, interior: PixelRect) -> Result<PixelRect> {
    let extent = frame.content_surface();
    let window = PixelRect::new(
        Point::new(0, 0),
        Size::new(
            (extent.width.0.round() as i32).max(interior.right()),
            (extent.height.0.round() as i32).max(interior.bottom()),
        ),
    );
    let mut working = interior;
    let mut reads = Vec::new();
    let mut secure = Vec::new();
    let target = device_rect(interior);
    frame.layout.each_fragment(|fragment| {
        if let Some(extent) = read_extent_of(&frame.layout, fragment.key, frame.scale) {
            let bounds = fragment.on_device(extent.bounds, &frame.placements);
            let source = fragment.on_device(extent.source, &frame.placements);
            reads.push((bounds, source));
        }
        if let Some(box_) = frame.layout.get(fragment.box_)
            && matches!(fragment.kind, zgui_layout::FragmentKind::Box)
            && let Some(shadow) = shadow_extent(&box_.style, fragment.border_box, frame.scale)
        {
            let shadow = placed::onto_device(shadow, fragment.transform, &frame.placements);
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
        if frame.secure_fragment(fragment) {
            let matrix = fragment.transform.and_then(|id| frame.placements.get(id));
            // The projection of a perspective transform crossing the eye is not bounded by its
            // corners. Treat uncertain coverage as secure rather than certifying it clear.
            let unbounded = matrix.is_some_and(|m| {
                m.columns[0][3] != 0.0 || m.columns[1][3] != 0.0 || m.columns[3][3] <= 0.0
            });
            let ink = fragment.device_ink(&frame.placements);
            secure.push((ink, unbounded));
        }
    });
    // Each finite-support effect can contribute its halo at most once to a dependency path.
    // Sum the halos of reachable effects, not their entire panel areas: a 23k-wide backdrop
    // doesn't need a 23k-wide buffer to resolve a tile in its middle.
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
        if !allowed_size(working) {
            break;
        }
    }
    if secure
        .into_iter()
        .any(|(ink, unbounded)| unbounded || !finite(ink) || ink.intersects(device_rect(working)))
    {
        return Err(secure_denied());
    }
    if !allowed_size(working) {
        return Err(Fault::limit(
            "raster working rectangle exceeds 8192 pixels per axis or 64 MiB",
        ));
    }
    Ok(working)
}

fn finite(rect: DeviceRect) -> bool {
    [rect.left(), rect.top(), rect.right(), rect.bottom()]
        .into_iter()
        .all(|v| v.0.is_finite())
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

fn raw_bytes(rect: PixelRect) -> usize {
    rect.size.width as usize * rect.size.height as usize * 4
}

fn allowed_size(rect: PixelRect) -> bool {
    (1..=wire::MAX_RAW_DIMENSION).contains(&rect.size.width)
        && (1..=wire::MAX_RAW_DIMENSION).contains(&rect.size.height)
        && raw_bytes(rect) <= wire::MAX_RASTER_BYTES
}

fn crop_rgba(
    readback: zgui_render_wgpu::Pixels,
    working: PixelRect,
    interior: PixelRect,
) -> Vec<u8> {
    let bgra = readback.is_bgra();
    let mut bytes = readback.into_bytes();
    if working != interior {
        let x = (interior.origin.x - working.origin.x) as usize * 4;
        let y = (interior.origin.y - working.origin.y) as usize;
        let stride = working.size.width as usize * 4;
        let row = interior.size.width as usize * 4;
        for i in 0..interior.size.height as usize {
            let first = (y + i) * stride + x;
            bytes.copy_within(first..first + row, i * row);
        }
        bytes.truncate(raw_bytes(interior));
    }
    if bgra {
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    bytes
}

fn encode_png(pixels: &mut [u8], width: u32, height: u32) -> Result<String> {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let a = u16::from(pixel[3]);
        if a == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = (u16::from(*channel) * 255 + a / 2)
                .checked_div(a)
                .unwrap_or(0)
                .min(255) as u8;
        }
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(pixels))
        .map_err(|error| Fault::invalid(format!("PNG encoding failed: {error}")))?;
    if png.len().div_ceil(3) * 4 > wire::FRAME_LIMIT - 4096 {
        return Err(Fault::limit("base64 PNG exceeds the control frame limit"));
    }
    Ok(STANDARD.encode(png))
}
