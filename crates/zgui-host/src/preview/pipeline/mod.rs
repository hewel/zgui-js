//! Headless native rendering pipeline, witness-checked frame observation, and checkpoint persistence.

use std::{
    cell::{Cell, Ref, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use zgui::{
    app::Fonts,
    geom::{DevicePx, Size},
    platform::{AppHandler, Surface as _, SurfaceEvent, SurfaceId},
    render::{FrameOutcome, SkipReason},
    runtime::{App, AppError, FrameProbe, Runtime, Window},
    view::{IntoView, NodeId, View},
};
use zgui_platform_headless::{Harness, Headless, OffscreenSurface, RecordedBlurRegion};
use zgui_render_wgpu::Pixels;

use super::{
    Error,
    driver::{Fault, SharedOutput},
    evidence::{
        self, CaptureIdentity, CapturePaths, FrameEvidence, FrameStamp, HistoricalStatus,
        TreeEvidence,
    },
    output,
    profile::LoadedProfile,
    resources,
};
use crate::{
    environment::Environment,
    package::Package,
    session::Session,
    session_host::{MountRegion, Root},
};

mod inspect;
mod ledger;
mod semantics;

use crate::offscreen_capture::{self as capture, CaptureHandle, PresentedPixels};
pub(super) use crate::offscreen_capture::{round_ratio_to_byte, straight_channel};
use ledger::{CommittedMeta, FrameInput, FrameLedger, FrameStatus, SettledQuery};
use semantics::SemanticModel;

fn capture_error(message: impl Into<String>) -> Error {
    Error::new("E_CAPTURE", 7, message)
}

pub(crate) struct CaptureRequest<'a> {
    pub id: &'a str,
    pub dimensions: (u32, u32),
    pub readiness: Value,
    pub resource: Value,
    pub allowed_pending: &'a [String],
}

/// Internal persistence port separating frame observation from disk output.
pub(crate) trait CheckpointSink {
    fn write_checkpoint(
        &mut self,
        tree_path: &str,
        tree: &Value,
        frame_path: &str,
        frame: &Value,
    ) -> Result<(), Error>;
    fn write_capture(
        &mut self,
        paths: &CapturePaths,
        png: &[u8],
        tree_bytes: &[u8],
        frame: &Value,
    ) -> Result<(), Error>;
    fn publish_historical(
        &mut self,
        tree: &TreeEvidence,
        frame: &FrameEvidence,
        pixels: Option<&[u8]>,
        status: HistoricalStatus,
    ) -> Result<Value, Error>;
}

pub(crate) struct OutputSink(pub SharedOutput);

impl CheckpointSink for OutputSink {
    fn write_checkpoint(
        &mut self,
        tree_path: &str,
        tree: &Value,
        frame_path: &str,
        frame: &Value,
    ) -> Result<(), Error> {
        // High-frequency per-frame recovery checkpoints stay compact JSON to avoid
        // spending ~33% of maxOutputBytes on pretty-printing indentation; human-facing
        // captures and failure snapshots remain pretty-printed.
        let mut output = self.0.borrow_mut();
        output.json_compact(tree_path, "validation-tree", tree)?;
        output.json_compact(frame_path, "validation-frame", frame)
    }

    fn write_capture(
        &mut self,
        paths: &CapturePaths,
        png: &[u8],
        tree_bytes: &[u8],
        frame: &Value,
    ) -> Result<(), Error> {
        let mut output = self.0.borrow_mut();
        output.bytes(&paths.png(), "capture-pixels", png)?;
        output.bytes(&paths.tree(), "capture-tree", tree_bytes)?;
        output.json(&paths.frame(), "capture-frame", frame)
    }

    fn publish_historical(
        &mut self,
        tree: &TreeEvidence,
        frame: &FrameEvidence,
        pixels: Option<&[u8]>,
        status: HistoricalStatus,
    ) -> Result<Value, Error> {
        let mut output = self.0.borrow_mut();
        evidence::publish_historical(&mut output, tree, frame, pixels, status)
    }
}

#[cfg(test)]
#[derive(Default)]
struct MemorySinkState {
    checkpoints: Vec<(String, Value, String, Value)>,
    captures: Vec<(String, Vec<u8>, Vec<u8>, Value)>,
    historical: Option<(TreeEvidence, FrameEvidence, Option<Vec<u8>>)>,
    fail_checkpoint_after: Option<usize>,
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct MemorySink(Rc<RefCell<MemorySinkState>>);

#[cfg(test)]
impl MemorySink {
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(MemorySinkState::default())))
    }

    pub fn boxed(&self) -> Box<dyn CheckpointSink> {
        Box::new(self.clone())
    }

    pub fn fail_checkpoint_after(&self, limit: Option<usize>) {
        self.0.borrow_mut().fail_checkpoint_after = limit;
    }

    pub fn checkpoint_count(&self) -> usize {
        self.0.borrow().checkpoints.len()
    }

    pub fn last_historical(&self) -> Option<(TreeEvidence, FrameEvidence, Option<Vec<u8>>)> {
        self.0.borrow().historical.clone()
    }
}

#[cfg(test)]
impl CheckpointSink for MemorySink {
    fn write_checkpoint(
        &mut self,
        tree_path: &str,
        tree: &Value,
        frame_path: &str,
        frame: &Value,
    ) -> Result<(), Error> {
        let mut state = self.0.borrow_mut();
        if state
            .fail_checkpoint_after
            .is_some_and(|limit| state.checkpoints.len() >= limit)
        {
            return Err(Error::new(
                "E_OUTPUT_LIMIT",
                8,
                "simulated checkpoint limit",
            ));
        }
        state.checkpoints.push((
            tree_path.to_owned(),
            tree.clone(),
            frame_path.to_owned(),
            frame.clone(),
        ));
        Ok(())
    }

    fn write_capture(
        &mut self,
        paths: &CapturePaths,
        png: &[u8],
        tree_bytes: &[u8],
        frame: &Value,
    ) -> Result<(), Error> {
        self.0.borrow_mut().captures.push((
            paths.id().to_owned(),
            png.to_vec(),
            tree_bytes.to_vec(),
            frame.clone(),
        ));
        Ok(())
    }

    fn publish_historical(
        &mut self,
        tree: &TreeEvidence,
        frame: &FrameEvidence,
        pixels: Option<&[u8]>,
        status: HistoricalStatus,
    ) -> Result<Value, Error> {
        tree.validate_frame(frame)?;
        tree.validate_topology()?;
        let mut frame = frame.clone();
        frame.extra.insert("historical".into(), json!(true));
        frame.extra.insert(
            "satisfiesFailureRevision".into(),
            status
                .satisfies_failure_revision
                .map_or(Value::Null, Value::from),
        );
        if let Some(readiness) = status.readiness {
            frame.extra.insert("failureReadiness".into(), readiness);
        }
        frame
            .extra
            .insert("pixelsAvailable".into(), json!(pixels.is_some()));
        self.0.borrow_mut().historical = Some((tree.clone(), frame, pixels.map(<[u8]>::to_vec)));
        Ok(json!({
            "available": true,
            "historical": true,
            "tree": "failure/tree.json",
            "frame": "failure/frame.json",
            "pixels": pixels.map(|_| "failure/last-valid.png"),
        }))
    }
}

