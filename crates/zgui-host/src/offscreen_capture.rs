//! Shared offscreen `wgpu` capture renderer, straight-alpha/opaque RGBA conversion, and PNG encoding.
//!
//! Shared between deterministic `preview` frame capture and persistent `--headless` /
//! `captureNodePng` runtime offscreen readback so both paths execute identical pixel conversion.

use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};

use zgui::{
    atlas::TextureSink,
    bits::DamageSet,
    platform::SurfaceId,
    render::{self, FrameOutcome, RenderTarget, Renderer},
    scene::Scene,
};
use zgui_render_wgpu::{Builder, Pixels, WgpuRenderer, wgpu};

/// Pixel rectangle within a presented offscreen target, in physical device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A readback belongs to a successful presentation, not merely the latest draw attempt.
pub(crate) struct PresentedPixels {
    pub pixels: Pixels,
    pub draw_id: u64,
    pub presentation_id: u64,
    pub configuration_id: u64,
    pub target: RenderTarget,
}

#[derive(Clone, Copy)]
pub(crate) struct CaptureState {
    pub draw_id: u64,
    pub presentation_id: u64,
    pub configuration_id: u64,
    pub presented_draw: Option<u64>,
}

#[derive(Default)]
struct State {
    requested: bool,
    draw_id: u64,
    presentation_id: u64,
    configuration_id: u64,
    last_outcome: Option<FrameOutcome>,
    presented_draw: Option<u64>,
    target: Option<RenderTarget>,
    device_identity: usize,
    pixels: Option<PresentedPixels>,
    metadata: serde_json::Value,
}

/// UI-thread evidence sink. Requesting pixels never requests a redraw or advances time.
#[derive(Clone, Default)]
pub(crate) struct CaptureHandle(Rc<RefCell<State>>);

impl CaptureHandle {
    /// Release all presentation ownership before a native document is replaced.
    /// Sequence counters stay monotonic; a new renderer must present before readback is valid.
    pub fn retire(&self) {
        let mut state = self.0.borrow_mut();
        state.requested = false;
        state.last_outcome = None;
        state.presented_draw = None;
        state.target = None;
        state.device_identity = 0;
        state.pixels = None;
        state.metadata = serde_json::Value::Null;
    }

    pub fn request(&self) {
        let mut state = self.0.borrow_mut();
        state.requested = true;
        state.pixels = None;
    }

    pub fn take(&self) -> Option<PresentedPixels> {
        self.0.borrow_mut().pixels.take()
    }

    pub fn last_outcome(&self) -> Option<FrameOutcome> {
        self.0.borrow().last_outcome
    }

    pub fn metadata(&self) -> serde_json::Value {
        self.0.borrow().metadata.clone()
    }

    pub fn state(&self) -> CaptureState {
        let state = self.0.borrow();
        CaptureState {
            draw_id: state.draw_id,
            presentation_id: state.presentation_id,
            configuration_id: state.configuration_id,
            presented_draw: state.presented_draw,
        }
    }

    /// Reads an already-presented idle frame without drawing it again. The caller must supply
    /// this handle's window renderer; its forwarded backend identity is checked before reading.
    pub fn read_current(&self, renderer: &dyn Renderer) -> Result<PresentedPixels, String> {
        let inner = renderer
            .as_any()
            .and_then(|any| any.downcast_ref::<WgpuRenderer>())
            .ok_or_else(|| "the window has no offscreen wgpu renderer".to_owned())?;
        let state = self.0.borrow();
        let draw_id = state
            .presented_draw
            .ok_or_else(|| "no frame has been presented at the current configuration".to_owned())?;
        if inner.gpu().as_ref() as *const _ as usize != state.device_identity {
            return Err("the renderer does not belong to this capture handle".to_owned());
        }
        let target = state
            .target
            .ok_or_else(|| "the target is not configured".to_owned())?;
        let pixels = inner
            .read_presented()
            .ok_or_else(|| "the presented target is not readable".to_owned())?;
        Ok(PresentedPixels {
            pixels,
            draw_id,
            presentation_id: state.presentation_id,
            configuration_id: state.configuration_id,
            target,
        })
    }
}

/// Shared UI-thread registry mapping live `SurfaceId`s to their offscreen [`CaptureHandle`].
#[derive(Clone, Default)]
pub(crate) struct CaptureRegistry(Rc<RefCell<HashMap<SurfaceId, CaptureHandle>>>);

