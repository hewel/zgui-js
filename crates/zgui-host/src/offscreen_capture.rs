//! Shared offscreen `wgpu` capture renderer, straight-alpha/opaque RGBA conversion, and PNG encoding.
//!
//! Shared between deterministic `preview` frame capture and persistent `--headless` /
//! `captureNodePng` runtime offscreen readback so both paths execute identical pixel conversion.

use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};

use zgui::{
    atlas::TextureSink,
    bits::DamageSet,
    geom::{DevicePx, Point, Size},
    platform::{Clock, SurfaceEvent, SurfaceId},
    render::{self, FrameOutcome, RenderTarget, Renderer},
    runtime::Window,
    scene::Scene,
    view::{NodeId, ViewHost},
};
use zgui_render_wgpu::{Builder, Pixels, WgpuRenderer, wgpu};
pub(crate) use zgui_static_core::capture::{round_ratio_to_byte, straight_channel};
use zgui_static_core::capture::{
    AlphaPolicy, BufferOrigin, CaptureCoreError, ClearedRegion, PixelFormat, PixelRect, PixelView,
    SceneGeometry, encode_full_png,
};

/// Outcome of servicing one pending `captureNodePng` request against a live window.
pub(crate) enum NodeCaptureOutcome {
    Ready(Vec<u8>),
    NeedsFrame,
    Failed(&'static str, String),
}

/// Borrowed inputs for servicing one offscreen node capture without exposing GPU/frame mechanics
/// to `SessionHost`.
pub(crate) struct NodeCaptureRequest<'a> {
    pub window: &'a mut Window,
    pub capture_handle: &'a CaptureHandle,
    pub headless: Option<&'a zgui_platform_headless::Headless>,
    pub clock: &'a dyn Clock,
    pub native: NodeId,
    pub requested_scale: Option<f64>,
    pub requested_opaque: Option<bool>,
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
        fn frame_ended(&self, _window: &Window) {}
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
    fn release_composed_target(&mut self) -> u64 {
        self.inner.release_composed_target()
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
}

fn pixels_view(pixels: &Pixels) -> Result<PixelView<'_>, String> {
    let size = pixels.size();
    let width = u32::try_from(size.width).map_err(|_| "invalid readback width".to_owned())?;
    let height = u32::try_from(size.height).map_err(|_| "invalid readback height".to_owned())?;
    let format = if pixels.is_bgra() {
        PixelFormat::BgraPremul
    } else {
        PixelFormat::RgbaPremul
    };
    PixelView::new(pixels.bytes(), width, height, format).map_err(|err| err.to_string())
}

pub(crate) fn png(pixels: &Pixels, opaque: bool) -> Result<Vec<u8>, String> {
    let view = pixels_view(pixels)?;
    let policy = if opaque {
        AlphaPolicy::RequireOpaque
    } else {
        AlphaPolicy::StraightAlpha
    };
    encode_full_png(view, policy).map_err(|err| err.to_string())
}

/// Service one `captureNodePng` request: gates on frame coherence and image barriers, optionally
/// pumps a temporary `--headless` scale override with guaranteed restoration, verifies fragment-
/// level Secure ink (including overlapping siblings, portals, backdrop/filter halos, shadows,
/// and perspective transforms), and crops + encodes 8-bit RGBA PNG bytes.
pub(crate) fn capture_node_png(req: NodeCaptureRequest<'_>) -> NodeCaptureOutcome {
    let NodeCaptureRequest {
        window,
        capture_handle,
        headless,
        clock,
        native,
        requested_scale,
        requested_opaque,
    } = req;

    if crate::native_snapshot::is_secure_subtree(window, native) {
        return NodeCaptureOutcome::Failed(
            "E_CAPABILITY",
            "captureNodePng refuses to capture secure password controls".into(),
        );
    }

    let coherent = crate::native_snapshot::is_window_coherent(window)
        && capture_handle.state().presented_draw.is_some()
        && window.poll_image_barrier();
    if !coherent {
        window.request_frame();
        window.surface().request_redraw();
        return NodeCaptureOutcome::NeedsFrame;
    }

    match capture_window_node(
        window,
        capture_handle,
        headless,
        clock,
        native,
        requested_scale,
        requested_opaque,
    ) {
        Ok(bytes) => NodeCaptureOutcome::Ready(bytes),
        Err((code, message)) => NodeCaptureOutcome::Failed(code, message),
    }
}