/// Owns a headless `Harness` and enforces ordered teardown (`shut_down -> drop -> reactive::shutdown`)
/// across normal exits, early `?` returns, and test panics.
pub(crate) struct Pipeline<H: AppHandler> {
    harness: Option<Harness<H>>,
    shut_down: bool,
}

impl<H: AppHandler> Pipeline<H> {
    fn from_harness(mut harness: Harness<H>) -> Self {
        // Explicit callers drive every clock advance once constructed.
        harness.hold_clock(true);
        Self {
            harness: Some(harness),
            shut_down: false,
        }
    }

    fn inner(&self) -> &Harness<H> {
        self.harness.as_ref().expect("pipeline harness active")
    }

    fn inner_mut(&mut self) -> &mut Harness<H> {
        self.harness.as_mut().expect("pipeline harness active")
    }

    pub fn app(&self) -> &H {
        self.inner().app()
    }

    pub fn app_mut(&mut self) -> &mut H {
        self.inner_mut().app_mut()
    }

    pub fn platform(&self) -> &Headless {
        self.inner().platform()
    }

    pub fn platform_mut(&mut self) -> &mut Headless {
        self.inner_mut().platform_mut()
    }

    pub fn now(&self) -> Instant {
        self.inner().now()
    }

    pub fn parked_deadline(&self) -> Option<Instant> {
        self.inner().parked_deadline()
    }

    pub fn advance(&mut self, duration: Duration) {
        self.inner_mut().advance(duration);
    }

    pub fn deliver(&mut self, surface: SurfaceId, event: SurfaceEvent) {
        self.inner_mut().deliver(surface, event);
    }

    pub fn deliver_all(
        &mut self,
        surface: SurfaceId,
        events: impl IntoIterator<Item = SurfaceEvent>,
    ) {
        self.inner_mut().deliver_all(surface, events);
    }

    /// Drain queued application wakes before routing the resulting surface redraws.
    pub fn dispatch_wakes(&mut self) {
        self.inner_mut().dispatch_wakes();
    }

    pub fn pump(&mut self) -> u64 {
        self.inner_mut().pump()
    }

    pub fn suspend(&mut self) {
        self.inner_mut().suspend();
    }

    pub fn resume(&mut self) {
        self.inner_mut().resume();
    }

    pub fn shut_down(&mut self) {
        if !self.shut_down
            && let Some(harness) = self.harness.as_mut()
        {
            harness.shut_down();
            self.shut_down = true;
        }
    }
}

impl<H: AppHandler> Drop for Pipeline<H> {
    fn drop(&mut self) {
        if let Some(mut harness) = self.harness.take() {
            if !self.shut_down {
                harness.shut_down();
            }
            drop(harness);
        }
        zgui::reactive::shutdown();
    }
}

fn configure_app(
    fonts: &Fonts,
    width: u32,
    height: u32,
    opaque: bool,
    title: &str,
    stylesheet: String,
    renderer: zgui::runtime::RendererFactory,
) -> App {
    let shaping = fonts.clone();
    let metrics = fonts.clone();
    let raster = fonts.clone();
    let mut app = App::new()
        .with_title(title)
        .with_size(width as f32, height as f32)
        .with_stylesheet(stylesheet)
        .with_renderer(renderer)
        .with_metrics(Box::new(move || metrics.metrics()))
        .with_text_engine(Box::new(move || {
            Box::new(zgui_layout::Paragraphs::new(shaping.shaper()))
        }))
        .with_glyph_raster(Box::new(move || raster.raster()));
    app.attributes_mut().transparent = !opaque;
    app
}

pub(crate) fn preview_app_error(error: AppError) -> Error {
    match error {
        AppError::GpuUnavailable(_) => Error::new("E_GRAPHICS_UNAVAILABLE", 7, error.to_string()),
        _ => Error::new("E_HOST_INVARIANT", 9, error.to_string()),
    }
}

/// Constructs a headless interactive preview `Pipeline` wired to `observer`.
pub(crate) fn for_preview<H: AppHandler>(
    profile: &LoadedProfile,
    package: &Package,
    platform: Headless,
    stylesheet: String,
    observers: &FrameObservers,
    pending: Rc<RefCell<Vec<MountRegion>>>,
    build_host: impl FnOnce(Runtime) -> H,
) -> Result<Pipeline<H>, Error> {
    let surface = &profile.profile.surface;
    let registry = observers.clone();
    let app = configure_app(
        &profile.fonts,
        surface.width,
        surface.height,
        surface.opaque,
        "zgui TSX preview",
        stylesheet,
        capture::renderer_factory(move |surface| registry.register_renderer(surface)),
    )
    .with_probe(Rc::new(observers.clone()));
    let mut app = resources::configure(app, package);
    if profile.profile.pure_shell {
        app = app
            .without_primary_window()
            .with_exit_policy(zgui::runtime::ExitPolicy::Explicit);
    }
    let fonts = profile.fonts.clone();
    let mut native = app
        .into_handler(move |cx| {
            zgui::reactive::provide_context(fonts.clone());
            Box::new(View::build(Root(pending.clone()), cx))
        })
        .map_err(preview_app_error)?;
    native.set_reduced_motion(Some(profile.profile.reduced_motion));
    let host = build_host(native);
    Ok(Pipeline::from_harness(Harness::over(platform, host)))
}

/// Frame returned by [`StaticPreview::await_frame`] for static calibration inspection.
pub(crate) struct StaticFrame(PresentedPixels);

impl StaticFrame {
    pub fn pixels(&self) -> &Pixels {
        &self.0.pixels
    }

    pub fn target_size(&self) -> Size<i32, zgui::geom::Device> {
        self.0.target.size
    }

    pub fn draw_id(&self) -> u64 {
        self.0.draw_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.0.presentation_id
    }

    pub fn configuration_id(&self) -> u64 {
        self.0.configuration_id
    }
}

/// Static headless preview runner shared with calibration, hiding `CaptureHandle` and `Pipeline` teardown.
pub(crate) struct StaticPreview {
    pipeline: Pipeline<Runtime>,
    capture: CaptureHandle,
    map_err: fn(AppError) -> Error,
}

impl StaticPreview {
    pub fn check_runtime(&self) -> Result<(), Error> {
        self.pipeline
            .app()
            .failure()
            .take()
            .map_or(Ok(()), |error| Err((self.map_err)(error)))
    }

    pub fn window_count(&self) -> usize {
        self.pipeline.app().windows().len()
    }

    pub fn configure(&mut self, width: u32, height: u32, scale: f64) {
        self.pipeline
            .inner_mut()
            .deliver_to_first(SurfaceEvent::ScaleFactorChanged {
                scale_factor: scale,
                size: Size::new(DevicePx(width as f32), DevicePx(height as f32)),
            });
    }