impl CaptureRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers and returns a fresh [`CaptureHandle`] for `surface`, retiring any prior handle.
    pub fn register(&self, surface: SurfaceId) -> CaptureHandle {
        let handle = CaptureHandle::default();
        if let Some(previous) = self.0.borrow_mut().insert(surface, handle.clone()) {
            previous.retire();
        }
        handle
    }

    /// Inserts an externally created [`CaptureHandle`] (used by `preview`'s `FrameObservers`).
    pub fn insert(&self, surface: SurfaceId, handle: CaptureHandle) {
        self.0.borrow_mut().insert(surface, handle);
    }

    pub fn get(&self, surface: SurfaceId) -> Option<CaptureHandle> {
        self.0.borrow().get(&surface).cloned()
    }
}

/// Minimal no-op [`zgui::runtime::FrameProbe`] enabling `Window::completed_frame` coherence tracking
/// in `--headless` mode when `--dev-inspect` is not attached.
pub(crate) fn coherence_probe() -> Rc<dyn zgui::runtime::FrameProbe> {
    struct CoherenceProbe;
    impl zgui::runtime::FrameProbe for CoherenceProbe {
        fn frame_ended(&self, _window: &zgui::runtime::Window) {}
    }
    Rc::new(CoherenceProbe)
}

pub(crate) fn renderer_factory(
    mut handle: impl FnMut(SurfaceId) -> CaptureHandle + 'static,
) -> zgui::runtime::RendererFactory {
    Box::new(move |surface, target| {
        // Runtime owns the extent, scale and opacity policy. Do not reconstruct this target
        // from surface dimensions: those may still describe the preceding configure.
        let mut inner = Builder::new()
            .offscreen(target, wgpu::TextureFormat::Bgra8Unorm, false)
            .map_err(zgui::runtime::AppError::GpuUnavailable)?;
        zgui_render_vector_vello::attach(&mut inner, target.size);
        let renderer = CaptureRenderer {
            inner,
            handle: handle(surface.id()),
            target,
        };
        renderer.update_metadata();
        {
            let mut state = renderer.handle.0.borrow_mut();
            state.target = Some(target);
            state.configuration_id += 1;
            state.presented_draw = None;
        }
        Ok(Box::new(renderer) as Box<dyn Renderer>)
    })
}

struct CaptureRenderer {
    inner: WgpuRenderer,
    handle: CaptureHandle,
    target: RenderTarget,
}

impl CaptureRenderer {
    fn update_metadata(&self) {
        let info = self.inner.gpu().adapter().get_info();
        let formats = self.inner.formats();
        let mut state = self.handle.0.borrow_mut();
        state.device_identity = self.inner.gpu().as_ref() as *const _ as usize;
        state.metadata = serde_json::json!({
            "adapter": info.name,
            "backend": format!("{:?}", info.backend),
            "deviceType": format!("{:?}", info.device_type),
            "vendor": info.vendor,
            "device": info.device,
            "driver": info.driver,
            "driverInfo": info.driver_info,
            "targetFormat": format!("{:?}", formats.surface),
            "sceneFormat": format!("{:?}", formats.scene),
            "scratchFormat": format!("{:?}", formats.scratch),
            "srgbTier": format!("{:?}", formats.tier),
            "alphaMode": format!("{:?}", capture_alpha_mode(self.target, formats.alpha_mode)),
            "storedColor": "premultiplied-gamma-encoded",
            "pngColor": "straight-alpha-gamma-encoded",
            "conversionRevision": 1,
            "additionalTransferConversion": false,
            "compositorTransparencyValidated": false,
        });
    }

    fn observe(&mut self, outcome: FrameOutcome) {
        if matches!(outcome, FrameOutcome::Recovered) {
            self.update_metadata();
        }
        let mut state = self.handle.0.borrow_mut();
        state.draw_id += 1;
        state.last_outcome = Some(outcome);
        if matches!(outcome, FrameOutcome::Recovered) {
            state.presented_draw = None;
            state.pixels = None;
        }
        if matches!(outcome, FrameOutcome::Presented(_)) {
            state.presentation_id += 1;
            state.presented_draw = Some(state.draw_id);
            if state.requested {
                state.requested = false;
                state.pixels = self.inner.read_presented().map(|pixels| PresentedPixels {
                    pixels,
                    draw_id: state.draw_id,
                    presentation_id: state.presentation_id,
                    configuration_id: state.configuration_id,
                    target: self.target,
                });
            }
        }
    }
}

pub(crate) fn capture_alpha_mode(
    target: RenderTarget,
    backend: wgpu::CompositeAlphaMode,
) -> wgpu::CompositeAlphaMode {
    if target.opaque {
        backend
    } else {
        wgpu::CompositeAlphaMode::PreMultiplied
    }
}

