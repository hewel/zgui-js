//! Headless static zgui layout and rasterization, in process or over the v1 control protocol.

mod api;
mod document;
mod raster;
mod raster_socket;
mod resources;
mod selection;
mod wire;

pub use api::{
    FrameTime, PrepareOptions, PreparedLayout, RasterBackground, RasterFormat, RasterImage,
    RasterOptions, RasterPixels, RasterReceipt, Rasterizer,
};
pub use raster_socket::RasterSocket;
pub use resources::{FontFace, FontFamily, ResourceSet};
pub use selection::{LogicalPoint, TextSelection};
pub use wire::{
    ColorScheme, Edges, Extent, Fault, FontFile, FontMode, LayoutMetricsDto as LayoutMetrics,
    MissingAsset, OwnedMissingAsset, Rect, ResourceConfig, StaticNode, Tag, TextAa,
};

/// Maximum physical width or height accepted for one offscreen raster capture.
pub const MAX_RAW_DIMENSION: u32 = wire::MAX_RAW_DIMENSION as u32;
/// Maximum raw RGBA8 byte size accepted for one offscreen raster capture.
pub const MAX_RASTER_BYTES: usize = wire::MAX_RASTER_BYTES;
/// Default upper bound on cached prepared layouts per renderer session.
pub const MAX_DOCUMENTS: usize = wire::MAX_DOCUMENTS;

/// Stable SHA-256 fingerprint of this renderer build, its locked dependency graph,
/// and any declared custom shaders.
#[must_use]
pub fn engine_fingerprint() -> String {
    let mut engine = Sha256::new();
    engine.update(include_bytes!("../../../Cargo.lock"));
    engine.update(concat!(env!("CARGO_PKG_VERSION"), ":static-render-v1"));
    zgui_render_wgpu::effect::declared_since(0, |id, program| {
        if let Some(effect) = zgui_scene::shader_declared_by_id(id) {
            engine.update(effect.name.as_bytes());
            engine.update([0]);
            engine.update(effect.reach.to_le_bytes());
            engine.update(Sha256::digest(program.representation));
            engine.update(Sha256::digest(program.source.as_bytes()));
        }
    });
    format!("{:x}", engine.finalize())
}

use std::{
    collections::{HashMap, VecDeque, hash_map::RandomState},
    hash::{BuildHasher, Hasher},
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
};

use crate::wire::{Delivery, Nodes, Op, Raster, RasterResult, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

/// Serves requests on one established daemon connection, until EOF or a framing/I/O failure.
///
/// # Errors
/// Returns an I/O error for a truncated or oversized frame, or a failed response write.
/// Request-level errors are sent to the peer and do not close the connection.
pub fn serve(connection: UnixStream) -> io::Result<()> {
    serve_control(connection, None)
}

/// Binds the optional raster delivery endpoint before connecting to the control peer.
///
/// # Errors
/// Returns an I/O error if either socket cannot be opened or control framing fails.
pub fn serve_with_raster_socket(
    control_path: &Path,
    raster_path: &Path,
    token: Option<String>,
) -> io::Result<()> {
    let socket = RasterSocket::bind(raster_path, token)?;
    serve_control(UnixStream::connect(control_path)?, Some(socket))
}

fn serve_control(
    mut connection: UnixStream,
    raster_socket: Option<RasterSocket>,
) -> io::Result<()> {
    let mut state = State::new(raster_socket);
    let mut request_bytes = Vec::new();
    let mut response = Response::default();
    loop {
        let mut header = [0; 4];
        match connection.read_exact(&mut header[..1]) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        connection.read_exact(&mut header[1..])?;
        let length = u32::from_be_bytes(header) as usize;
        if length > wire::FRAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control frame exceeds 32 MiB",
            ));
        }
        request_bytes.resize(length, 0);
        connection.read_exact(&mut request_bytes)?;
        match serde_json::from_slice::<Request>(&request_bytes) {
            Ok(Request { request_id, op }) => {
                if let Err(fault) = state.process(&request_id, op, &mut response) {
                    response.error(&request_id, &fault)?;
                }
            }
            Err(error) => {
                let identity = serde_json::from_slice::<Identity<'_>>(&request_bytes).ok();
                let id = identity
                    .as_ref()
                    .map_or("", |identity| identity.request_id.as_ref());
                response.error(id, &Fault::invalid(error.to_string()))?;
            }
        }
        let length = response.bytes.len() as u32;
        connection.write_all(&length.to_be_bytes())?;
        connection.write_all(&response.bytes)?;
    }
}