    pub fn await_frame(&mut self, deadline: Instant) -> Result<StaticFrame, Error> {
        self.capture.request();
        for _ in 0..512 {
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "E_READINESS_TIMEOUT",
                    5,
                    "calibration exceeded its real wall-clock budget",
                ));
            }
            let ran = self.pipeline.pump();
            self.check_runtime()?;
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "E_READINESS_TIMEOUT",
                    5,
                    "calibration exceeded its real wall-clock budget",
                ));
            }
            if let Some(frame) = self.capture.take() {
                return Ok(StaticFrame(frame));
            }
            if matches!(
                self.capture.last_outcome(),
                Some(FrameOutcome::Skipped(SkipReason::DeviceUnavailable))
            ) {
                return Err(Error::new(
                    "E_GRAPHICS_UNAVAILABLE",
                    7,
                    "the graphics device became unavailable",
                ));
            }
            if ran == 0 {
                if let Some(next) = self.pipeline.parked_deadline() {
                    let now = self.pipeline.now();
                    self.pipeline.advance(next.saturating_duration_since(now));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Err(Error::new(
            "E_READINESS_TIMEOUT",
            5,
            "calibration exhausted its native pump bound without a presented frame",
        ))
    }

    pub fn encode_png(&self, frame: &StaticFrame, opaque: bool) -> Result<Vec<u8>, Error> {
        capture::png(&frame.0.pixels, opaque).map_err(capture_error)
    }

    pub fn metadata(&self) -> Value {
        self.capture.metadata()
    }
}

/// Runs a static view through the shared RAII headless pipeline and cleans up before returning.
pub(crate) fn render_static<V, T>(
    profile: &LoadedProfile,
    title: &str,
    stylesheet: String,
    map_err: fn(AppError) -> Error,
    mut build_view: impl FnMut() -> V + 'static,
    run: impl FnOnce(&mut StaticPreview) -> Result<T, Error>,
) -> Result<T, Error>
where
    V: IntoView,
{
    let capture = CaptureHandle::default();
    let handle = capture.clone();
    let surface = &profile.profile.surface;
    let app = configure_app(
        &profile.fonts,
        surface.width,
        surface.height,
        surface.opaque,
        title,
        stylesheet,
        capture::renderer_factory(move |_| handle.clone()),
    );
    let runtime = app
        .into_handler(move |cx| Box::new(build_view().into_view().build(cx)))
        .map_err(map_err)?;
    let mut preview = StaticPreview {
        pipeline: Pipeline::from_harness(Harness::new(runtime)),
        capture,
        map_err,
    };
    run(&mut preview)
}

struct OwnedFrame {
    configuration: u64,
    native_nodes: Vec<ui_bridge::registry::SnapshotNode>,
    presentation: u64,
    metadata_revision: u64,
    blur_revision: u64,
    window_geometry_revision: u64,
    frame: FrameEvidence,
    tree: TreeEvidence,
}

struct ObserverData {
    requested_metadata: u64,
    requested_blur: u64,
    requested_emit_blur_shapes: bool,
    requested_window_geometry: u64,
    semantics: SemanticModel,
    ledger: FrameLedger,
    session: Weak<Session>,
    surface: Option<Arc<OffscreenSurface>>,
    last: Option<OwnedFrame>,
}

const MAX_STEP_FRAME_DETAILS: usize = 32;

#[derive(Clone, Copy, Debug, Default)]
struct PhaseTotals {
    frames: u64,
    presented_frames: u64,
    undamaged_frames: u64,
    skipped_frames: u64,
    style_us: u64,
    layout_us: u64,
    paint_us: u64,
    total_us: u64,
    boxes_us: u64,
    measure_us: u64,
    fragments_us: u64,
    paint_emit_us: u64,
    upload_us: u64,
    draw_us: u64,
    a11y_us: u64,
    relaid_out_passes: u64,
    held_layout_passes: u64,
    repaint_only_served: u64,
    repaint_only_fallback: u64,
    damage_px: u64,
    bytes_uploaded: u64,
    draw_calls: u64,
    image_demand_scans: u64,
    image_second_pass_scans: u64,
    image_demand_nodes_scanned: u64,
    image_decodes_kicked: u64,
    image_probes_kicked: u64,
}

impl PhaseTotals {
    fn absorb(&mut self, outcome: FrameOutcome, p: zgui::runtime::FramePhaseTimings) {
        self.frames += 1;
        match outcome {
            FrameOutcome::Presented(_) => self.presented_frames += 1,
            FrameOutcome::Skipped(SkipReason::Undamaged) => self.undamaged_frames += 1,
            FrameOutcome::Skipped(_) | FrameOutcome::Recovered => self.skipped_frames += 1,
            _ => self.skipped_frames += 1,
        }
        self.style_us = self.style_us.saturating_add(p.style_us);
        self.layout_us = self.layout_us.saturating_add(p.layout_us);
        self.paint_us = self.paint_us.saturating_add(p.paint_us);
        self.total_us = self.total_us.saturating_add(p.total_us);
        self.boxes_us = self.boxes_us.saturating_add(p.boxes_us);
        self.measure_us = self.measure_us.saturating_add(p.measure_us);
        self.fragments_us = self.fragments_us.saturating_add(p.fragments_us);
        self.paint_emit_us = self.paint_emit_us.saturating_add(p.paint_emit_us);
        self.upload_us = self.upload_us.saturating_add(p.upload_us);
        self.draw_us = self.draw_us.saturating_add(p.draw_us);
        self.a11y_us = self.a11y_us.saturating_add(p.a11y_us);
        self.relaid_out_passes = self.relaid_out_passes.saturating_add(u64::from(p.relaid_out_passes));
        self.held_layout_passes = self.held_layout_passes.saturating_add(u64::from(p.held_layout_passes));
        self.repaint_only_served = self.repaint_only_served.saturating_add(u64::from(p.repaint_only_served));
        self.repaint_only_fallback = self.repaint_only_fallback.saturating_add(u64::from(p.repaint_only_fallback));
        self.damage_px = self.damage_px.saturating_add(p.damage_px);
        self.bytes_uploaded = self.bytes_uploaded.saturating_add(p.bytes_uploaded);
        self.draw_calls = self.draw_calls.saturating_add(u64::from(p.draw_calls));
        self.image_demand_scans = self
            .image_demand_scans
            .saturating_add(u64::from(p.image_demand_scans));
        self.image_second_pass_scans = self
            .image_second_pass_scans
            .saturating_add(u64::from(p.image_second_pass_scans));
        self.image_demand_nodes_scanned = self
            .image_demand_nodes_scanned
            .saturating_add(u64::from(p.image_demand_nodes_scanned));
        self.image_decodes_kicked = self
            .image_decodes_kicked
            .saturating_add(u64::from(p.image_decodes_kicked));
        self.image_probes_kicked = self
            .image_probes_kicked
            .saturating_add(u64::from(p.image_probes_kicked));
    }