impl Renderer for CaptureRenderer {
    fn capabilities(&self) -> render::RenderCapabilities {
        self.inner.capabilities()
    }
    fn configure(&mut self, target: RenderTarget) {
        let mut state = self.handle.0.borrow_mut();
        // An unchanged offscreen target keeps its last presented texture.
        if state.target == Some(target) {
            return;
        }
        let opacity_changed = self.target.opaque != target.opaque;
        self.inner.configure(target);
        self.target = target;
        state.target = Some(target);
        state.configuration_id += 1;
        state.presented_draw = None;
        state.pixels = None;
        drop(state);
        if opacity_changed {
            self.update_metadata();
        }
    }
    fn target(&self) -> Option<RenderTarget> {
        Some(self.target)
    }
    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        let outcome = self.inner.draw(scene, damage);
        self.observe(outcome);
        outcome
    }
    fn shifts_composed_pixels(&self) -> bool {
        self.inner.shifts_composed_pixels()
    }
    fn composed_survives_configure(&self) -> bool {
        self.inner.composed_survives_configure()
    }
    fn shift_composed(&mut self, shift: render::ScrollShift) {
        self.inner.shift_composed(shift);
    }
    fn register_external(&mut self, texture: render::ExternalTexture) -> render::TextureHandle {
        self.inner.register_external(texture)
    }
    fn release_external(&mut self, handle: render::TextureHandle) {
        self.inner.release_external(handle);
    }
    fn memory(&self) -> render::MemoryReport {
        self.inner.memory()
    }
    fn vector_status(&self) -> render::VectorStatus {
        self.inner.vector_status()
    }
    fn target_pool(&self) -> render::TargetPoolReport {
        self.inner.target_pool()
    }
    fn release_cached_targets(&mut self) -> u64 {
        self.inner.release_cached_targets()
    }
    fn release_idle_resources(&mut self) -> u64 {
        self.inner.release_idle_resources()
    }
    // Offscreen capture has no swapchain handover; avoid leaking real-wall GPU acquisition jitter.
    fn acquire_block(&self) -> Duration {
        Duration::ZERO
    }
    fn present_held(&mut self) -> FrameOutcome {
        let outcome = self.inner.present_held();
        self.observe(outcome);
        outcome
    }
    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self.inner.texture_sink()
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        self.inner.as_any_mut()
    }
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        self.inner.as_any()
    }
    fn surface_cache_supported(&self) -> bool {
        self.inner.surface_cache_supported()
    }
    fn surface_cache_begin_frame(&mut self) {
        self.inner.surface_cache_begin_frame();
    }
    fn surface_cache_epoch(&self, surface_id: u64) -> Option<render::SurfaceGridEpoch> {
        self.inner.surface_cache_epoch(surface_id)
    }
    fn set_surface_cache_epoch(&mut self, surface_id: u64, epoch: render::SurfaceGridEpoch) {
        self.inner.set_surface_cache_epoch(surface_id, epoch);
    }
    fn lookup_surface_tile(
        &mut self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<render::SurfaceTileInfo> {
        self.inner.lookup_surface_tile(surface_id, content_gen, tx, ty)
    }
    fn pin_surface_tile(&mut self, id: zgui::scene::SurfaceTileId) -> bool {
        self.inner.pin_surface_tile(id)
    }
    fn reserve_surface_tile(
        &mut self,
        spec: render::SurfaceTileSpec,
    ) -> Option<zgui::scene::SurfaceTileId> {
        self.inner.reserve_surface_tile(spec)
    }
    fn retire_surface_cache(&mut self, surface_id: u64) {
        self.inner.retire_surface_cache(surface_id);
    }
    fn surface_cache_stats(&self) -> render::SurfaceCacheStats {
        self.inner.surface_cache_stats()
    }
    fn set_surface_cache_budget(&mut self, bytes: u64) {
        self.inner.set_surface_cache_budget(bytes);
    }
}

pub(crate) fn round_ratio_to_byte(numerator: u32, denominator: u32) -> u8 {
    let Some(rounded) = numerator
        .saturating_add(denominator / 2)
        .checked_div(denominator)
    else {
        return 0;
    };
    u8::try_from(rounded.min(u32::from(u8::MAX))).unwrap_or(u8::MAX)
}

pub(crate) fn straight_channel(channel: u8, alpha: u8) -> u8 {
    // At alpha zero RGB is canonical black.
    round_ratio_to_byte(u32::from(channel) * 255, u32::from(alpha))
}