#[derive(Deserialize)]
struct Request {
    #[serde(rename = "requestId")]
    request_id: String,
    #[serde(flatten)]
    op: Op,
}

#[derive(Deserialize)]
struct Identity<'a> {
    #[serde(borrow, rename = "requestId")]
    request_id: std::borrow::Cow<'a, str>,
}

#[derive(Default)]
struct Response {
    bytes: Vec<u8>,
    over_limit: bool,
}

impl Write for Response {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > wire::FRAME_LIMIT - self.bytes.len() {
            self.over_limit = true;
            return Err(io::Error::other("response exceeds 32 MiB"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Response {
    fn finish(&mut self, request_id: &str, result: impl Serialize) -> Result<()> {
        #[derive(Serialize)]
        struct Success<'a, T> {
            #[serde(rename = "requestId")]
            request_id: &'a str,
            ok: bool,
            result: T,
        }
        self.bytes.clear();
        self.over_limit = false;
        serde_json::to_writer(
            &mut *self,
            &Success {
                request_id,
                ok: true,
                result,
            },
        )
        .map_err(|error| {
            if self.over_limit {
                Fault::limit("response exceeds 32 MiB")
            } else {
                Fault::invalid(error.to_string())
            }
        })
    }

    fn error(&mut self, request_id: &str, error: &Fault) -> io::Result<()> {
        #[derive(Serialize)]
        struct Failure<'a> {
            #[serde(rename = "requestId")]
            request_id: &'a str,
            ok: bool,
            error: &'a Fault,
        }
        self.bytes.clear();
        let failure = Failure {
            request_id,
            ok: false,
            error,
        };
        if serde_json::to_writer(&mut *self, &failure).is_err() {
            self.bytes.clear();
            serde_json::to_writer(
                self,
                &Failure {
                    request_id: "",
                    ok: false,
                    error: &Fault::limit("error response exceeds 32 MiB"),
                },
            )?;
        }
        Ok(())
    }
}

struct State {
    incarnation: String,
    engine_fingerprint: String,
    next: u64,
    rasterizer: Rasterizer,
    raster_socket: Option<RasterSocket>,
    resources: VecDeque<(String, ResourceSet)>,
    prepared: VecDeque<(String, PreparedLayout)>,
    gestures: HashMap<String, (String, u64)>,
}

impl State {
    fn new(raster_socket: Option<RasterSocket>) -> Self {
        let mut random = RandomState::new().build_hasher();
        random.write_u32(std::process::id());
        let incarnation = format!("{:016x}", random.finish());
        Self {
            incarnation,
            engine_fingerprint: engine_fingerprint(),
            next: 0,
            rasterizer: Rasterizer::new(),
            raster_socket,
            resources: VecDeque::new(),
            prepared: VecDeque::new(),
            gestures: HashMap::new(),
        }
    }

    fn id(&mut self, kind: &str) -> String {
        self.next += 1;
        format!("{kind}-{}-{}", self.incarnation, self.next)
    }

    fn resources(&mut self, id: Option<&str>) -> Result<&ResourceSet> {
        if let Some(id) = id {
            return self
                .resources
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, resources)| resources)
                .ok_or_else(|| Fault::denied("unknown resource set"));
        }
        if self.resources.is_empty() {
            let resources = ResourceSet::load(ResourceConfig::default())?;
            let id = self.id("resources");
            self.resources.push_back((id, resources));
        }
        self.resources
            .back()
            .map(|(_, resources)| resources)
            .ok_or_else(|| Fault::denied("no resource set"))
    }