fn capture_window_node(
    window: &mut Window,
    capture_handle: &CaptureHandle,
    headless: Option<&zgui_platform_headless::Headless>,
    clock: &dyn Clock,
    native: NodeId,
    requested_scale: Option<f64>,
    requested_opaque: Option<bool>,
) -> Result<Vec<u8>, (&'static str, String)> {
    let current_scale = window.surface().scale_factor();
    if let Some(target_scale) = requested_scale.filter(|s| (*s - current_scale).abs() > 1e-4) {
        let Some(offscreen) = headless.and_then(|h| h.offscreen(window.surface().id())) else {
            return Err((
                "E_UNSUPPORTED",
                "custom captureNodePng scale override requires --headless mode".into(),
            ));
        };
        let orig_scale = current_scale;
        let orig_size = window.surface().size();
        let logical_w = f64::from(orig_size.width.0) / orig_scale;
        let logical_h = f64::from(orig_size.height.0) / orig_scale;
        let scaled_size = Size::new(
            DevicePx((logical_w * target_scale).round().max(1.0) as f32),
            DevicePx((logical_h * target_scale).round().max(1.0) as f32),
        );

        offscreen.set_scale_factor(target_scale);
        offscreen.resize(scaled_size);
        let _ = window.queue(SurfaceEvent::ScaleFactorChanged {
            scale_factor: target_scale,
            size: scaled_size,
        });
        window.request_frame();
        for _ in 0..4 {
            let report = window.frame(clock);
            if capture_handle.state().presented_draw.is_none() {
                window.present_held(clock);
            }
            let ready = crate::native_snapshot::is_window_coherent(window)
                && capture_handle.state().presented_draw.is_some();
            if ready && !report.needs_another_frame {
                break;
            }
            window.request_frame();
        }

        let result = read_and_crop_node(window, capture_handle, native, requested_opaque);

        offscreen.set_scale_factor(orig_scale);
        offscreen.resize(orig_size);
        let _ = window.queue(SurfaceEvent::ScaleFactorChanged {
            scale_factor: orig_scale,
            size: orig_size,
        });
        window.request_frame();
        let _restore_report = window.frame(clock);
        if capture_handle.state().presented_draw.is_none() {
            window.present_held(clock);
        }
        let _ = offscreen.take_pending_redraw();
        return result;
    }

    read_and_crop_node(window, capture_handle, native, requested_opaque)
}