    fn to_json(self) -> Value {
        json!({
            "frames": self.frames,
            "presentedFrames": self.presented_frames,
            "undamagedFrames": self.undamaged_frames,
            "skippedFrames": self.skipped_frames,
            "styleUs": self.style_us,
            "layoutUs": self.layout_us,
            "paintUs": self.paint_us,
            "totalUs": self.total_us,
            "boxesUs": self.boxes_us,
            "measureUs": self.measure_us,
            "fragmentsUs": self.fragments_us,
            "paintEmitUs": self.paint_emit_us,
            "uploadUs": self.upload_us,
            "drawUs": self.draw_us,
            "a11yUs": self.a11y_us,
            "relaidOutPasses": self.relaid_out_passes,
            "heldLayoutPasses": self.held_layout_passes,
            "repaintOnlyServed": self.repaint_only_served,
            "repaintOnlyFallback": self.repaint_only_fallback,
            "damagePx": self.damage_px,
            "bytesUploaded": self.bytes_uploaded,
            "drawCalls": self.draw_calls,
            "imageDemandScans": self.image_demand_scans,
            "imageSecondPassScans": self.image_second_pass_scans,
            "imageDemandNodesScanned": self.image_demand_nodes_scanned,
            "imageDecodesKicked": self.image_decodes_kicked,
            "imageProbesKicked": self.image_probes_kicked,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PreviewOverheadTotals {
    semantics_us: u64,
    font_validation_us: u64,
    resources_us: u64,
    inspect_us: u64,
    serialize_publish_us: u64,
    checkpoints_written: u64,
}

impl PreviewOverheadTotals {
    fn add(&mut self, other: Self) {
        self.semantics_us = self.semantics_us.saturating_add(other.semantics_us);
        self.font_validation_us = self.font_validation_us.saturating_add(other.font_validation_us);
        self.resources_us = self.resources_us.saturating_add(other.resources_us);
        self.inspect_us = self.inspect_us.saturating_add(other.inspect_us);
        self.serialize_publish_us = self.serialize_publish_us.saturating_add(other.serialize_publish_us);
        self.checkpoints_written = self.checkpoints_written.saturating_add(other.checkpoints_written);
    }

    fn total_us(self) -> u64 {
        self.semantics_us
            .saturating_add(self.font_validation_us)
            .saturating_add(self.resources_us)
            .saturating_add(self.inspect_us)
            .saturating_add(self.serialize_publish_us)
    }

    fn to_json(self) -> Value {
        json!({
            "semanticsUs": self.semantics_us,
            "fontValidationUs": self.font_validation_us,
            "resourcesUs": self.resources_us,
            "inspectUs": self.inspect_us,
            "serializePublishUs": self.serialize_publish_us,
            "totalUs": self.total_us(),
            "checkpointsWritten": self.checkpoints_written,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameWorkSummary {
    pub image_demand_scans: u64,
    pub image_second_pass_scans: u64,
    pub image_demand_nodes_scanned: u64,
    pub image_decodes_kicked: u64,
    pub image_probes_kicked: u64,
    pub surfaces_presented: BTreeMap<String, u64>,
}

#[derive(Default)]
struct StepTelemetryBucket {
    phases: PhaseTotals,
    preview_overhead: PreviewOverheadTotals,
    presented_by_surface: BTreeMap<String, u64>,
    frames: Vec<Value>,
    truncated_frames: u64,
}

#[derive(Default)]
struct RunTelemetrySummary {
    phases: PhaseTotals,
    preview_overhead: PreviewOverheadTotals,
    presented_by_surface: BTreeMap<String, u64>,
}

struct ObservationContext {
    sink: RefCell<Box<dyn CheckpointSink>>,
    build_id: String,
    environment: Rc<Environment>,
    multiple: Cell<bool>,
    emit_blur_shapes: Cell<bool>,
    action: Cell<u64>,
    frames: Cell<u64>,
    current_checkpoint: Cell<Option<SurfaceId>>,
    graphics: RefCell<Value>,
    fault: RefCell<Option<Error>>,
    step_telemetry: RefCell<StepTelemetryBucket>,
    run_telemetry: RefCell<RunTelemetrySummary>,
}

struct ObserverInner {
    capture: CaptureHandle,
    context: Rc<ObservationContext>,
    data: RefCell<ObserverData>,
}

struct ObserverRegistry {
    context: Rc<ObservationContext>,
    main: Option<FrameObserver>,
    next_is_main: Cell<bool>,
    surfaces: RefCell<BTreeMap<SurfaceId, FrameObserver>>,
    capture_registry: crate::offscreen_capture::CaptureRegistry,
}

/// Which native surfaces contribute frame evidence for the preview.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ObservationMode {
    PrimaryOnly,
    PrimaryAndShell,
    ShellOnly,
}

/// Routes renderer and frame callbacks by native surface identity.
#[derive(Clone)]
pub(crate) struct FrameObservers(Rc<ObserverRegistry>);

impl FrameObservers {
    pub fn new(
        build_id: String,
        environment: Rc<Environment>,
        sink: Box<dyn CheckpointSink>,
        mode: ObservationMode,
    ) -> Self {
        let has_primary = !matches!(mode, ObservationMode::ShellOnly);
        let context = Rc::new(ObservationContext {
            sink: RefCell::new(sink),
            build_id,
            environment,
            multiple: Cell::new(!matches!(mode, ObservationMode::PrimaryOnly)),
            emit_blur_shapes: Cell::new(false),
            action: Cell::new(0),
            frames: Cell::new(0),
            current_checkpoint: Cell::new(None),
            graphics: RefCell::new(Value::Null),
            fault: RefCell::new(None),
            step_telemetry: RefCell::new(StepTelemetryBucket::default()),
            run_telemetry: RefCell::new(RunTelemetrySummary::default()),
        });
        let main = has_primary.then(|| FrameObserver::new(context.clone()));
        Self(Rc::new(ObserverRegistry {
            context,
            main,
            next_is_main: Cell::new(has_primary),
            surfaces: RefCell::default(),
            capture_registry: crate::offscreen_capture::CaptureRegistry::new(),
        }))
    }

    pub(crate) fn capture_registry(&self) -> crate::offscreen_capture::CaptureRegistry {
        self.0.capture_registry.clone()
    }

    pub fn set_emit_blur_shapes(&self, emit: bool) {
        self.0.context.emit_blur_shapes.set(emit);
    }

    fn register_renderer(&self, surface: SurfaceId) -> CaptureHandle {
        let mut surfaces = self.0.surfaces.borrow_mut();
        let handle = surfaces
            .entry(surface)
            .or_insert_with(|| {
                if self.0.next_is_main.replace(false) {
                    self.0
                        .main
                        .as_ref()
                        .expect("registered main observer")
                        .clone()
                } else {
                    FrameObserver::new(self.0.context.clone())
                }
            })
            .0
            .capture
            .clone();
        self.0.capture_registry.insert(surface, handle.clone());
        handle
    }

    pub fn get(&self, surface: SurfaceId) -> Option<FrameObserver> {
        self.0.surfaces.borrow().get(&surface).cloned()
    }

    pub fn retain(&self, windows: &[Window]) {
        self.0
            .surfaces
            .borrow_mut()
            .retain(|id, _| windows.iter().any(|window| window.surface().id() == *id));
    }

    pub fn reset(&self) {
        self.0.surfaces.borrow_mut().clear();
        if let Some(main) = &self.0.main {
            main.reset_surface();
            self.0.next_is_main.set(true);
        }
    }

    pub fn begin_step(&self, action: u64) -> u64 {
        self.0.context.action.set(action);
        *self.0.context.step_telemetry.borrow_mut() = StepTelemetryBucket::default();
        self.frames()
    }

    pub fn take_step_telemetry_with_work(&self) -> (Value, FrameWorkSummary) {
        let bucket = std::mem::take(&mut *self.0.context.step_telemetry.borrow_mut());
        let work = FrameWorkSummary {
            image_demand_scans: bucket.phases.image_demand_scans,
            image_second_pass_scans: bucket.phases.image_second_pass_scans,
            image_demand_nodes_scanned: bucket.phases.image_demand_nodes_scanned,
            image_decodes_kicked: bucket.phases.image_decodes_kicked,
            image_probes_kicked: bucket.phases.image_probes_kicked,
            surfaces_presented: bucket.presented_by_surface,
        };
        let value = json!({
            "nativeFrames": bucket.phases.to_json(),
            "previewOverhead": bucket.preview_overhead.to_json(),
            "frames": bucket.frames,
            "truncatedFrames": bucket.truncated_frames,
        });
        (value, work)
    }

    #[allow(dead_code)]
    pub fn take_step_telemetry(&self) -> Value {
        self.take_step_telemetry_with_work().0
    }

    pub fn run_telemetry_with_work(&self) -> (Value, FrameWorkSummary) {
        let run = self.0.context.run_telemetry.borrow();
        let work = FrameWorkSummary {
            image_demand_scans: run.phases.image_demand_scans,
            image_second_pass_scans: run.phases.image_second_pass_scans,
            image_demand_nodes_scanned: run.phases.image_demand_nodes_scanned,
            image_decodes_kicked: run.phases.image_decodes_kicked,
            image_probes_kicked: run.phases.image_probes_kicked,
            surfaces_presented: run.presented_by_surface.clone(),
        };
        let value = json!({
            "framePhases": run.phases.to_json(),
            "previewOverhead": run.preview_overhead.to_json(),
        });
        (value, work)
    }

    #[allow(dead_code)]
    pub fn run_telemetry(&self) -> Value {
        self.run_telemetry_with_work().0
    }

    pub fn frames(&self) -> u64 {
        self.0.context.frames.get()
    }
    pub fn take_fault(&self) -> Option<Error> {
        self.0.context.fault.borrow_mut().take()
    }
    pub fn device_unavailable(&self) -> bool {
        self.0
            .surfaces
            .borrow()
            .values()
            .any(FrameObserver::device_unavailable)
    }
    pub fn graphics_metadata(&self) -> Value {
        if let Some(main) = &self.0.main {
            main.0.capture.metadata()
        } else {
            self.0.context.graphics.borrow().clone()
        }
    }
    pub fn latest_checkpoint(&self) -> Option<SurfaceId> {
        self.0.context.current_checkpoint.get()
    }
}

impl FrameProbe for FrameObservers {
    fn frame_ended(&self, window: &Window) {
        let sequence = self.frames() + 1;
        self.0.context.frames.set(sequence);
        if let Some(observer) = self.get(window.surface().id()) {
            observer.0.on_frame_ended(window, sequence);
        }
    }
}

fn telemetry_outcome(outcome: FrameOutcome) -> &'static str {
    match outcome {
        FrameOutcome::Presented(_) => "presented",
        FrameOutcome::Skipped(SkipReason::Undamaged) => "skipped:undamaged",
        FrameOutcome::Skipped(SkipReason::Occluded) => "skipped:occluded",
        FrameOutcome::Skipped(SkipReason::DeviceUnavailable) => "skipped:device-unavailable",
        FrameOutcome::Skipped(SkipReason::Unconfigured) => "skipped:unconfigured",
        FrameOutcome::Skipped(SkipReason::Timeout) => "skipped:timeout",
        FrameOutcome::Skipped(SkipReason::Declined) => "skipped:declined",
        FrameOutcome::Skipped(SkipReason::Unacquired) => "skipped:unacquired",
        FrameOutcome::Skipped(SkipReason::Outdated) => "skipped:outdated",
        FrameOutcome::Skipped(SkipReason::Validation) => "skipped:validation",
        FrameOutcome::Skipped(SkipReason::Held) => "skipped:held",
        FrameOutcome::Skipped(_) => "skipped:other",
        FrameOutcome::Recovered => "recovered",
        _ => "other",
    }
}

impl ObserverInner {
    fn record_telemetry(
        &self,
        surface: &str,
        generation: u64,
        observation: &zgui::runtime::CompletedFrame,
        overhead: PreviewOverheadTotals,
    ) {
        let p = observation.phases;
        let outcome = telemetry_outcome(observation.outcome);
        let is_presented = matches!(observation.outcome, FrameOutcome::Presented(_));
        {
            let mut run = self.context.run_telemetry.borrow_mut();
            run.phases.absorb(observation.outcome, p);
            run.preview_overhead.add(overhead);
            if is_presented {
                let count = run
                    .presented_by_surface
                    .entry(surface.to_owned())
                    .or_insert(0);
                *count = count.saturating_add(1);
            }
        }
        let mut step = self.context.step_telemetry.borrow_mut();
        step.phases.absorb(observation.outcome, p);
        step.preview_overhead.add(overhead);
        if is_presented {
            let count = step
                .presented_by_surface
                .entry(surface.to_owned())
                .or_insert(0);
            *count = count.saturating_add(1);
        }
        if step.frames.len() < MAX_STEP_FRAME_DETAILS {
            step.frames.push(json!({
                "actionSequence": self.context.action.get(),
                "generation": generation,
                "surface": surface,
                "ordinal": observation.ordinal,
                "outcome": outcome,
                "coherent": observation.layout_document_coherent,
                "phases": {
                    "styleUs": p.style_us,
                    "layoutUs": p.layout_us,
                    "paintUs": p.paint_us,
                    "totalUs": p.total_us,
                    "boxesUs": p.boxes_us,
                    "measureUs": p.measure_us,
                    "fragmentsUs": p.fragments_us,
                    "paintEmitUs": p.paint_emit_us,
                    "uploadUs": p.upload_us,
                    "drawUs": p.draw_us,
                    "a11yUs": p.a11y_us,
                    "relaidOutPasses": p.relaid_out_passes,
                    "heldLayoutPasses": p.held_layout_passes,
                    "repaintOnlyServed": p.repaint_only_served,
                    "repaintOnlyFallback": p.repaint_only_fallback,
                    "damagePx": p.damage_px,
                    "bytesUploaded": p.bytes_uploaded,
                    "drawCalls": p.draw_calls,
                    "imageDemandScans": p.image_demand_scans,
                    "imageSecondPassScans": p.image_second_pass_scans,
                    "imageDemandNodesScanned": p.image_demand_nodes_scanned,
                    "imageDecodesKicked": p.image_decodes_kicked,
                    "imageProbesKicked": p.image_probes_kicked,
                },
                "previewOverhead": overhead.to_json(),
            }));
        } else {
            step.truncated_frames += 1;
        }
    }

    fn on_frame_ended(&self, window: &Window, sequence: u64) {
        let Some(observation) = window.completed_frame() else {
            return;
        };
        if self.context.fault.borrow().is_some() {
            return;
        }
        let data = &mut *self.data.borrow_mut();
        let Some(session) = data.session.upgrade() else {
            return;
        };
        let Some(region) = session.mount_region(window.document_id()) else {
            return;
        };
        if region.surface != window.surface().id() {
            return;
        }
        let mut overhead = PreviewOverheadTotals::default();
        if let Some(surface) = data.surface.as_ref() {
            let sem_start = Instant::now();
            let sem_res = data.semantics.consume(surface, window);
            overhead.semantics_us = sem_start.elapsed().as_micros() as u64;
            if let Err(error) = sem_res {
                self.record_telemetry(&region.name, session.generation, &observation, overhead);
                self.context.fault.replace(Some(error));
                return;
            }
        }
        let state = self.capture.state();
        let time_us =
            u64::try_from(observation.timestamp.since_origin().as_micros()).unwrap_or(u64::MAX);
        let input = FrameInput {
            ordinal: observation.ordinal,
            time_us,
            layout_document_coherent: observation.layout_document_coherent,
            status: FrameStatus::from(observation.outcome),
            outcome_debug: format!("{:?}", observation.outcome),
            draw_id: state.draw_id,
            presentation_id: state.presentation_id,
            configuration_id: state.configuration_id,
            presented_draw: state.presented_draw,
            style_revision: observation.style_revision,
            document_revision: observation.document_revision,
            metadata_revision: region.bridge.metadata_revision(),
            resource_revision: window.image_resource_revision(),
            generation: session.generation,
        };
        let Some((stamp, presentation)) = data.ledger.record_outcome(&input) else {
            self.record_telemetry(&region.name, session.generation, &observation, overhead);
            return;
        };
        if data.surface.is_none() {
            self.record_telemetry(&region.name, session.generation, &observation, overhead);
            return;
        }
        let res_start = Instant::now();
        let resources = match resources::snapshot_timed(window, &[], Some(&session)) {
            Ok((resources, font_us)) => {
                let res_total = res_start.elapsed().as_micros() as u64;
                overhead.font_validation_us = font_us;
                overhead.resources_us = res_total.saturating_sub(font_us);
                resources
            }
            Err(error) => {
                overhead.resources_us = res_start.elapsed().as_micros() as u64;
                self.record_telemetry(&region.name, session.generation, &observation, overhead);
                self.context.fault.replace(Some(error));
                return;
            }
        };
        let surface_configuration = data.ledger.surface_configuration();
        let resource_revision = window.image_resource_revision();
        let identity = CaptureIdentity {
            build_id: self.context.build_id.clone(),
            presentation_sequence: state.presentation_id,
            resource_revision: Some(resource_revision),
            surface_configuration: Some(surface_configuration),
            style_revision: Some(observation.style_revision),
        };
        let inspect_start = Instant::now();
        let snapshot = inspect::snapshot(
            window,
            &region,
            session.generation,
            observation.ordinal,
            &data.semantics,
            &identity,
        );
        overhead.inspect_us = inspect_start.elapsed().as_micros() as u64;
        let mut tree = snapshot.tree;
        let mut extra = serde_json::Map::new();
        for (key, value) in [
            (
                "documentIdentity",
                json!(format!("{:?}", window.document_id())),
            ),
            ("actionSequence", json!(self.context.action.get())),
            (
                "requiredStateRevision",
                json!(observation.document_revision),
            ),
            (
                "validatedStateRevision",
                json!(observation.document_revision),
            ),
            ("layoutRevision", json!(observation.layout_revision)),
            ("stylePasses", json!(observation.style_passes)),
            ("relayouts", json!(observation.relayouts)),
            ("configurationId", json!(state.configuration_id)),
            (
                "timingDeterministic",
                json!(self.context.environment.is_virtual()),
            ),
            ("resources", resources),
            ("scale", json!(window.surface().scale_factor())),
            ("renderer", self.capture.metadata()),
        ] {
            extra.insert(key.to_owned(), value);
        }
        let mut blur_revision = 0;
        let mut window_geometry_revision = 0;
        if let Some(surface) = data.surface.as_ref() {
            use zgui::platform::Surface as _;
            extra.insert("window".into(), json!({
                "title": surface.title(),
                "fullscreen": surface.fullscreen().is_some(),
                "maximized": surface.is_maximized(),
                "minimized": surface.is_minimized().unwrap_or(false),
                "decorations": crate::session::window_control::decorations_str(surface.decorations()),
                "moveDragCount": surface.move_drag_count(),
            }));
            if let Some(layer) = serialize_layer_metadata(surface) {
                extra.insert("layer".into(), layer);
            }
            blur_revision = surface.blur_revision();
            let blur = surface.blur_region();
            extra.insert("blurRegion".into(), serialize_blur_region(&blur));
            if self.context.emit_blur_shapes.get() {
                extra.insert("blurShapes".into(), serialize_blur_shapes(&blur));
            }
            window_geometry_revision = surface.window_geometry_revision();
            let window_geometry = surface.window_geometry();
            extra.insert(
                "windowGeometry".into(),
                json!({
                    "x": window_geometry.x,
                    "y": window_geometry.y,
                    "width": window_geometry.width,
                    "height": window_geometry.height,
                }),
            );
        }
        let named = region.name != "main";
        if named {
            self.context.multiple.set(true);
        }
        if self.context.multiple.get() {
            tree.extra
                .insert("checkpointSequence".into(), json!(sequence));
            extra.insert("checkpointSequence".into(), json!(sequence));
        }
        let frame = FrameEvidence {
            schema_version: 1,
            build_id: self.context.build_id.clone(),
            generation: session.generation,
            surface: region.name.clone(),
            metadata_revision: snapshot.metadata_revision,
            resource_revision: Some(resource_revision),
            surface_configuration: Some(surface_configuration),
            style_revision: Some(observation.style_revision),
            validation_frame: stamp,
            pixel_presentation: presentation,
            layout_document_coherent: true,
            capture_id: None,
            tree_digest: None,
            png_digest: None,
            extra,
        };
        // Persist complete owned evidence before another callback can fail or block.
        // Do not advance committed metadata or `last` if persistence fails.
        let (tree_path, frame_path) = evidence::checkpoint_paths(
            session.generation,
            observation.ordinal,
            named.then_some(sequence),
        );
        let pub_start = Instant::now();
        let publication = (|| {
            let tree_value = serde_json::to_value(&tree)
                .map_err(|e| Error::new("E_OUTPUT_IO", 8, e.to_string()))?;
            let frame_value = serde_json::to_value(&frame)
                .map_err(|e| Error::new("E_OUTPUT_IO", 8, e.to_string()))?;
            self.context.sink.borrow_mut().write_checkpoint(
                &tree_path,
                &tree_value,
                &frame_path,
                &frame_value,
            )
        })();
        overhead.serialize_publish_us = pub_start.elapsed().as_micros() as u64;
        if let Err(error) = publication {
            self.record_telemetry(&region.name, session.generation, &observation, overhead);
            self.context.fault.replace(Some(error));
            return;
        }
        overhead.checkpoints_written = 1;
        self.record_telemetry(&region.name, session.generation, &observation, overhead);
        data.ledger.commit(CommittedMeta {
            generation: session.generation,
            document_revision: observation.document_revision,
            metadata_revision: snapshot.metadata_revision,
            resource_revision,
            style_revision: observation.style_revision,
            surface_configuration,
            configuration_id: state.configuration_id,
            presentation_id: state.presentation_id,
            ordinal: observation.ordinal,
            time_us,
        });
        data.requested_metadata = snapshot.metadata_revision;
        data.requested_blur = blur_revision;
        data.requested_emit_blur_shapes = self.context.emit_blur_shapes.get();
        data.requested_window_geometry = window_geometry_revision;
        data.last = Some(OwnedFrame {
            configuration: state.configuration_id,
            presentation: state.presentation_id,
            metadata_revision: snapshot.metadata_revision,
            blur_revision,
            window_geometry_revision,
            frame,
            tree,
            native_nodes: snapshot.native_nodes,
        });
        self.context.current_checkpoint.set(Some(region.surface));
        if self.context.graphics.borrow().is_null() {
            self.context.graphics.replace(self.capture.metadata());
        }
    }
}

fn serialize_layer_metadata(surface: &OffscreenSurface) -> Option<Value> {
    let attrs = surface.requested_attributes();
    let zgui::platform::SurfaceRole::Layer(placement) = &attrs.role else {
        return None;
    };
    let namespace = placement.effective_namespace(attrs.application_id.as_deref());
    let layer = match placement.layer {
        zgui::platform::Layer::Background => "background",
        zgui::platform::Layer::Bottom => "bottom",
        zgui::platform::Layer::Top => "top",
        zgui::platform::Layer::Overlay => "overlay",
        _ => "top",
    };
    let keyboard = match placement.keyboard {
        zgui::platform::KeyboardInteractivity::None => "none",
        zgui::platform::KeyboardInteractivity::OnDemand => "on-demand",
        zgui::platform::KeyboardInteractivity::Exclusive => "exclusive",
        _ => "none",
    };
    let exclusive_zone = match placement.exclusive_zone {
        zgui::platform::ExclusiveZone::Ignore => json!(-1),
        zgui::platform::ExclusiveZone::Avoid => json!(0),
        zgui::platform::ExclusiveZone::Reserve(px) => json!(f64::from(px.0)),
        _ => json!(0),
    };
    let output = match &placement.monitor {
        Some(zgui::platform::MonitorTarget::Name(name)) => json!(name),
        _ => Value::Null,
    };
    let mut anchor = Vec::with_capacity(4);
    if placement.anchors.top {
        anchor.push("top");
    }
    if placement.anchors.right {
        anchor.push("right");
    }
    if placement.anchors.bottom {
        anchor.push("bottom");
    }
    if placement.anchors.left {
        anchor.push("left");
    }
    Some(json!({
        "namespace": namespace,
        "output": output,
        "layer": layer,
        "anchor": anchor,
        "margin": {
            "top": f64::from(placement.margin.top.0),
            "right": f64::from(placement.margin.right.0),
            "bottom": f64::from(placement.margin.bottom.0),
            "left": f64::from(placement.margin.left.0),
        },
        "exclusiveZone": exclusive_zone,
        "keyboard": keyboard,
    }))
}

fn serialize_blur_region(region: &RecordedBlurRegion) -> Value {
    match region {
        RecordedBlurRegion::None => json!("none"),
        RecordedBlurRegion::Full => json!("full"),
        RecordedBlurRegion::Rects(rects) => json!(
            rects
                .iter()
                .map(|rect| json!({
                    "x": f64::from(rect.origin.x.0),
                    "y": f64::from(rect.origin.y.0),
                    "width": f64::from(rect.size.width.0),
                    "height": f64::from(rect.size.height.0),
                }))
                .collect::<Vec<_>>()
        ),
        RecordedBlurRegion::Shapes(shapes) => json!(
            shapes
                .iter()
                .map(|s| json!({
                    "x": s.x, "y": s.y, "width": s.width, "height": s.height
                }))
                .collect::<Vec<_>>()
        ),
    }
}

fn serialize_blur_shapes(region: &RecordedBlurRegion) -> Value {
    match region {
        RecordedBlurRegion::None | RecordedBlurRegion::Rects(_) => json!("none"),
        RecordedBlurRegion::Full => json!("full"),
        RecordedBlurRegion::Shapes(shapes) => json!(
            shapes
                .iter()
                .map(|s| json!({
                    "x": s.x, "y": s.y, "width": s.width, "height": s.height,
                    "radii": s.radii, "cornerExponent": s.corner_exponent, "opacity": s.opacity
                }))
                .collect::<Vec<_>>()
        ),
    }
}

/// Coherence-certified read-only witness proving `SettledFrame`'s tree, frame, and native nodes
/// match the current live window, session, and GPU presentation.
pub(crate) struct SettledFrame<'a> {
    data: Ref<'a, ObserverData>,
}

impl SettledFrame<'_> {
    fn owned(&self) -> &OwnedFrame {
        self.data
            .last
            .as_ref()
            .expect("settled witness holds owned frame")
    }

    pub fn tree(&self) -> &TreeEvidence {
        &self.owned().tree
    }

    pub fn metadata_revision(&self) -> u64 {
        self.owned().metadata_revision
    }

    pub fn time_us(&self) -> u64 {
        self.owned().frame.validation_frame.time_us
    }

    pub fn validation_frame(&self) -> &FrameStamp {
        &self.owned().frame.validation_frame
    }

    pub fn native_node(&self, index: usize) -> Option<NodeId> {
        self.owned().native_nodes.get(index).map(|node| node.native)
    }

    pub fn node_by_document_key(&self, key: zgui_dom::NodeKey) -> Option<&evidence::NodeEvidence> {
        let owned = self.owned();
        let idx = owned
            .native_nodes
            .iter()
            .position(|node| zgui_view_dom::id::to_document(node.native) == Some(key))?;
        owned.tree.nodes.get(idx)
    }
}

/// Encapsulates frame observation, semantic consumption, readback identity, and checkpoint writes.
#[derive(Clone)]
pub(crate) struct FrameObserver(Rc<ObserverInner>);

impl FrameObserver {
    fn new(context: Rc<ObservationContext>) -> Self {
        Self(Rc::new(ObserverInner {
            capture: CaptureHandle::default(),
            context,
            data: RefCell::new(ObserverData {
                requested_metadata: 0,
                requested_blur: 0,
                requested_emit_blur_shapes: false,
                requested_window_geometry: 0,
                semantics: SemanticModel::default(),
                ledger: FrameLedger::default(),
                session: Weak::new(),
                surface: None,
                last: None,
            }),
        }))
    }

    pub fn bind_session(&self, session: Weak<Session>) {
        self.0.data.borrow_mut().session = session;
    }

    pub fn request_metadata_frame(&self, window: &Window, revision: u64) {
        let mut data = self.0.data.borrow_mut();
        let blur_revision = data.surface.as_ref().map_or(0, |s| s.blur_revision());
        let window_geometry_revision = data
            .surface
            .as_ref()
            .map_or(0, |s| s.window_geometry_revision());
        let emit_blur_shapes = self.0.context.emit_blur_shapes.get();
        let needs_frame = data.requested_metadata != revision
            || data.requested_blur != blur_revision
            || data.requested_emit_blur_shapes != emit_blur_shapes
            || data.requested_window_geometry != window_geometry_revision
            || window.blur_pending();
        if needs_frame {
            data.requested_metadata = revision;
            data.requested_blur = blur_revision;
            data.requested_emit_blur_shapes = emit_blur_shapes;
            data.requested_window_geometry = window_geometry_revision;
            window.request_frame();
        }
    }

    pub fn bind_surface(&self, surface: Arc<OffscreenSurface>) {
        self.0.data.borrow_mut().surface = Some(surface);
    }

    pub fn reset_surface(&self) {
        let mut data = self.0.data.borrow_mut();
        data.session = Weak::new();
        data.surface = None;
        data.requested_metadata = 0;
        data.requested_blur = 0;
        data.requested_window_geometry = 0;
        data.semantics = SemanticModel::default();
        data.last = None;
        data.ledger.reset_surface();
        self.0.capture.retire();
    }

    pub fn bump_surface_configuration(&self) {
        self.0.data.borrow_mut().ledger.bump_surface_configuration();
    }

    pub fn last_time_us(&self) -> Option<u64> {
        self.0.data.borrow().ledger.committed_time_us()
    }

    pub fn device_unavailable(&self) -> bool {
        matches!(
            self.0.capture.last_outcome(),
            Some(FrameOutcome::Skipped(SkipReason::DeviceUnavailable))
        )
    }

    pub fn settled<'a>(
        &'a self,
        window: &Window,
        session: Option<&Rc<Session>>,
    ) -> Option<SettledFrame<'a>> {
        let session = session?;
        let region = session.mount_region(window.document_id())?;
        let data = self.0.data.borrow();
        let surface = data.surface.as_ref()?;
        if surface.id() != region.surface {
            return None;
        }
        let blur_revision = surface.blur_revision();
        let window_geometry_revision = surface.window_geometry_revision();
        let capture_state = self.0.capture.state();
        let completed = window.completed_frame();
        if window.has_pending_stylesheets() || window.blur_pending() {
            return None;
        }
        let query = SettledQuery {
            generation: session.generation,
            document_revision: window.dom().revision(),
            metadata_revision: region.bridge.metadata_revision(),
            resource_revision: window.image_resource_revision(),
            style_revision: window.style_revision(),
            configuration_id: capture_state.configuration_id,
            presentation_id: capture_state.presentation_id,
            presented_draw: capture_state.presented_draw,
            completed_coherent: completed
                .as_ref()
                .is_some_and(|frame| frame.layout_document_coherent),
            completed_ordinal: completed.as_ref().map(|frame| frame.ordinal),
            completed_status: completed
                .as_ref()
                .map(|frame| FrameStatus::from(frame.outcome)),
        };
        if data.ledger.is_settled(&query)
            && data.last.as_ref().is_some_and(|last| {
                last.blur_revision == blur_revision
                    && last.frame.extra.contains_key("blurShapes")
                        == self.0.context.emit_blur_shapes.get()
                    && last.window_geometry_revision == window_geometry_revision
            })
        {
            Some(SettledFrame { data })
        } else {
            None
        }
    }

    pub fn write_capture(
        &self,
        settled: &SettledFrame<'_>,
        window: &Window,
        request: CaptureRequest<'_>,
    ) -> Result<Value, Fault> {
        let owned = settled.owned();
        let pixels = self
            .0
            .capture
            .read_current(window.renderer())
            .map_err(capture_error)?;
        if pixels.pixels.size().width != request.dimensions.0 as i32
            || pixels.pixels.size().height != request.dimensions.1 as i32
        {
            return Err(Error::new(
                "E_READBACK",
                7,
                "presented extent differs from current surface configuration",
            )
            .into());
        }
        let png = capture::png(&pixels.pixels, pixels.target.opaque).map_err(capture_error)?;
        if owned.presentation != pixels.presentation_id
            || owned.configuration != pixels.configuration_id
        {
            return Err(Error::new(
                "E_CAPTURE_NOT_READY",
                5,
                "pixel presentation and owned tree have different identities",
            )
            .into());
        }
        let paths = CapturePaths::new(request.id, &owned.frame.surface).map_err(Fault::from)?;
        let mut frame = owned.frame.clone();
        frame.capture_id = Some(paths.id().to_owned());
        frame.extra.insert("readiness".into(), request.readiness);
        frame.extra.insert("resources".into(), request.resource);
        frame.extra.insert(
            "allowedPendingAssets".into(),
            json!(request.allowed_pending),
        );
        frame
            .extra
            .insert("physicalWidth".into(), json!(pixels.pixels.size().width));
        frame
            .extra
            .insert("physicalHeight".into(), json!(pixels.pixels.size().height));
        frame.png_digest = Some(output::digest(&png));
        let tree_value = serde_json::to_value(&owned.tree)
            .map_err(|e| Error::new("E_OUTPUT_IO", 8, e.to_string()))?;
        let tree_bytes = output::json_bytes(&tree_value)?;
        frame.tree_digest = Some(output::digest(&tree_bytes));
        let frame_value = serde_json::to_value(&frame)
            .map_err(|e| Error::new("E_OUTPUT_IO", 8, e.to_string()))?;
        self.0
            .context
            .sink
            .borrow_mut()
            .write_capture(&paths, &png, &tree_bytes, &frame_value)?;
        Ok(paths.summary())
    }

    pub fn publish_failure_evidence(
        &self,
        window: Option<&Window>,
        readiness: Value,
        satisfies: bool,
    ) -> Result<Value, Error> {
        let data = self.0.data.borrow();
        let Some(last) = data.last.as_ref() else {
            return Ok(json!({"available": false}));
        };
        // An empty post-fault document is not publishable evidence; recovery
        // selects the last complete checkpoint instead.
        if last.tree.nodes.is_empty() {
            return Ok(json!({"available": false}));
        }
        last.tree.validate_topology()?;
        // Read only an already presented buffer; never pump or enter application code.
        let pixels = window
            .and_then(|window| self.0.capture.read_current(window.renderer()).ok())
            .filter(|pixels| {
                pixels.presentation_id == last.presentation
                    && pixels.configuration_id == last.configuration
            })
            .map(|pixels| capture::png(&pixels.pixels, pixels.target.opaque).map_err(capture_error))
            .transpose()?;
        self.0.context.sink.borrow_mut().publish_historical(
            &last.tree,
            &last.frame,
            pixels.as_deref(),
            HistoricalStatus {
                satisfies_failure_revision: Some(satisfies),
                readiness: Some(readiness),
                tree_role: "failure-tree",
            },
        )
    }
}