    fn process(&mut self, request: &str, op: Op, response: &mut Response) -> Result<()> {
        match op {
            Op::Hello { protocol_version: 1 } => response.finish(request, json!({
                "protocolVersion": 1, "engineFingerprint": self.engine_fingerprint, "incarnation": self.incarnation,
                "limits": { "maxRawDimension": wire::MAX_RAW_DIMENSION, "maxRasterBytes": wire::MAX_RASTER_BYTES, "maxPreparedDocuments": wire::MAX_DOCUMENTS },
            })),
            Op::Hello { protocol_version } => Err(Fault::new("ERR_PROTOCOL_VERSION", format!("unsupported control protocol version {protocol_version}"))),
            Op::ConfigureResources(config) => {
                let resources = ResourceSet::load(config)?;
                let id = self.id("resources");
                response.finish(request, json!({ "resourceSetId": id, "fontFingerprint": resources.font_fingerprint() }))?;
                if self.resources.len() == wire::MAX_DOCUMENTS { self.resources.pop_front(); }
                self.resources.push_back((id, resources));
                Ok(())
            }
            Op::ListFonts { resource_set_id } => {
                #[derive(Serialize)]
                struct Fonts<'a> { families: &'a [FontFamily] }
                let resources = self.resources(resource_set_id.as_deref())?;
                response.finish(request, Fonts { families: resources.font_families() })
            }
            Op::Prepare { logical_key, resource_set_id, spec } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct PreparedResult<'a> {
                    layout_id: &'a str, logical_key: &'a str, logical_width: f64, logical_height: f64,
                    has_secure_nodes: bool, secure_keys: &'a [String], missing_assets: Vec<MissingAsset<'a>>, nodes: Nodes,
                }
                let prepared = PreparedLayout::prepare_spec(spec, 1.0, FrameTime::default(), || {
                    self.resources(resource_set_id.as_deref()).cloned()
                })?;
                let Extent { width: logical_width, height: logical_height } = prepared.logical_size();
                let id = self.id("layout");
                response.finish(request, PreparedResult { layout_id: &id, logical_key: &logical_key,
                    logical_width, logical_height,
                    has_secure_nodes: !prepared.secure_keys().is_empty(), secure_keys: prepared.secure_keys(),
                    missing_assets: prepared.missing_assets(), nodes: prepared.all_metrics() })?;
                if self.prepared.len() == wire::MAX_DOCUMENTS
                    && let Some((id, _)) = self.prepared.pop_front()
                { self.gestures.retain(|_, (base, _)| *base != id); }
                self.prepared.push_back((id, prepared));
                Ok(())
            }
            Op::Hit { layout_id, x, y, input_seq } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Hit<'a> {
                    layout_id: &'a str,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    input_seq: Option<u64>,
                    hit_key: Option<&'a str>, chain: Vec<&'a str>,
                }
                let prepared = prepared_mut(&mut self.prepared, &layout_id)?;
                let chain = prepared.hit_test(LogicalPoint { x, y })?;
                response.finish(request, Hit { layout_id: &layout_id, input_seq, hit_key: chain.last().copied(), chain })
            }
            Op::Raster { layout_id, raster } => {
                let prepared = prepared_mut(&mut self.prepared, &layout_id)?;
                let output = rasterize_wire(
                    &mut self.rasterizer,
                    self.raster_socket.as_ref(),
                    prepared,
                    &layout_id,
                    &raster,
                )?;
                response.finish(request, output)
            }
            Op::PreviewConstraints { base_layout_id, gesture_id, seq, viewport, root_style_patch, raster } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Preview<'a> {
                    gesture_id: &'a str, seq: u64, logical_width: f64, logical_height: f64, nodes: Nodes,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    raster: Option<RasterResult<'a>>,
                }
                let prepared = prepared_mut(&mut self.prepared, &base_layout_id)?;
                if let Some((base, previous)) = self.gestures.get(&gesture_id) {
                    if base != &base_layout_id || seq <= *previous {
                        return Err(Fault::invalid("preview sequence must advance on the same base layout"));
                    }
                } else if self.gestures.len() >= wire::MAX_DOCUMENTS {
                    return Err(Fault::limit("too many active preview gestures"));
                }
                let mut preview = prepared.preview_constraints(viewport, &root_style_patch)?;
                let Extent { width: logical_width, height: logical_height } = preview.logical_size();
                let raster = raster.as_ref().map(|raster| rasterize_wire(
                    &mut self.rasterizer,
                    self.raster_socket.as_ref(),
                    &mut preview,
                    &base_layout_id,
                    raster,
                )).transpose()?;
                response.finish(request, Preview { gesture_id: &gesture_id, seq, logical_width, logical_height,
                    nodes: preview.all_metrics(), raster })?;
                self.gestures.insert(gesture_id, (base_layout_id, seq));
                Ok(())
            }
            Op::EndPreview { gesture_id } => {
                self.gestures.remove(&gesture_id);
                response.finish(request, json!({ "gestureId": gesture_id }))
            }
            Op::Release { layout_id } => {
                let index = self.prepared.iter().position(|(id, _)| *id == layout_id);
                if let Some(index) = index {
                    self.prepared.remove(index);
                    self.gestures.retain(|_, (base, _)| *base != layout_id);
                }
                response.finish(request, json!({ "released": index.is_some() }))
            }
        }
    }
}