pub(crate) fn convert_full_rgba(
    bytes: &[u8],
    width: u32,
    height: u32,
    bgra: bool,
    opaque: bool,
) -> Result<Vec<u8>, String> {
    let length = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|_| width > 0 && height > 0)
        .ok_or_else(|| "invalid readback extent".to_owned())?;
    if bytes.len() != length {
        return Err("readback rows are not tightly packed at the reported extent".to_owned());
    }
    let mut output = Vec::with_capacity(length);
    for pixel in bytes.as_chunks::<4>().0 {
        let [r, g, b, a] = if bgra {
            [pixel[2], pixel[1], pixel[0], pixel[3]]
        } else {
            [pixel[0], pixel[1], pixel[2], pixel[3]]
        };
        if opaque && a != 255 {
            return Err("opaque capture contains a pixel whose alpha is not 255".to_owned());
        }
        output.extend_from_slice(&[
            straight_channel(r, a),
            straight_channel(g, a),
            straight_channel(b, a),
            a,
        ]);
    }
    Ok(output)
}

pub(crate) fn rgba(pixels: &Pixels, opaque: bool) -> Result<Vec<u8>, String> {
    let size = pixels.size();
    let width = u32::try_from(size.width).map_err(|_| "invalid readback width".to_owned())?;
    let height = u32::try_from(size.height).map_err(|_| "invalid readback height".to_owned())?;
    convert_full_rgba(pixels.bytes(), width, height, pixels.is_bgra(), opaque)
}

pub(crate) fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut output, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer
            .write_image_data(rgba)
            .map_err(|error| error.to_string())?;
        writer.finish().map_err(|error| error.to_string())?;
    }
    Ok(output)
}

pub(crate) fn png(pixels: &Pixels, opaque: bool) -> Result<Vec<u8>, String> {
    let rgba = rgba(pixels, opaque)?;
    let size = pixels.size();
    encode_rgba_png(&rgba, size.width as u32, size.height as u32)
}

/// Crops `rect` from premultiplied offscreen `pixels` and encodes an 8-bit RGBA PNG.
///
/// When `opaque` is `true`, translucent premultiplied pixels are composited over opaque white
/// `[255, 255, 255, 255]` so capturing a node on a transparent root surface always succeeds.
/// When `opaque` is `false`, premultiplied pixels are converted to straight-alpha RGBA.
pub(crate) fn crop_png(pixels: &Pixels, rect: CropRect, opaque: bool) -> Result<Vec<u8>, String> {
    let size = pixels.size();
    let full_w = u32::try_from(size.width).map_err(|_| "invalid readback width".to_owned())?;
    let full_h = u32::try_from(size.height).map_err(|_| "invalid readback height".to_owned())?;
    if rect.width == 0 || rect.height == 0 {
        return Err("crop rectangle must have positive width and height".to_owned());
    }
    let end_x = rect
        .x
        .checked_add(rect.width)
        .filter(|&end| end <= full_w)
        .ok_or_else(|| "crop rectangle exceeds presented width".to_owned())?;
    let end_y = rect
        .y
        .checked_add(rect.height)
        .filter(|&end| end <= full_h)
        .ok_or_else(|| "crop rectangle exceeds presented height".to_owned())?;
    let bytes = pixels.bytes();
    let expected_len = (full_w as usize)
        .checked_mul(full_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "invalid readback byte length".to_owned())?;
    if bytes.len() != expected_len {
        return Err("readback rows are not tightly packed at the reported extent".to_owned());
    }
    let out_len = (rect.width as usize)
        .checked_mul(rect.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "cropped RGBA buffer exceeds addressable size".to_owned())?;
    let mut cropped = Vec::with_capacity(out_len);
    let bgra = pixels.is_bgra();
    let row_stride = (full_w as usize) * 4;
    for y in rect.y..end_y {
        let row_start = (y as usize) * row_stride + (rect.x as usize) * 4;
        let row_end = (y as usize) * row_stride + (end_x as usize) * 4;
        for pixel in bytes[row_start..row_end].as_chunks::<4>().0 {
            let [r, g, b, a] = if bgra {
                [pixel[2], pixel[1], pixel[0], pixel[3]]
            } else {
                [pixel[0], pixel[1], pixel[2], pixel[3]]
            };
            if opaque {
                let bg = 255_u8.saturating_sub(a);
                cropped.extend_from_slice(&[
                    r.saturating_add(bg),
                    g.saturating_add(bg),
                    b.saturating_add(bg),
                    255,
                ]);
            } else {
                cropped.extend_from_slice(&[
                    straight_channel(r, a),
                    straight_channel(g, a),
                    straight_channel(b, a),
                    a,
                ]);
            }
        }
    }
    encode_rgba_png(&cropped, rect.width, rect.height)
}