fn read_and_crop_node(
    window: &Window,
    capture_handle: &CaptureHandle,
    native: NodeId,
    requested_opaque: Option<bool>,
) -> Result<Vec<u8>, (&'static str, String)> {
    let bounds = ViewHost::window_box(window.host().as_ref(), native).ok_or_else(|| {
        (
            "E_LAYOUT",
            "target node has no laid-out window box".to_owned(),
        )
    })?;
    if !bounds.origin.x.0.is_finite()
        || !bounds.origin.y.0.is_finite()
        || !bounds.size.width.0.is_finite()
        || !bounds.size.height.0.is_finite()
        || bounds.size.width.0 <= 0.0
        || bounds.size.height.0 <= 0.0
    {
        return Err((
            "E_LAYOUT",
            "target node has zero or non-positive layout bounds".into(),
        ));
    }

    let presented = capture_handle
        .read_current(window.renderer())
        .map_err(|msg| ("E_CAPTURE", msg))?;
    let target_w = i64::from(presented.target.size.width);
    let target_h = i64::from(presented.target.size.height);
    if target_w <= 0 || target_h <= 0 {
        return Err((
            "E_LAYOUT",
            "presented surface has empty dimensions".into(),
        ));
    }

    let x0 = (f64::from(bounds.origin.x.0).round() as i64).clamp(0, target_w);
    let y0 = (f64::from(bounds.origin.y.0).round() as i64).clamp(0, target_h);
    let x1 = (f64::from(bounds.origin.x.0 + bounds.size.width.0).round() as i64).clamp(0, target_w);
    let y1 =
        (f64::from(bounds.origin.y.0 + bounds.size.height.0).round() as i64).clamp(0, target_h);
    if x1 <= x0 || y1 <= y0 {
        return Err((
            "E_LAYOUT",
            "target node lies outside presented surface bounds".into(),
        ));
    }

    let interior = PixelRect::new(
        Point::new(x0 as i32, y0 as i32),
        Size::new((x1 - x0) as i32, (y1 - y0) as i32),
    );
    let cleared = {
        let document = window.document().borrow();
        let layout = window.layout().borrow();
        let placements = window.placements();
        let scene = SceneGeometry {
            layout: &layout,
            placements: &placements,
            surface: Size::new(
                DevicePx(presented.target.size.width as f32),
                DevicePx(presented.target.size.height as f32),
            ),
            scale: window.surface().scale_factor() as f32,
        };
        ClearedRegion::verify(&scene, interior, None, |fragment| {
            zgui_layout::fragment::hit::element_of(&layout, fragment.key)
                .is_some_and(|key| crate::native_snapshot::is_secure_doc_key(window, &document, key))
        })
    };
    let cleared = match cleared {
        Ok(region) => region,
        Err(CaptureCoreError::SecureInk) => {
            return Err((
                "E_CAPABILITY",
                "captureNodePng refuses to capture secure ink".into(),
            ));
        }
        Err(err) => return Err(("E_CAPTURE", err.to_string())),
    };

    let view = pixels_view(&presented.pixels).map_err(|msg| ("E_CAPTURE", msg))?;
    let opaque = requested_opaque.unwrap_or(presented.target.opaque);
    let policy = if opaque {
        AlphaPolicy::CompositeOver([255, 255, 255])
    } else {
        AlphaPolicy::StraightAlpha
    };
    cleared
        .crop_png(view, BufferOrigin::Surface, policy)
        .map_err(|err| ("E_CAPTURE", err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{CaptureHandle, CaptureRegistry, capture_alpha_mode, renderer_factory};
    use zgui::{
        platform::SurfaceEvent,
        reactive::{
            RwSignal,
            prelude::{Get, Set},
        },
        runtime::{App, AppError, window::OCCLUDED_TRIM_DELAY},
        view::{BuildCx, IntoView, View},
    };
    use zgui_platform_headless::Harness;
    use zgui_render_wgpu::wgpu::CompositeAlphaMode;

    #[test]
    fn readback_alpha_mode_tracks_the_target_not_the_offscreen_swapchain() {
        let opaque = zgui::render::RenderTarget::new(
            zgui::geom::Size::new(257, 193),
            zgui::geom::Scale::new(1.0),
        );
        assert_eq!(
            capture_alpha_mode(opaque, CompositeAlphaMode::Opaque),
            CompositeAlphaMode::Opaque
        );
        assert_eq!(
            capture_alpha_mode(opaque.translucent(), CompositeAlphaMode::Opaque),
            CompositeAlphaMode::PreMultiplied
        );
    }

    #[test]
    fn capture_renderer_releases_composed_target_and_repaints_after_reveal() {
        let registry = CaptureRegistry::new();
        let reg = registry.clone();
        let is_blue = RwSignal::new(false);
        let runtime = match App::new()
            .with_size(128.0, 64.0)
            .with_stylesheet(
                "root { display: block; width: 128px; height: 64px }
                 .red { display: block; width: 128px; height: 64px; background-color: rgb(255, 0, 0) }
                 .blue { display: block; width: 128px; height: 64px; background-color: rgb(0, 0, 255) }",
            )
            .with_renderer(renderer_factory(move |surface| reg.register(surface)))
            .into_handler(move |cx: &mut BuildCx<'_>| {
                Box::new(
                    (move || {
                        if is_blue.get() {
                            zgui::elements::r#box().class("blue")
                        } else {
                            zgui::elements::r#box().class("red")
                        }
                    })
                    .into_view()
                    .build(cx),
                )
            }) {
            Ok(runtime) => runtime,
            Err(AppError::GpuUnavailable(_)) => return,
            Err(error) => panic!("unexpected runtime error: {error}"),
        };

        let mut harness = Harness::new(runtime);
        if harness.app().windows().is_empty() {
            return;
        }
        harness.settle(8);
        let surface_id = harness.app().windows()[0].surface().id();
        let handle: CaptureHandle = registry.get(surface_id).expect("registered capture handle");

        let targets_before = harness.app().windows()[0].renderer().memory().targets;
        assert_eq!(targets_before, 128 * 64 * 4);
        assert!(harness.app().windows()[0].renderer().shifts_composed_pixels());
        let presented_before = handle
            .read_current(harness.app().windows()[0].renderer())
            .expect("initial presented pixels");
        assert_eq!(presented_before.pixels.rgba(64, 32), [255, 0, 0, 255]);
        let draw_before = handle.state().presented_draw.expect("initial presented draw");

        // Occlusion + cold trim must forward release_composed_target to WgpuRenderer while
        // preserving last-presented capture state independently.
        harness.deliver_to_first(SurfaceEvent::Occluded(true));
        harness.settle(8);
        harness.advance(OCCLUDED_TRIM_DELAY);

        assert_eq!(
            harness.app().windows()[0].renderer().memory().targets,
            0,
            "CaptureRenderer must forward release_composed_target to WgpuRenderer"
        );
        assert!(!harness.app().windows()[0].renderer().shifts_composed_pixels());
        assert_eq!(handle.state().presented_draw, Some(draw_before));
        let still_readable = handle
            .read_current(harness.app().windows()[0].renderer())
            .expect("last-presented offscreen texture remains distinct from released composed target");
        assert_eq!(still_readable.pixels.rgba(64, 32), [255, 0, 0, 255]);

        // Mutate the view while trimmed, then reveal and verify post-reveal pixels and target restoration.
        is_blue.set(true);
        harness.deliver_to_first(SurfaceEvent::Occluded(false));
        assert!(harness.settle(8) > 0);
        assert_eq!(
            harness.app().windows()[0].renderer().memory().targets,
            targets_before
        );
        assert!(harness.app().windows()[0].renderer().shifts_composed_pixels());
        let after_reveal = handle
            .read_current(harness.app().windows()[0].renderer())
            .expect("post-reveal presented pixels");
        assert_eq!(after_reveal.pixels.rgba(64, 32), [0, 0, 255, 255]);
        assert!(after_reveal.presentation_id > presented_before.presentation_id);
    }
}