fn prepared_mut<'a>(
    documents: &'a mut VecDeque<(String, PreparedLayout)>,
    id: &str,
) -> Result<&'a mut PreparedLayout> {
    documents
        .iter_mut()
        .find(|(key, _)| key == id)
        .map(|(_, prepared)| prepared)
        .ok_or_else(|| Fault::new("ERR_LAYOUT_EVICTED", "unknown, released or evicted layout"))
}

fn rasterize_wire<'a>(
    rasterizer: &mut Rasterizer,
    socket: Option<&RasterSocket>,
    layout: &mut PreparedLayout,
    layout_id: &'a str,
    request: &'a Raster,
) -> Result<RasterResult<'a>> {
    let options = RasterOptions {
        crop: request.crop,
        background: if request.opaque {
            RasterBackground::Opaque
        } else {
            RasterBackground::Transparent
        },
        format: match request.delivery {
            Delivery::PngBytes => RasterFormat::Png,
            _ => RasterFormat::PremultipliedRgba,
        },
    };
    if let Delivery::RasterSocket { ticket, raster_key } = &request.delivery {
        let receipt = match socket {
            Some(socket) => rasterizer.rasterize_to_socket(
                socket,
                layout,
                &request.target_key,
                request.scale,
                options,
                ticket,
                raster_key,
            )?,
            None => {
                // Run geometry, working-limit, and secure-ink checks before reporting missing peer.
                let scale_f32 = raster::validate_scale(request.scale)?;
                let target =
                    raster::raster_target(&layout.baseline, &request.target_key, options.crop)?;
                let scaled;
                let frame = if scale_f32 == layout.baseline.scale {
                    &layout.baseline
                } else {
                    scaled = layout.source.compose(
                        &layout.spec,
                        layout.baseline.viewport,
                        &layout.root_style_patch,
                        scale_f32,
                    )?;
                    &scaled
                };
                let region = raster::RasterRegion::verify_scaled(frame, target, request.scale)?;
                let (width, height) = region.dimensions();
                let _ = raster_socket::image_frame(ticket, raster_key, width, height)?;
                return Err(raster_socket::no_peer());
            }
        };
        return Ok(RasterResult {
            layout_id,
            raster_key: Some(raster_key),
            ticket: Some(ticket),
            pixel_width: receipt.pixel_width,
            pixel_height: receipt.pixel_height,
            logical_rect: receipt.logical_rect,
            scale: receipt.scale,
            premultiplied: true,
            png_base64: None,
            raw_rgba_base64: None,
        });
    }
    if matches!(request.delivery, Delivery::RawRgbaBase64) {
        let scale_f32 = raster::validate_scale(request.scale)?;
        let target = raster::raster_target(&layout.baseline, &request.target_key, options.crop)?;
        let scaled;
        let frame = if scale_f32 == layout.baseline.scale {
            &layout.baseline
        } else {
            scaled = layout.source.compose(
                &layout.spec,
                layout.baseline.viewport,
                &layout.root_style_patch,
                scale_f32,
            )?;
            &scaled
        };
        let region = raster::RasterRegion::verify_scaled(frame, target, request.scale)?;
        if base64_exceeds_limit(region.raw_bytes()) {
            return Err(Fault::limit("base64 RGBA exceeds the control frame limit"));
        }
    }
    let image =
        rasterizer.rasterize_at_scale(layout, &request.target_key, request.scale, options)?;
    let mut output = RasterResult {
        layout_id,
        raster_key: None,
        ticket: None,
        pixel_width: image.pixel_width,
        pixel_height: image.pixel_height,
        logical_rect: image.logical_rect,
        scale: image.scale,
        premultiplied: true,
        png_base64: None,
        raw_rgba_base64: None,
    };
    match image.pixels {
        RasterPixels::StraightRgba(_) => unreachable!("v1 requests only PNG or premultiplied RGBA"),
        RasterPixels::Png(png) => {
            if base64_exceeds_limit(png.len()) {
                return Err(Fault::limit("base64 PNG exceeds the control frame limit"));
            }
            output.png_base64 = Some(STANDARD.encode(png));
            output.premultiplied = false;
        }
        RasterPixels::PremultipliedRgba(raw) => {
            output.raw_rgba_base64 = Some(STANDARD.encode(raw));
        }
    }
    Ok(output)
}

fn base64_exceeds_limit(bytes: usize) -> bool {
    bytes.div_ceil(3) * 4 > wire::FRAME_LIMIT - 4096
}
