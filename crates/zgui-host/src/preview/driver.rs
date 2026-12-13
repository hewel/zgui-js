use std::{cell::{Cell, RefCell}, collections::BTreeMap, rc::Rc, time::{Duration, Instant}};

use serde_json::{Value, json};
use zgui::{geom::{DevicePx, Point, Size}, platform::{AppHandler, ColorScheme, IdlePolicy, MonitorInfo, PlatformCapabilities, PlatformCx, Surface as PlatformSurface, SurfaceEvent, SurfaceId, WakeReason}, runtime::{Runtime, Window}};
use zgui_platform_headless::{Headless, SessionLockDecision};

use crate::{package::Package, session::{ResourceCounts, RetirementFailure, RuntimeTelemetry, Session, SessionError, SessionModule, SessionPolicy, SessionRetirement}};
use crate::session_host::{ImageChoice, RecoveryPolicy, RuntimeSurface, SessionHost, SurfaceOpacity, TurnError};
use crate::shell::Monitor;
use super::{Error, fixture::FixtureDefinition, output::Output, pipeline::{self, CaptureRequest, CheckpointSink, FrameObserver, FrameObservers, ObservationMode, OutputSink, Pipeline}, profile::{self, Limits, LoadedProfile, Surface}, resources};
use crate::{assets::{ContractFailure, fixture::{FixtureRuntime, LockOutcome}}, environment::Environment};

mod actions;
mod timeline;

pub type SharedOutput = Rc<RefCell<Output>>;

#[derive(Clone, Debug)]
pub struct Fault {
    pub error: Error,
    pub diagnostic: Option<Value>,
}
impl From<Error> for Fault {
    fn from(error: Error) -> Self { Self { error, diagnostic: None } }
}
impl From<ContractFailure> for Fault {
    fn from(error:ContractFailure)->Self {
        Error::new(error.code,if error.code=="E_ASSERTION"{4}else{6},error.message).into()
    }
}
impl Fault {
    pub(crate) fn application(error: SessionError) -> Self {
        match error {
            SessionError::Contract(contract) => contract.into(),
            SessionError::Diagnostic(diagnostic) => {
                let (code, exit) = match diagnostic.kind {
                    _ if diagnostic.is_oom() => ("E_MEMORY_BUDGET", 5),
                    js_runtime::DiagnosticKind::Interrupted | js_runtime::DiagnosticKind::BudgetExceeded => ("E_JOB_BUDGET", 5),
                    _ if diagnostic.phase == "promise rejection" => ("E_UNHANDLED_REJECTION", 3),
                    _ => ("E_JS_EXCEPTION", 3),
                };
                Self {
                    error: Error::new(code, exit, &diagnostic.message),
                    diagnostic: Some(json!({"kind":format!("{:?}",diagnostic.kind),"phase":diagnostic.phase,
                        "message":diagnostic.message,"generatedStack":diagnostic.generated_stack.as_ref().or(diagnostic.stack.as_ref()),
                        "mappedStack":diagnostic.stack,"mappingApplied":diagnostic.generated_stack.is_some()})),
                }
            }
            SessionError::InvalidState(message) => Error::new("E_HOST_INVARIANT", 9, message).into(),
            SessionError::Style { code, message, details } => Error::new(code, 3, message).with_details(details).into(),
        }
    }
}

struct PreviewHost {
    native: Runtime,
    host: SessionHost,
    deadline: Rc<Cell<Instant>>,
    run_deadline: Instant,
    step_budget: Duration,
    teardown_budget: Duration,
    observers: FrameObservers,
    monitors: Vec<Monitor>,
    recreate_shell: Option<String>,
    pending_reload: Option<SessionModule>,
    last_reload: Option<crate::session_host::ReloadOutcome>,
    fault: Option<Fault>,
    retired: Option<SessionRetirement>,
    retired_telemetry: Rc<Cell<Option<RuntimeTelemetry>>>,
    retired_work_counts: Rc<Cell<ui_bridge::WorkCounts>>,
}
impl PreviewHost {
    fn session(&self) -> Option<&Rc<Session>> { self.host.sessions().next() }
    /// Monotonic cumulative bridge work across all retired generations plus active sessions.
    fn cumulative_bridge_work(&self) -> ui_bridge::WorkCounts {
        let mut total = self.retired_work_counts.get();
        for session in self.host.sessions().filter(|session| !session.is_disposed()) {
            total.saturating_add_assign(session.bridges.work_counts());
        }
        total
    }
    fn fail(&mut self, cx: &dyn PlatformCx, fault: Fault) {
        if self.fault.is_none() { self.fault = Some(fault); }
        self.host.hide_lock_ui();
        // The handler guards stop queued entries. The driver publishes the cause
        // before bounded disposal, so a blocked cleanup cannot erase that cause.
        cx.request_exit();
    }
    fn after_native(&mut self, cx: &dyn PlatformCx) {
        if self.fault.is_some() { return; }
        if let Some(error) = self.native.failure().take() { self.fail(cx, pipeline::preview_app_error(error).into()); return; }
        if self.host.pending_regions() != 0 {
            self.host.set_monitor_snapshot(&self.monitors);
            if self.host.sessions().next().is_some() || self.native.windows().len() != 1 {
                self.fail(cx, Error::new("E_HOST_INVARIANT", 9, "preview requires exactly one current native document").into()); return;
            }
            let retry: Rc<dyn Fn(zgui::view::DocumentId, u64)> = Rc::new(|_, _| {});
            let attached = {
                let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::PackageOnly);
                self.host.attach(&mut surface, cx.waker(), retry)
            };
            if let Err(error) = attached { self.fail(cx, Fault::application(error)); return; }
        }
        let retry: Rc<dyn Fn(zgui::view::DocumentId, u64)> = Rc::new(|_, _| {});
        if let Err(TurnError::Checkpoint(error) | TurnError::Shell(error)) =
            self.host.turn(&mut self.native, cx, ImageChoice::PackageOnly, &self.monitors, &retry)
        {
            self.fail(cx, Fault::application(error));
            return;
        }
        if self.host.service_node_captures(&mut self.native, cx, None)
            && let Err(TurnError::Checkpoint(error) | TurnError::Shell(error)) =
                self.host.turn(&mut self.native, cx, ImageChoice::PackageOnly, &self.monitors, &retry)
        {
            self.fail(cx, Fault::application(error));
            return;
        }
        if let Some(name) = self.recreate_shell.take()
            && let Err(error) = self.host.recreate_shell_surface(&mut self.native, cx, ImageChoice::PackageOnly, &self.monitors, &name)
        {
            self.fail(cx, Fault::application(error));
            return;
        }
        if let Some(module) = self.pending_reload.take() {
            let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::PackageOnly);
            self.last_reload = Some(match self.host.replace_current(&mut surface, module, || retry.clone()) {
                Ok(replacement) => replacement.outcome,
                Err(_) => crate::session_host::ReloadOutcome::Rejected("no active mount region to reload".into()),
            });
            if let Err(error) = self.host.shell_turn(&mut self.native, cx, ImageChoice::PackageOnly, &self.monitors, &retry) {
                self.fail(cx, Fault::application(error));
                return;
            }
        }
        let Some(session) = self.session() else { return; };
        for window in self.native.windows() {
            if let Some(region) = session.mount_region(window.document_id())
                && let Some(observer) = self.observers.get(region.surface)
            {
                observer.bind_session(Rc::downgrade(session));
                observer.request_metadata_frame(window, region.bridge.metadata_revision());
            }
        }
        self.observers.retain(self.native.windows());
    }
}
impl AppHandler for PreviewHost {
    fn surfaces_available(&mut self, cx: &dyn PlatformCx) {
        self.native.surfaces_available(cx);
        // Cold headless graphics / Lavapipe initialization runs inside `native.surfaces_available`
        // before any JS executes; start the initial bootstrap step budget afterward while still
        // clamping to `run_deadline`.
        if self.host.generation() == 0 {
            self.deadline.set(self.run_deadline.min(Instant::now() + self.step_budget));
        }
        self.after_native(cx);
    }
    fn surfaces_lost(&mut self, cx: &dyn PlatformCx) {
        let deadline = self.deadline.get();
        self.deadline.set(deadline.min(Instant::now() + self.teardown_budget));
        self.host.stop_shell_surfaces(&mut self.native, cx);
        if let Some(session) = self.session() {
            let report = session.retire();
            if let Some(fault) = evaluate_retirement(Some(&report)) {
                self.fail(cx, fault);
            }
            self.retired = Some(report);
        }
        self.host.stop(&mut RuntimeSurface::new(&mut self.native, cx, ImageChoice::PackageOnly));
        self.deadline.set(deadline);
        self.observers.reset();
        self.native.surfaces_lost(cx);
    }
    fn surface_event(&mut self, cx: &dyn PlatformCx, surface: SurfaceId, event: SurfaceEvent) {
        if self.fault.is_some() { return; }
        if let Err(error) = self.host.surface_event(&mut self.native, cx, surface, event) {
            self.fail(cx, Fault::application(error));
            return;
        }
        self.after_native(cx);
    }
    fn wake(&mut self, cx: &dyn PlatformCx, reason: WakeReason) {
        if self.fault.is_some() { return; }
        match reason {
            WakeReason::ClipboardRead { serial, result } => {
                if let Err(result) = self.host.resolve_clipboard_read(serial, result) {
                    self.native.wake(cx, WakeReason::ClipboardRead { serial, result });
                }
            }
            WakeReason::ActivationToken { serial, token } => {
                self.host.resolve_activation_token(serial, token);
            }
            other => self.native.wake(cx, other),
        }
        self.after_native(cx);
    }
    fn idle(&mut self, cx: &dyn PlatformCx) -> IdlePolicy { if self.fault.is_some() { IdlePolicy::Block } else { self.native.idle(cx) } }
    fn deadline_reached(&mut self, cx: &dyn PlatformCx) { if self.fault.is_none() { self.native.deadline_reached(cx); self.after_native(cx); } }
    fn shutting_down(&mut self, cx: &dyn PlatformCx) {
        self.host.stop_shell_surfaces(&mut self.native, cx);
        for session in self.host.sessions() { let _ = session.retire(); }
        self.native.shutting_down(cx);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ShellGeometry {
    width: f64,
    height: f64,
    scale: f64,
    refresh: Option<u32>,
}

pub struct Driver {
    pipeline: Pipeline<PreviewHost>,
    observers: FrameObservers,
    shell_geometry: BTreeMap<SurfaceId, ShellGeometry>,
    deadline: Rc<Cell<Instant>>,
    run_deadline: Instant,
    teardown_budget: Duration,
    step_start_frame: Cell<u64>,
    step_start_checkpoints: Cell<(u64, crate::session::CheckpointTelemetry)>,
    step_start_bridge_work: Cell<ui_bridge::WorkCounts>,
    step_start_monitor_rebuilds: Cell<u64>,
    limits: Limits,
    dimensions: (u32,u32),
    surface: Surface,
    environment: Rc<Environment>,
    pub(super) fixtures: Rc<FixtureRuntime>,
    maximum_time_us: u64,
    pure_shell: bool,
    shell_capable: bool,
    lock_capable: bool,
    bundle_dir: std::path::PathBuf,
    scenario_dir: std::path::PathBuf,
    /// A mount fault observed while the harness already owned the session; the
    /// first `check` reports it so the run can persist the cause before finish.
    startup_fault: Option<Fault>,
}
pub(super) fn stylesheet(profile: &LoadedProfile) -> String {
    let surface = &profile.profile.surface;
    let scheme = &profile.profile.theme;
    let foreground = if scheme == "light" {
        "#171b24"
    } else {
        "#edf2fa"
    };
    // A theme's inherited background token must not fill a transparent canvas.
    let (background_prefix, background_suffix) = if surface.opaque {
        ("var(--zui-color-background, ", ")")
    } else {
        ("", "")
    };
    format!(
        "@layer zgui.ua, zgui.tokens, zgui.components; \
         @layer zgui.ua {{ :root {{ margin: 0; padding: 0; display: block; box-sizing: border-box; \
         width: 100%; height: 100%; color-scheme: {scheme}; \
         background-color: {background_prefix}{}{background_suffix}; \
         color: var(--zui-color-foreground, {foreground}); font-size: 14px; }} }} \
         :root {{ font-family: {}; }}",
        surface.background, profile.font_family_css,
    )
}

#[derive(Default)]
pub struct ReloadConfig {
    pub dev_state: bool,
    pub bundle_dir: std::path::PathBuf,
    pub scenario_dir: std::path::PathBuf,
}

impl Driver {
    pub fn new(
        profile: &LoadedProfile,
        package: Rc<Package>,
        fixture: FixtureDefinition,
        output: SharedOutput,
        run_deadline: Instant,
        stylesheet: String,
        reload: ReloadConfig,
    ) -> Result<Self, Fault> {
        Self::with_sink_configured(
            profile,
            package,
            fixture,
            Box::new(OutputSink(output)),
            run_deadline,
            stylesheet,
            reload,
        )
    }

    #[cfg(test)]
    pub(super) fn with_sink(profile: &LoadedProfile, package: Rc<Package>, fixture:FixtureDefinition, sink: Box<dyn CheckpointSink>, run_deadline: Instant, stylesheet:String) -> Result<Self, Fault> {
        Self::with_sink_configured(profile, package, fixture, sink, run_deadline, stylesheet, ReloadConfig::default())
    }

    fn with_sink_configured(
        profile: &LoadedProfile,
        package: Rc<Package>,
        fixture: FixtureDefinition,
        sink: Box<dyn CheckpointSink>,
        run_deadline: Instant,
        stylesheet: String,
        reload: ReloadConfig,
    ) -> Result<Self, Fault> {
        let ReloadConfig { dev_state, bundle_dir, scenario_dir } = reload;
        let mut capabilities = PlatformCapabilities::none();
        capabilities.session_lock = true;
        capabilities.clipboard_formats = vec![
            zgui::platform::ClipboardFormat::Text,
            zgui::platform::ClipboardFormat::Image,
            zgui::platform::ClipboardFormat::FileSelection,
        ];
        let platform = Headless::new().with_capabilities(capabilities)
            .with_blur_capabilities(profile.profile.background_blur, profile.profile.blur_shapes);
        if let Some(clip) = &fixture.services.clipboard {
            use zgui::platform::{Clipboard, ClipboardData, ClipboardKind, ClipboardWriteOptions};
            let opts = if clip.secret { ClipboardWriteOptions::SECRET } else { ClipboardWriteOptions::default() };
            if let Some(text) = &clip.text {
                let _ = platform.memory_clipboard().write(ClipboardKind::Standard, ClipboardData::Text(text.clone().into()), opts);
            } else if let Ok(Some(bytes)) = clip.image_bytes() {
                let _ = platform.memory_clipboard().write(
                    ClipboardKind::Standard,
                    ClipboardData::Image { media_type: "image/png".into(), bytes },
                    opts,
                );
            } else if let Some(files) = &clip.file_selection {
                let _ = platform.memory_clipboard().write(
                    ClipboardKind::Standard,
                    ClipboardData::FileSelection {
                        paths: files.paths.clone(),
                        cut: files.cut,
                    },
                    opts,
                );
            }
        }
        if let Some(lock) = &fixture.services.session_lock {
            platform.set_session_lock_decision(match lock.outcome {
                LockOutcome::Locked => SessionLockDecision::Lock,
                LockOutcome::Finished => SessionLockDecision::Refuse,
            });
        }
        let (epoch,start)=match profile.profile.clock {
            profile::Clock::Virtual{epoch_ms,start_us}=>(Some(epoch_ms),start_us),
            profile::Clock::Wall{}=>(None,0),
        };
        platform.virtual_clock().advance(Duration::from_micros(start));
        let environment=Environment::new(platform.clock(),epoch,profile.profile.random.seed);
        let fixtures=FixtureRuntime::new(fixture,environment.clone());
        let lock_capable = package.manifest.capabilities.session_lock;
        let shell_capable = package.manifest.capabilities.shell_surfaces || lock_capable;
        let pure_shell = profile.profile.pure_shell;
        if pure_shell && !shell_capable {
            return Err(Error::new("E_CAPABILITY", 6, "pureShell requires capabilities.shellSurfaces or capabilities.sessionLock").into());
        }
        let mode = if pure_shell { ObservationMode::ShellOnly }
            else if shell_capable { ObservationMode::PrimaryAndShell }
            else { ObservationMode::PrimaryOnly };
        let observers = FrameObservers::new(package.manifest.build_id.clone(), environment.clone(), sink, mode);
        observers.set_emit_blur_shapes(profile.profile.blur_shapes);
        let pending = Rc::new(RefCell::new(Vec::new()));
        let surface = &profile.profile.surface;
        let step_budget = Duration::from_millis(profile.profile.limits.max_step_wall_ms);
        let deadline = Rc::new(Cell::new(run_deadline.min(Instant::now() + step_budget)));
        let defaults = js_runtime::RuntimeLimits::default();
        let entry_timeout = Duration::from_millis(profile.profile.limits.max_js_entry_wall_ms);
        let limits = js_runtime::RuntimeLimits {
            entry_timeout,
            mount_timeout: entry_timeout,
            bootstrap_timeout: step_budget,
            cleanup_timeout: defaults.cleanup_timeout.max(entry_timeout.min(Duration::from_millis(250))),
            job_timeout: Duration::from_millis(profile.profile.limits.max_pump_wall_ms),
            ..defaults
        };
        // Native surface shutdown and telemetry share the enclosing window, not the JS entry's budget.
        let teardown_budget = step_budget.min(Duration::from_secs(1)).max(limits.cleanup_timeout);
        let shell_opacity = if surface.opaque { SurfaceOpacity::Opaque } else { SurfaceOpacity::Transparent };
        let retired_telemetry = Rc::new(Cell::new(None));
        let retired_work_counts = Rc::new(Cell::new(ui_bridge::WorkCounts::default()));
        let mut session_policy = SessionPolicy::preview(limits, deadline.clone(), environment.clone(), fixtures.clone())
            .with_reduced_motion(profile.profile.reduced_motion)
            .with_dev_state(dev_state)
            .with_preview_telemetry(Rc::clone(&retired_telemetry), profile.profile.limits.max_js_heap_used_bytes.is_some())
            .with_retired_work_counts(Rc::clone(&retired_work_counts))
            .with_capture_registry(Some(observers.capture_registry()));
        if let Some(heap_bytes) = profile.profile.limits.max_js_heap_bytes {
            session_policy = session_policy.with_memory_limit_bytes(heap_bytes);
        }
        if let Some(stack_bytes) = profile.profile.limits.max_js_stack_bytes {
            session_policy = session_policy.with_stack_limit_bytes(stack_bytes);
        }
        let mut session_host = SessionHost::new(
            pending.clone(),
            SessionModule::package(package.clone()),
            session_policy,
            RecoveryPolicy::Propagate,
            shell_opacity,
        );
        if pure_shell { session_host.set_pure_shell(profile.fonts.clone()); }
        platform.set_color_scheme(Some(if profile.profile.theme == "dark" { ColorScheme::Dark } else { ColorScheme::Light }));
        let observer_ref = observers.clone();
        let deadline_ref = deadline.clone();
        let pipeline = pipeline::for_preview(profile, &package, platform, stylesheet, &observers, pending, move |native| PreviewHost {
            native,
            host: session_host,
            deadline: deadline_ref,
            run_deadline,
            step_budget,
            teardown_budget,
            observers: observer_ref,
            monitors: Vec::new(),
            recreate_shell: None,
            pending_reload: None,
            last_reload: None,
            fault: None,
            retired: None,
            retired_telemetry,
            retired_work_counts,
        })?;
        let mut driver = Self { pipeline,observers,shell_geometry:BTreeMap::new(),deadline,run_deadline,teardown_budget,step_start_frame:Cell::new(0),step_start_checkpoints:Cell::new((0, crate::session::CheckpointTelemetry::default())),step_start_bridge_work:Cell::new(ui_bridge::WorkCounts::default()),step_start_monitor_rebuilds:Cell::new(0),limits:profile.profile.limits.clone(),
            dimensions:(profile.physical_width,profile.physical_height),surface:surface.clone(),
            environment,fixtures,maximum_time_us:start+profile.profile.limits.max_virtual_duration_ms*1000,startup_fault:None,pure_shell,shell_capable,lock_capable,bundle_dir,scenario_dir };
        let setup = if pure_shell { driver.check() } else { driver.bind_main() };
        if let Err(fault) = setup.and_then(|_| driver.sync_shell_surfaces()) { driver.startup_fault = Some(fault); }
        Ok(driver)
    }
    fn bind_main(&mut self) -> Result<(), Fault> {
        self.check()?;
        let surface = self.window("main")?.surface().id();
        let offscreen = self.pipeline.platform().offscreen(surface)
            .ok_or_else(||Error::new("E_HOST_INVARIANT",9,"current native main has no headless surface"))?;
        offscreen.set_refresh_rate_millihertz(Some(self.surface.refresh_rate_milli_hz));
        offscreen.set_logical_size(Size::new(
            zgui::geom::CssPx(self.surface.width as f32),
            zgui::geom::CssPx(self.surface.height as f32),
        ));
        self.observer(surface)?.bind_surface(offscreen);
        self.pipeline.deliver(surface, SurfaceEvent::ScaleFactorChanged { scale_factor:self.surface.scale,
            size:Size::new(DevicePx(self.dimensions.0 as f32),DevicePx(self.dimensions.1 as f32)) });
        self.pipeline.deliver(surface, SurfaceEvent::Focused(true));
        self.window("main")?.request_frame();
        self.check()
    }

    fn sync_shell_surfaces(&mut self) -> Result<(), Fault> {
        let app = self.pipeline.app();
        self.shell_geometry.retain(|id, _| app.native.windows().iter().any(|window| window.surface().id() == *id));
        // The platform context can change independently of a shell declaration.
        // Keep synthetic configuration separate from explicit scenario resizes.
        let changed: Vec<_> = app.native.windows().iter().filter_map(|window| {
            let id = window.surface().id();
            let (visual_width, visual_height, output) = app.host.shell_geometry(id)?;
            let visual_height = window.popup_auto_height_reserve()
                .or_else(|| window.popup_auto_height_resolved())
                .map_or(visual_height, f64::from);
            let insets = app.host.shell_geometry_insets(id);
            let width = visual_width + insets.left + insets.right;
            let height = visual_height + insets.top + insets.bottom;
            let monitor = match output {
                Some(output) => app.monitors.iter().find(|monitor| monitor.id == output),
                None => app.monitors.first(),
            };
            let next = ShellGeometry { width, height, scale: monitor.map_or(1.0, |monitor| monitor.scale),
                refresh: monitor.and_then(|monitor| monitor.refresh_rate_milli_hz) };
            (self.shell_geometry.get(&id) != Some(&next)).then_some((id, next))
        }).collect();
        for (surface, geometry) in changed {
            if self.by_surface(surface).is_none() { continue; }
            let dimensions = profile::physical_dimensions(geometry.width, geometry.height, geometry.scale)?;
            let previous = self.shell_geometry.insert(surface, geometry);
            let offscreen = self.pipeline.platform().offscreen(surface)
                .ok_or_else(|| Error::new("E_HOST_INVARIANT",9,"named native window has no headless surface"))?;
            let observer = self.observer(surface)?;
            offscreen.set_refresh_rate_millihertz(geometry.refresh);
            let target_size = Size::new(DevicePx(dimensions.0 as f32), DevicePx(dimensions.1 as f32));
            let target_logical = Size::new(
                zgui::geom::CssPx(geometry.width as f32),
                zgui::geom::CssPx(geometry.height as f32),
            );
            if previous.is_some()
                && offscreen.size() == target_size
                && offscreen.logical_size() == target_logical
                && (offscreen.scale_factor() - geometry.scale).abs() < f64::EPSILON
            {
                continue;
            }
            offscreen.set_logical_size(target_logical);
            if previous.is_none() { observer.bind_surface(offscreen); }
            else { observer.bump_surface_configuration(); }
            self.pipeline.deliver(surface, SurfaceEvent::ScaleFactorChanged {
                scale_factor: geometry.scale, size: target_size,
            });
            if previous.is_none() { self.pipeline.deliver(surface, SurfaceEvent::Focused(true)); }
            if let Some(window) = self.by_surface(surface) { window.request_frame(); }
            self.check()?;
        }
        Ok(())
    }

    /// Toggle live offscreen compositor background blur support and settle reactive updates.
    pub fn set_background_blur_supported(&mut self, supported: bool) -> Result<Value, Fault> {
        self.settle(false)?;
        self.pipeline.platform_mut().set_background_blur_supported(supported);
        self.settle(false)?;
        self.sync_shell_surfaces()?;
        Ok(json!({
            "supported": supported,
            "timeUs": self.environment.now_us(),
            "readiness": self.readiness(),
        }))
    }

    pub fn set_blur_shapes_supported(&mut self, supported: bool) -> Result<Value, Fault> {
        self.settle(false)?;
        self.observers.set_emit_blur_shapes(supported);
        self.pipeline.platform_mut().set_blur_shapes_supported(supported);
        self.settle(false)?;
        self.sync_shell_surfaces()?;
        Ok(json!({
            "supported": supported,
            "timeUs": self.environment.now_us(),
            "readiness": self.readiness(),
        }))
    }

    /// Apply a preview output snapshot and settle the resulting shell surface changes.
    pub fn set_monitors(&mut self, monitors: &[Monitor]) -> Result<Value, Fault> {
        self.settle(false)?;
        let normalized: Vec<Monitor> = monitors.iter().cloned().map(|mut monitor| {
            monitor.normalize_logical_size();
            monitor
        }).collect();
        if self.pipeline.app().monitors != normalized {
            let native = normalized.iter().map(|monitor| {
                let mut info = MonitorInfo::new(
                    Point::new(DevicePx(monitor.x as f32), DevicePx(monitor.y as f32)),
                    Size::new(DevicePx(monitor.width as f32), DevicePx(monitor.height as f32)), monitor.scale,
                )
                .with_logical_size(Size::new(
                    zgui::geom::CssPx(monitor.logical_width() as f32),
                    zgui::geom::CssPx(monitor.logical_height() as f32),
                ))
                .with_name(monitor.id.clone());
                info.refresh_rate_millihertz = monitor.refresh_rate_milli_hz;
                info
            }).collect();
            self.pipeline.platform().set_monitors(native);
            let app = self.pipeline.app_mut();
            app.monitors = normalized.clone();
        }
        self.settle(false)?;
        let surfaces = self.pipeline.app().session().map(|session| {
            session.mount_regions().into_iter().map(|(name, _)| name).collect::<Vec<_>>()
        }).unwrap_or_default();
        Ok(json!({"monitors":normalized,"surfaces":surfaces,"timeUs":self.environment.now_us(),"readiness":self.readiness()}))
    }
    pub fn generation(&self) -> u64 { self.pipeline.app().host.generation() }
    /// Recreate the real native document while retaining run time, RNG and fixture history.
    pub fn lifecycle_reload(
        &mut self,
        bundle: Option<&str>,
        expect: super::scenario::ReloadExpect,
    ) -> Result<Value, Fault> {
        use super::scenario::ReloadExpect;
        self.check()?;
        let target_path = match bundle {
            Some(path) => {
                let pb = std::path::PathBuf::from(path);
                if pb.is_absolute() { pb } else { self.scenario_dir.join(pb) }
            }
            None => self.bundle_dir.clone(),
        };
        let package = match Package::load(&target_path) {
            Ok(package) => Rc::new(package),
            Err(error) => {
                if expect == ReloadExpect::Rejected {
                    return Ok(json!({
                        "status": "rejected",
                        "stage": "package",
                        "generation": self.generation(),
                        "diagnostic": error.to_string(),
                    }));
                }
                return Err(Error::new("E_BUNDLE", 3, error.to_string()).into());
            }
        };
        let build_id = package.manifest.build_id.clone();
        self.pipeline.app_mut().pending_reload = Some(SessionModule::package(package));
        self.pipeline.platform().waker().wake(WakeReason::AppWork);
        self.pump_application()?;
        let outcome = self.pipeline.app_mut().last_reload.take();
        match outcome {
            Some(crate::session_host::ReloadOutcome::Mounted { generation, predecessor_leak, css_only }) => {
                if expect == ReloadExpect::Rejected {
                    return Err(Error::new(
                        "E_ASSERTION",
                        4,
                        format!("expected reload candidate to be rejected, but generation {generation} was accepted"),
                    ).into());
                }
                self.bundle_dir = target_path;
                self.settle(false)?;
                let mut trace = json!({
                    "status": "accepted",
                    "generation": generation,
                    "buildId": build_id,
                });
                if css_only {
                    trace["cssOnly"] = json!(true);
                }
                if let Some(leak) = predecessor_leak {
                    trace["predecessorLeak"] = json!(leak);
                }
                Ok(trace)
            }
            Some(crate::session_host::ReloadOutcome::Rejected(error) | crate::session_host::ReloadOutcome::Fallback(error)) => {
                if expect == ReloadExpect::Accepted {
                    return Err(Fault::application(error));
                }
                self.settle(false)?;
                Ok(json!({
                    "status": "rejected",
                    "generation": self.generation(),
                    "diagnostic": error.to_string(),
                }))
            }
            None => Err(Error::new("E_HOST_INVARIANT", 9, "lifecycle.reload did not produce a reload outcome").into()),
        }
    }

    pub fn recreate(&mut self, name: &str) -> Result<Value, Fault> {
        self.check()?;
        let old_surface = self.window(name)?.surface().id();
        let old_document = format!("{:?}",self.window(name)?.document_id());
        let old_generation = self.generation();
        let time = self.environment.now_us();
        if name != "main" {
            self.pipeline.app_mut().recreate_shell = Some(name.to_owned());
            self.pipeline.platform().waker().wake(WakeReason::AppWork);
            self.settle_surface(Some(name))?;
            let window = self.window(name)?;
            let new_surface = window.surface().id();
            let new_document = format!("{:?}", window.document_id());
            if new_surface == old_surface || new_document == old_document || self.generation() != old_generation {
                return Err(Error::new("E_HOST_INVARIANT",9,"named recreate did not replace exactly one mount region").into());
            }
            return Ok(json!({"oldSurfaceId":format!("{old_surface:?}"),"newSurfaceId":format!("{new_surface:?}"),
                "oldDocumentId":old_document,"newDocumentId":new_document,"oldGeneration":old_generation,
                "generation":self.generation(),"fromTimeUs":time,"timeUs":self.environment.now_us(),
                "readiness":self.readiness_for(Some(name))}));
        }
        self.pipeline.suspend();
        self.check()?;
        if !self.pipeline.app().native.windows().is_empty() {
            return Err(Error::new("E_HOST_INVARIANT",9,"suspended runtime retained native windows").into());
        }
        // The native harness may retain old offscreen entries. Only Runtime.windows owns main.
        self.pipeline.resume();
        self.check()?;
        let new_surface = self.window("main")?.surface().id();
        let new_document = format!("{:?}",self.window("main")?.document_id());
        if new_surface==old_surface || new_document==old_document || self.generation()!=old_generation+1 {
            return Err(Error::new("E_HOST_INVARIANT",9,"surface resume did not create a fresh native generation").into());
        }
        self.observer(new_surface)?.bump_surface_configuration();
        self.bind_main()?;
        self.settle(true)?;
        let retired = self.pipeline.app().retired.as_ref().map(|report| json!({
            "generation": report.generation,
            "before": report.before,
            "resources": report.counts,
            "clean": report.counts == ResourceCounts::default() && report.failure.is_none(),
        }));
        Ok(json!({"oldSurfaceId":format!("{old_surface:?}"),"newSurfaceId":format!("{new_surface:?}"),
            "oldDocumentId":old_document,"newDocumentId":new_document,"oldGeneration":old_generation,
            "generation":self.generation(),"fromTimeUs":time,"timeUs":self.environment.now_us(),
            "retired":retired,"readiness":self.readiness()}))
    }
    pub fn begin_step(&self, action: u64, timeout_ms: Option<u64>) {
        self.step_start_frame.set(self.observers.begin_step(action));
        let app = self.pipeline.app();
        let cp = app
            .session()
            .map(|s| (s.generation, s.checkpoint_telemetry()))
            .unwrap_or_default();
        self.step_start_checkpoints.set(cp);
        self.step_start_bridge_work.set(app.cumulative_bridge_work());
        self.step_start_monitor_rebuilds
            .set(app.host.monitor_topology_rebuilds());
        self.deadline.set(self.run_deadline.min(Instant::now()+Duration::from_millis(timeout_ms.unwrap_or(self.limits.max_step_wall_ms).min(self.limits.max_step_wall_ms))));
    }

    pub fn take_step_telemetry(&mut self) -> Value {
        let (mut telemetry, frame_work) = self.observers.take_step_telemetry_with_work();
        let app = self.pipeline.app();
        let (start_gen, start_cp) = self.step_start_checkpoints.get();
        let start_bw = self.step_start_bridge_work.get();
        let monitor_rebuilds = app
            .host
            .monitor_topology_rebuilds()
            .saturating_sub(self.step_start_monitor_rebuilds.get());
        if let Some(session) = app.session() {
            let end_cp = session.checkpoint_telemetry();
            let base = if session.generation == start_gen {
                start_cp
            } else {
                crate::session::CheckpointTelemetry::default()
            };
            telemetry["checkpoints"] = json!({
                "generation": session.generation,
                "mode": session.checkpoint_admission_mode(),
                "outOfFrameCount": end_cp.out_of_frame_count.saturating_sub(base.out_of_frame_count),
                "inFrameCount": end_cp.in_frame_count.saturating_sub(base.in_frame_count),
                "outOfFrameTotalUs": end_cp.out_of_frame_total_us.saturating_sub(base.out_of_frame_total_us),
                "inFrameTotalUs": end_cp.in_frame_total_us.saturating_sub(base.in_frame_total_us),
                "cumulativeMaxStepUs": end_cp.max_step_us,
                "softYields": end_cp.soft_yields.saturating_sub(base.soft_yields),
                "tailOverflows": end_cp.tail_overflows.saturating_sub(base.tail_overflows),
            });
        }
        if app.session().is_some() || app.host.generation() > 0 {
            let generation = app
                .session()
                .map_or_else(|| app.host.generation(), |s| s.generation);
            let end_bw = app.cumulative_bridge_work();
            telemetry["workCounts"] = work_counts_json(
                generation,
                end_bw.saturating_sub(start_bw),
                &frame_work,
                monitor_rebuilds,
            );
        }
        telemetry
    }

    pub(super) fn mount_duration(&self) -> Option<Duration> {
        self.pipeline.app().session().map(|session| session.mount_duration.get())
    }

    pub fn run_telemetry(&self) -> Value {
        let (mut summary, run_work) = self.observers.run_telemetry_with_work();
        let app = self.pipeline.app();
        if let Some(session) = app.session() {
            let c = session.checkpoint_telemetry();
            summary["checkpoints"] = json!({
                "generation": session.generation,
                "mode": session.checkpoint_admission_mode(),
                "outOfFrameCount": c.out_of_frame_count,
                "inFrameCount": c.in_frame_count,
                "outOfFrameTotalUs": c.out_of_frame_total_us,
                "inFrameTotalUs": c.in_frame_total_us,
                "maxStepUs": c.max_step_us,
                "softYields": c.soft_yields,
                "tailOverflows": c.tail_overflows,
            });
        }
        if app.session().is_some() || app.host.generation() > 0 {
            let generation = app
                .session()
                .map_or_else(|| app.host.generation(), |s| s.generation);
            summary["workCounts"] = work_counts_json(
                generation,
                app.cumulative_bridge_work(),
                &run_work,
                app.host.monitor_topology_rebuilds(),
            );
        }
        let sessions: Vec<&Session> = app.host.sessions().map(AsRef::as_ref).collect();
        let redact = self.lock_capable
            && sessions
                .iter()
                .any(|session| session.shell.lock_is_retained());
        let ledger = crate::memory_ledger::MemoryLedger::capture(&app.native, &sessions, redact);
        if let Ok(value) = serde_json::to_value(ledger) {
            summary["memoryLedger"] = value;
        }
        summary
    }
    pub fn check(&mut self) -> Result<(), Fault> {
        if let Some(fault) = self.startup_fault.take() { return Err(fault); }
        if let Some(fault) = self.pipeline.app_mut().fault.take() { return Err(fault); }
        if let Some(error) = self.observers.take_fault() { return Err(error.into()); }
        if self.frames().saturating_sub(self.step_start_frame.get()) > u64::from(self.limits.max_frames_per_step) {
            return Err(Error::new("E_JOB_BUDGET",5,"native frame budget exhausted").with_details(self.readiness()).into());
        }
        if Instant::now() >= self.deadline.get() { return Err(Error::new("E_READINESS_TIMEOUT",5,"step exhausted its real wall-clock deadline").with_details(self.readiness()).into()); }
        Ok(())
    }
    fn window(&self, name: &str) -> Result<&Window, Error> {
        let app = self.pipeline.app();
        let session = app.session().ok_or_else(||Error::new("E_HOST_INVARIANT",9,"no mounted session"))?;
        app.native.windows().iter().find(|window| session.mount_region(window.document_id()).is_some_and(|owned| owned.name == name))
            .ok_or_else(||Error::new("E_SURFACE_NOT_FOUND",4,format!("surface {name:?} is not mounted")))
    }
    fn window_mut(&mut self, name: &str)->Result<&mut Window,Error> {
        let id = self.window(name)?.surface().id();
        self.pipeline.app_mut().native.windows_mut().iter_mut().find(|window|window.surface().id()==id)
            .ok_or_else(||Error::new("E_HOST_INVARIANT",9,"selected native window disappeared"))
    }
    fn by_surface(&self, id: SurfaceId) -> Option<&Window> {
        self.pipeline.app().native.windows().iter().find(|window| window.surface().id() == id)
    }
    fn observer(&self, surface: SurfaceId) -> Result<FrameObserver, Error> {
        self.observers.get(surface).ok_or_else(||Error::new("E_HOST_INVARIANT",9,"selected native window has no renderer observer"))
    }
    fn window_current(&self, window: &Window) -> bool {
        self.observers.get(window.surface().id()).is_some_and(|observer| observer.settled(window, self.pipeline.app().session()).is_some())
    }
    fn frame_current(&self, name: &str) -> bool {
        self.window(name).is_ok_and(|window| self.window_current(window))
    }
    fn runnable(&self) -> bool {
        self.pipeline.platform().has_pending_wakes()
            || self.pipeline.app().session().is_some_and(|session| {
                session.has_deliverable_work() || session.has_inflight_host_ops()
            })
            || self.pipeline.app().native.windows().iter().any(|window| {
                self.pipeline.platform().offscreen(window.surface().id()).is_some_and(|surface|surface.has_pending_redraw())
            })
            || self.pipeline.parked_deadline().is_some_and(|next|next<=self.pipeline.now())
            || self.fixtures.next_deadline_us().is_some_and(|next|next<=self.environment.now_us())
    }
    pub fn readiness(&self) -> Value {
        self.readiness_for(None)
    }
    fn readiness_for(&self, name: Option<&str>) -> Value {
        let app = self.pipeline.app();
        let window = if let Some(name) = name { self.window(name).ok() }
            else if self.pure_shell { app.native.windows().first() }
            else { self.window("main").ok() };
        let owned = window.and_then(|window| app.session()?.mount_region(window.document_id()));
        let resources=window.map(|window|resources::snapshot(window,&[],app.session().map(AsRef::as_ref)));
        let resource=resources.as_ref().and_then(|result|result.as_ref().ok());
        let mut readiness = json!({"appReady":self.pipeline.app().session().is_some(),"currentWorkSettled":!self.runnable(),
            "requiredAssetsReady":resource.map(|value|&value["requiredAssetsReady"]),"nativeAssetReadinessAvailable":true,"frameCurrent":window.is_some_and(|window|self.window_current(window)),
            "resourceRevision":window.map(Window::image_resource_revision),
            "requiredFontsReady":resource.map(|value|&value["requiredFontsReady"]),
            "requiredStyleRevision":window.map(Window::style_revision),
            "validatedStyleRevision":window.and_then(|window|window.completed_frame().map(|frame|frame.style_revision)),
            "pendingStylesheets":window.map(Window::has_pending_stylesheets),
            "nativeAcceptance":app.host.acceptance(),
            "pendingAssets":resource.and_then(|value|value["pendingIds"].as_array()).map(|items|items.len()),
            "timeUs":self.environment.now_us(),"nextFixtureDeadlineUs":self.fixtures.next_deadline_us(),
            "nextNativeDeadlineUs":self.pipeline.parked_deadline().map(|next|next.saturating_duration_since(self.pipeline.platform().clock().origin()).as_micros()),
            "requiredMetadataRevision":owned.map(|owned|owned.bridge.metadata_revision()),
            "requiredStateRevision":window.map(|window|window.dom().revision()),"generation":self.generation()});
        if self.lock_capable { readiness["sessionLock"] = self.session_lock_snapshot(); }
        readiness
    }

    fn session_lock_snapshot(&self) -> Value {
        let snapshot = self.pipeline.platform().session_lock_snapshot();
        json!({"state":snapshot.state.as_str(), "unlockCount":snapshot.unlock_count,
            "coveredOutputs":snapshot.covered_outputs, "fallbackOutputs":snapshot.fallback_outputs})
    }
    fn notify_fixture(&self) {
        let surfaces: Box<[_]> = self.pipeline.app().native.windows().iter().map(|window| window.surface().id()).collect();
        let wake = if surfaces.is_empty() { WakeReason::AppWork } else { WakeReason::ReactiveWork{surfaces} };
        self.pipeline.platform().waker().wake(wake);
    }
    fn wait_asset_barrier(&mut self)->Result<(),Fault> {
        self.check()?;
        loop {
            if self.pipeline.app_mut().native.windows_mut().iter_mut().all(Window::poll_image_barrier) { return Ok(()); }
            self.check().map_err(|mut fault| {
                if fault.error.code=="E_READINESS_TIMEOUT" { fault.error=Error::new("E_ASSET_TIMEOUT",5,"native resource publication exceeded its real deadline"); }
                fault
            })?;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn wait_host_workers(&mut self) -> Result<(), Fault> {
        loop {
            let pending = self.pipeline.app().session().is_some_and(|session| {
                session.has_inflight_host_ops() && !session.has_deliverable_work()
            });
            if !pending || self.pipeline.platform().has_pending_wakes() {
                return Ok(());
            }
            self.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn pump_current(&mut self)->Result<(),Fault> {
        self.wait_asset_barrier()?;
        self.wait_host_workers()?;
        if !self.environment.is_virtual() {
            let now = self.pipeline.now();
            self.pipeline.advance(Instant::now().saturating_duration_since(now));
        }
        if self.fixtures.release_due()? { self.notify_fixture(); }
        self.pump_application()
    }

    fn pump_application(&mut self) -> Result<(), Fault> {
        let sync_shells = self.shell_capable || self.pipeline.app().host.has_shell_surfaces();
        if sync_shells {
            // Wakes may open windows; bind their native configuration and evidence
            // before the harness takes its first redraw at the current clock instant.
            self.pipeline.dispatch_wakes();
            self.check()?;
            self.sync_shell_surfaces()?;
        }
        self.pipeline.pump();
        self.check()?;
        if sync_shells || self.pipeline.app().host.has_shell_surfaces() {
            self.sync_shell_surfaces()?;
        }
        Ok(())
    }
    pub fn settle(&mut self, require_frame: bool) -> Result<Value, Fault> {
        self.settle_surface(require_frame.then_some("main"))
    }
    fn settle_surface(&mut self, name: Option<&str>) -> Result<Value, Fault> {
        for _ in 0..self.limits.max_settle_turns {
            self.pump_current()?;
            if self.observers.device_unavailable() {
                return Err(Error::new("E_DEVICE_LOST",7,"native graphics device became unavailable").into());
            }
            if let Some(name) = name { self.window(name)?; }
            if !self.runnable() && name.is_none_or(|name| self.frame_current(name)) { return Ok(self.readiness_for(name)); }
            if !self.runnable() && self.environment.is_virtual() {
                return Err(Error::new("E_CAPTURE_NOT_READY",5,"a future native deadline requires explicit clock.advance")
                    .with_details(self.readiness_for(name)).into());
            }
            if !self.runnable() { std::thread::sleep(Duration::from_millis(1)); }
        }
        Err(Error::new("E_JOB_BUDGET",5,format!("bounded native pump exhausted current-work turns: {}",self.readiness_for(name))).into())
    }
    pub fn capture(&mut self, id: &str, name: &str, required_time:Option<u64>,allowed_pending:&[String]) -> Result<Value, Fault> {
        self.check()?;
        if let Some(time)=required_time {
            if time!=self.environment.now_us() {
                return Err(Error::new("E_CAPTURE_NOT_READY",5,"requiredFrameTimeUs differs from the current virtual clock")
                    .with_details(self.readiness_for(Some(name))).into());
            }
            let window = self.window(name)?;
            if self.observer(window.surface().id())?.last_time_us()!=Some(time) {
                window.request_frame();
            }
        }
        // An explicit placeholder capture may reuse an already coherent frame before publishing
        // asynchronous arrivals. Whether a worker happened to finish cannot change this decision.
        if allowed_pending.is_empty() || !self.frame_current(name) || self.runnable() { self.settle_surface(Some(name))?; }
        let mut resource=resources::snapshot(self.window(name)?,allowed_pending,self.pipeline.app().session().map(AsRef::as_ref))?;
        for _ in 0..self.limits.max_settle_turns {
            if resource["requiredAssetsReady"]==true { break; }
            self.settle_surface(Some(name))?;
            resource=resources::snapshot(self.window(name)?,allowed_pending,self.pipeline.app().session().map(AsRef::as_ref))?;
        }
        if resource["requiredAssetsReady"]!=true {
            return Err(Error::new("E_ASSET_TIMEOUT",5,"visible resources did not reach current native demand").into());
        }
        let readiness=self.readiness_for(Some(name));
        let window=self.window(name)?;
        let observer=self.observer(window.surface().id())?;
        let settled=observer.settled(window,self.pipeline.app().session())
            .ok_or_else(||Error::new("E_CAPTURE_NOT_READY",5,"no owned validated tree").with_details(readiness.clone()))?;
        if required_time.is_some_and(|time|settled.time_us()!=time) {
            return Err(Error::new("E_CAPTURE_NOT_READY",5,"validation frame timestamp differs from requiredFrameTimeUs").with_details(readiness).into());
        }
        let size = window.surface().size();
        let paths = observer.write_capture(&settled,window,CaptureRequest {
            id,
            dimensions: (size.width.0 as u32,size.height.0 as u32),
            readiness,
            resource,
            allowed_pending,
        })?;
        drop(settled);
        self.check()?;
        if Instant::now()>=self.deadline.get() { return Err(Error::new("E_READINESS_TIMEOUT",5,"capture publication exceeded its step deadline").with_details(self.readiness_for(Some(name))).into()); }
        Ok(paths)
    }
    pub fn graphics(&self) -> Value { self.observers.graphics_metadata() }
    pub fn frames(&self) -> u64 { self.observers.frames() }
    pub fn failure_evidence(&self) -> Result<Value, Error> {
        let Some(id) = self.observers.latest_checkpoint() else { return Ok(json!({"available":false})); };
        let Some(window) = self.by_surface(id) else { return Ok(json!({"available":false})); };
        let name = self.pipeline.app().session().and_then(|session|session.mount_region(window.document_id()));
        let readiness = self.readiness_for(name.as_ref().map(|region|region.name.as_str()));
        self.observer(id)?.publish_failure_evidence(Some(window), readiness, self.window_current(window))
    }
    pub fn finish(mut self) -> (Value, Option<Fault>, Option<RuntimeTelemetry>) {
        self.deadline.set(self.run_deadline.min(Instant::now() + self.teardown_budget));
        self.pipeline.shut_down();
        if self.lock_capable { self.fixtures.record_session_lock(self.session_lock_snapshot()); }
        {
            use sha2::{Digest, Sha256};
            use zgui::platform::{ClipboardData, ClipboardKind};
            let clip = self.pipeline.platform().memory_clipboard();
            let snapshot = clip.snapshot(ClipboardKind::Standard);
            let options = clip.last_write_options(ClipboardKind::Standard);
            if snapshot.is_some() || options.is_some() {
                let record = match snapshot {
                    Some(ClipboardData::Text(text)) => json!({
                        "format": "text",
                        "text": text.as_str(),
                        "excludeFromHistory": options.is_some_and(|o| o.exclude_from_history),
                    }),
                    Some(ClipboardData::Image { media_type, bytes }) => {
                        let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
                        json!({
                            "format": "image",
                            "mediaType": media_type.as_str(),
                            "byteLength": bytes.len(),
                            "sha256": digest,
                            "excludeFromHistory": options.is_some_and(|o| o.exclude_from_history),
                        })
                    }
                    Some(ClipboardData::FileSelection { paths, cut }) => json!({
                        "format": "fileSelection",
                        "paths": paths,
                        "action": if cut { "cut" } else { "copy" },
                        "excludeFromHistory": options.is_some_and(|o| o.exclude_from_history),
                    }),
                    _ => json!({
                        "format": "empty",
                        "excludeFromHistory": options.is_some_and(|o| o.exclude_from_history),
                    }),
                };
                self.fixtures.record_clipboard(record);
            }
        }
        self.fixtures.dispose();
        let report = self.pipeline.app().session().map(|session| session.retire());
        let telemetry = self.pipeline.app().retired_telemetry.get();
        let report = report.as_ref().or(self.pipeline.app().retired.as_ref());
        let counts = report.map(|report| report.counts.clone()).unwrap_or_default();
        let fault = evaluate_retirement(report);
        let clean = counts == ResourceCounts::default() && fault.is_none();
        let teardown = json!({"verified":true,"clean":clean,"resources":counts,"sessionCreated":report.is_some()});
        (teardown,fault,telemetry)
    }
}

fn work_counts_json(
    generation: u64,
    bridge: ui_bridge::WorkCounts,
    frames: &pipeline::FrameWorkSummary,
    monitor_topology_rebuilds: u64,
) -> Value {
    json!({
        "generation": generation,
        "bridgeCalls": bridge.bridge_calls,
        "nodesCreated": bridge.nodes_created,
        "nodesRemoved": bridge.nodes_removed,
        "bridgesEntered": bridge.bridges_entered,
        "docsMutated": bridge.docs_mutated,
        "imageDemandScans": frames.image_demand_scans,
        "imageSecondPassScans": frames.image_second_pass_scans,
        "imageDemandNodesScanned": frames.image_demand_nodes_scanned,
        "imageDecodesKicked": frames.image_decodes_kicked,
        "imageProbesKicked": frames.image_probes_kicked,
        "monitorTopologyRebuilds": monitor_topology_rebuilds,
        "surfacesPresented": frames.surfaces_presented,
    })
}

pub(super) fn evaluate_retirement(report: Option<&SessionRetirement>) -> Option<Fault> {
    let report = report?;
    match &report.failure {
        Some(RetirementFailure::Contract(contract)) => Some(Fault::from(contract.clone())),
        Some(RetirementFailure::Cleanup(diagnostic)) => {
            let mut fault = Fault::application(SessionError::Diagnostic(diagnostic.clone()));
            fault.error = Error::new("E_TEARDOWN", 9, fault.error.message);
            Some(fault)
        }
        None if report.counts != ResourceCounts::default() => {
            Some(Error::new("E_TEARDOWN", 9, "retired session retained resources").into())
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use super::{*, pipeline::MemorySink};
    use crate::{session::{RetirementFailure, SessionRetirement}, test_package::Fixture};

    // Headless `Driver` unit tests spin up real wgpu/Lavapipe pipelines in one process;
    // serialize them to prevent Mesa 24 concurrent-teardown SIGSEGV and 4-vCPU startup starvation.
    static HEADLESS_DRIVER_LOCK: Mutex<()> = Mutex::new(());
    fn lock_headless_driver() -> MutexGuard<'static, ()> {
        HEADLESS_DRIVER_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn functional_profile(overrides: profile::Overrides) -> LoadedProfile {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../preview/profiles/functional.json");
        profile::load(&path, &overrides).unwrap()
    }

    fn deadline_for(p: &LoadedProfile) -> Instant {
        Instant::now() + Duration::from_millis(p.profile.limits.max_run_wall_ms)
    }

    fn make_driver(p: &LoadedProfile, app: &Fixture, sink: &MemorySink) -> Driver {
        Driver::with_sink(p, app.package(), FixtureDefinition::default(), sink.boxed(), deadline_for(p), stylesheet(p)).unwrap()
    }

    #[test]
    fn application_distinguishes_memory_budgets_from_thrown_messages() {
        use js_runtime::{Diagnostic, DiagnosticKind, MemoryFailure};

        let error = Diagnostic::new(DiagnosticKind::Engine, "promise rejection", "allocation denied")
            .with_memory_failure(MemoryFailure::BufferQuotaExceeded);
        let fault = Fault::application(error.into());
        assert_eq!((fault.error.code, fault.error.exit_code), ("E_MEMORY_BUDGET", 5));
        assert_eq!(fault.diagnostic.unwrap()["kind"], "Engine");

        let thrown = Diagnostic::new(DiagnosticKind::Exception, "mount", "out of memory");
        let fault = Fault::application(thrown.into());
        assert_eq!((fault.error.code, fault.error.exit_code), ("E_JS_EXCEPTION", 3));
    }

    #[test]
    fn evaluate_retirement_enforces_teardown_and_precedence() {
        assert!(evaluate_retirement(None).is_none());
        let mk = |counts, failure| SessionRetirement { generation: 1, before: ResourceCounts::default(), counts, failure, telemetry: None };
        assert!(evaluate_retirement(Some(&mk(ResourceCounts::default(), None))).is_none());

        let leaked = evaluate_retirement(Some(&mk(ResourceCounts { shell_surfaces: 1, ..Default::default() }, None))).unwrap();
        assert_eq!((leaked.error.code, leaked.error.exit_code), ("E_TEARDOWN", 9));

        let cleanup = evaluate_retirement(Some(&mk(ResourceCounts::default(), Some(RetirementFailure::Cleanup(js_runtime::Diagnostic {
            stack: Some("app.mjs:4:9".into()), generated_stack: Some("dist/main.js:12:3".into()),
            ..js_runtime::Diagnostic::new(js_runtime::DiagnosticKind::Exception, "cleanup", "boom")
        }))))).unwrap();
        assert_eq!((cleanup.error.code, cleanup.error.exit_code), ("E_TEARDOWN", 9));
        assert_eq!(cleanup.diagnostic.as_ref().and_then(|d| d["mappedStack"].as_str()), Some("app.mjs:4:9"));

        let contract = evaluate_retirement(Some(&mk(ResourceCounts { timers: 1, ..Default::default() }, Some(RetirementFailure::Contract(ContractFailure {
            code: "E_FIXTURE_MISSING_SERVICE", message: "missing".into(),
        }))))).unwrap();
        assert_eq!((contract.error.code, contract.error.exit_code), ("E_FIXTURE_MISSING_SERVICE", 6));
    }

    #[test]
    fn driver_memory_sink_preserves_historical_evidence_enforces_teardown_and_isolates_sequential_runs() {
        let _guard = lock_headless_driver();
        let profile = functional_profile(profile::Overrides::default());

        // 1. Checkpoint E_OUTPUT_LIMIT on frame 2 retains frame 1 historical evidence.
        let updating = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
            const label = __zgui.createTextNode('frame-one'); __zgui.insertNode(root, label, null);
            const t = setTimeout(() => __zgui.replaceText(label, 'frame-two'), 50);
            return () => { clearTimeout(t); __zgui.clearRoot(root); };
        }"#, "");
        let sink1 = MemorySink::new();
        sink1.fail_checkpoint_after(Some(1));
        let mut d1 = make_driver(&profile, &updating, &sink1);
        d1.begin_step(0, None); d1.settle(true).unwrap();
        assert_eq!(sink1.checkpoint_count(), 1);
        d1.begin_step(1, None);
        let err = d1.advance(60).unwrap_err();
        assert_eq!((err.error.code, err.error.exit_code), ("E_OUTPUT_LIMIT", 8));
        assert_eq!(d1.failure_evidence().unwrap()["available"], true);
        assert!(sink1.last_historical().is_some_and(|(tree, _, _)| tree.nodes.iter().any(|n| n.text == "frame-one")));
        let (t1, f1, _) = d1.finish();
        assert!(t1["verified"] == true && f1.is_none());

        // 2. Second Driver on same thread proves RAII Pipeline cleanup + E_TEARDOWN exit 9.
        let bad_cleanup = Fixture::new("export const hostApiVersion = 1; export function mount(root) { __zgui.insertNode(root, __zgui.createTextNode('ok'), null); return () => { throw Error('boom'); }; }", "");
        let mut d2 = make_driver(&profile, &bad_cleanup, &MemorySink::new());
        d2.begin_step(0, None); d2.settle(true).unwrap();
        let (t2, f2, tel2) = d2.finish();
        assert!(t2["verified"] == true && t2["clean"] == false && tel2.is_some());
        let f2 = f2.unwrap();
        assert_eq!((f2.error.code, f2.error.exit_code), ("E_TEARDOWN", 9));
        assert!(f2.diagnostic.as_ref().and_then(|d| d["mappedStack"].as_str()).is_some_and(|s| s.contains("app.mjs")));
    }

    #[test]
    fn runaway_disposer_is_interrupted_during_preview_teardown() {
        let _guard = lock_headless_driver();
        let profile = functional_profile(profile::Overrides::default());
        let app = Fixture::new("export const hostApiVersion = 1; export function mount() { return () => { while (true) {} }; }", "");
        let mut driver = make_driver(&profile, &app, &MemorySink::new());
        driver.check().unwrap();
        let start = Instant::now();
        let (teardown, fault, _) = driver.finish();
        assert!(start.elapsed() < Duration::from_secs(2) && teardown["clean"] == false);
        let fault = fault.unwrap();
        assert_eq!((fault.error.code, fault.error.exit_code), ("E_TEARDOWN", 9));
        let diag = fault.diagnostic.unwrap();
        assert_eq!((diag["phase"].as_str(), diag["kind"].as_str()), (Some("cleanup"), Some("Interrupted")));
    }

    #[test]
    fn recovers_latest_main_checkpoint_after_undeclared_named_window() {
        use super::super::evidence;
        let _guard = lock_headless_driver();
        let profile = functional_profile(profile::Overrides::default());
        let app = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
            const label = __zgui.createTextNode('initial main'); __zgui.insertNode(root, label, null);
            let win;
            setTimeout(() => { win = __zguiShell.openWindow('aux', { title: 'Aux', width: 320, height: 240, transparent: false }, (r, b) => { b.insertNode(r, b.createTextNode('auxiliary'), null); return () => b.clearRoot(r); }, () => {}); }, 50);
            setTimeout(() => { __zguiShell.closeWindow(win); __zgui.replaceText(label, 'updated main'); }, 150);
            return () => __zgui.clearRoot(root);
        }"#, "");
        let package = app.package();
        let root = package.directory.join("preview-output");
        let output = Rc::new(RefCell::new(Output::create(&root, profile.profile.limits.max_output_bytes).unwrap()));
        let mut driver = Driver::new(&profile, package, FixtureDefinition::default(), output.clone(), deadline_for(&profile), stylesheet(&profile), ReloadConfig::default()).unwrap();
        driver.begin_step(0, None); driver.settle(true).unwrap();
        let step_tel = driver.take_step_telemetry();
        let frame_outcomes: Vec<_> = step_tel["frames"].as_array().unwrap().iter()
            .filter_map(|entry| entry["outcome"].as_str()).collect();
        assert!(frame_outcomes.contains(&"presented"), "unexpected telemetry outcomes: {frame_outcomes:?}");
        assert!(frame_outcomes.iter().all(|o| !o.contains("FrameStats")), "verbose debug outcome leaked: {frame_outcomes:?}");
        driver.begin_step(1, None); driver.advance(100).unwrap();
        driver.begin_step(2, None); driver.advance(100).unwrap();
        drop(driver);

        let recovered = evidence::recover(&mut output.borrow_mut()).unwrap();
        let evidence_files: Vec<_> = std::fs::read_dir(root.join("evidence")).unwrap().map(|e| e.unwrap().path()).collect();
        assert!(evidence_files.iter().all(|p| std::fs::read_to_string(p).unwrap().lines().count() == 1),
            "per-frame recovery checkpoints must serialize as compact single-line JSON");
        let read = |p: &std::path::Path| -> Value { serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap() };
        let named_frame = read(&std::fs::read_dir(root.join("evidence")).unwrap().map(|e| e.unwrap().path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains("-checkpoint-") && n.ends_with(".frame.json")))
            .max().unwrap());
        let frame = read(&root.join(recovered["frame"].as_str().unwrap()));
        let tree = read(&root.join(recovered["tree"].as_str().unwrap()));
        assert_eq!((named_frame["surface"].as_str(), frame["surface"].as_str()), (Some("aux"), Some("main")));
        assert!(frame["checkpointSequence"].as_u64().unwrap() > named_frame["checkpointSequence"].as_u64().unwrap());
        assert!(tree["nodes"].as_array().unwrap().iter().any(|n| n["text"] == "updated main"));
    }

    #[test]
    fn finish_includes_peak_and_residual_heap_from_a_replaced_generation() {
        let _guard = lock_headless_driver();
        let profile = functional_profile(profile::Overrides {
            width: Some(64), height: Some(64), max_js_heap_used_bytes: Some(8 * 1024 * 1024), ..profile::Overrides::default()
        });
        let app = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
            setTimeout(() => { globalThis.retained = new Uint8Array(4 * 1024 * 1024); }, 10);
            setTimeout(() => {
                globalThis.retained.buffer.transfer(0);
                globalThis.retained = new Uint8Array(1 * 1024 * 1024);
            }, 20);
            return () => {};
        }"#, "");
        let replacement = Fixture::new("export const hostApiVersion = 1; export function mount() { return () => {}; }", "");
        let mut driver = make_driver(&profile, &app, &MemorySink::new());
        driver.begin_step(1, None); driver.advance(10).unwrap();
        driver.begin_step(2, None); driver.advance(10).unwrap();
        driver.begin_step(3, None);
        assert_eq!(driver.lifecycle_reload(replacement.package().directory.to_str(), super::super::scenario::ReloadExpect::Accepted).unwrap()["generation"], 2);
        let (_, fault, telemetry) = driver.finish();
        assert!(fault.is_none(), "{fault:?}");
        let t = telemetry.unwrap();
        assert!(
            t.js_heap_bytes >= 4 * 1024 * 1024
                && t.js_heap_post_dispose_bytes >= 1024 * 1024
                && t.js_heap_post_dispose_bytes < t.js_heap_bytes,
            "{t:?}"
        );
    }

    #[test]
    fn work_counts_and_memory_ledger_aggregate_steps_and_monitor_rebuilds() {
        let _guard = lock_headless_driver();
        let profile = functional_profile(profile::Overrides {
            width: Some(120),
            height: Some(80),
            ..profile::Overrides::default()
        });
        let app = Fixture::new(
            r#"export const hostApiVersion = 1; export function mount(root) {
                const label = __zgui.createTextNode('initial');
                __zgui.insertNode(root, label, null);
                setTimeout(() => {
                    const tmp = __zgui.createElement('box');
                    __zgui.insertNode(root, tmp, null);
                    __zgui.removeNode(root, tmp);
                    __zgui.replaceText(label, 'mutated');
                }, 40);
                return () => __zgui.clearRoot(root);
            }"#,
            "",
        );
        let mut driver = make_driver(&profile, &app, &MemorySink::new());

        driver.begin_step(0, None);
        driver.settle(true).unwrap();
        let step0 = driver.take_step_telemetry();
        let wc0 = &step0["workCounts"];
        assert_eq!(wc0["generation"].as_u64(), Some(1));
        assert!(wc0["surfacesPresented"]["main"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(wc0["monitorTopologyRebuilds"].as_u64(), Some(0));
        assert!(step0["nativeFrames"]["imageDemandScans"].is_u64());

        // Step 1: timer mutates DOM (creates & removes a node, replaces text).
        driver.begin_step(1, None);
        driver.advance(50).unwrap();
        let step1 = driver.take_step_telemetry();
        let wc1 = &step1["workCounts"];
        assert_eq!(wc1["generation"].as_u64(), Some(1));
        assert!(wc1["bridgeCalls"].as_u64().unwrap_or(0) >= 4);
        assert_eq!(wc1["nodesCreated"].as_u64(), Some(1));
        assert_eq!(wc1["nodesRemoved"].as_u64(), Some(1));
        assert!(wc1["docsMutated"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(wc1["monitorTopologyRebuilds"].as_u64(), Some(0));

        // Step 2: real monitor topology change increments monitorTopologyRebuilds by 1.
        let monitors = vec![Monitor {
            id: "DP-1".into(),
            name: "DP-1".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            logical_width: Some(1920.0),
            logical_height: Some(1080.0),
            scale: 1.0,
            refresh_rate_milli_hz: Some(60_000),
        }];
        driver.begin_step(2, None);
        driver.set_monitors(&monitors).unwrap();
        let step2 = driver.take_step_telemetry();
        assert_eq!(step2["workCounts"]["monitorTopologyRebuilds"].as_u64(), Some(1));

        // Step 3: identical monitor snapshot triggers zero rebuilds.
        driver.begin_step(3, None);
        driver.set_monitors(&monitors).unwrap();
        let step3 = driver.take_step_telemetry();
        assert_eq!(step3["workCounts"]["monitorTopologyRebuilds"].as_u64(), Some(0));

        // Cumulative run_telemetry includes both workCounts and memoryLedger while live.
        let run_tel = driver.run_telemetry();
        assert_eq!(run_tel["workCounts"]["generation"].as_u64(), Some(1));
        assert_eq!(run_tel["workCounts"]["monitorTopologyRebuilds"].as_u64(), Some(1));
        assert!(
            run_tel["workCounts"]["bridgeCalls"].as_u64().unwrap_or(0)
                > wc1["bridgeCalls"].as_u64().unwrap_or(0)
        );
        assert!(run_tel["workCounts"]["surfacesPresented"]["main"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(run_tel["memoryLedger"]["schemaVersion"].as_u64(), Some(1));
        assert!(run_tel["memoryLedger"]["js"]["usedHeapBytes"].as_u64().unwrap_or(0) > 0);
        assert!(
            run_tel["memoryLedger"]["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["surfaceName"] == "main")
        );

        // Step 4: recreating "main" retires generation 1 (running its disposer clearRoot) and
        // mounts generation 2. Both step delta and run-level workCounts must stay cumulative
        // across generations without discarding gen-1 work.
        let before_recreate_calls = run_tel["workCounts"]["bridgeCalls"].as_u64().unwrap();
        let before_recreate_created = run_tel["workCounts"]["nodesCreated"].as_u64().unwrap();
        driver.begin_step(4, None);
        driver.recreate("main").unwrap();
        let step4 = driver.take_step_telemetry();
        let wc4 = &step4["workCounts"];
        assert_eq!(wc4["generation"].as_u64(), Some(2));
        // Gen-1 disposer called clearRoot (1 call) + gen-2 mount created/inserted label (2 calls).
        assert!(
            wc4["bridgeCalls"].as_u64().unwrap_or(0) >= 3,
            "recreate step delta must include gen-1 teardown + gen-2 mount calls: {wc4:?}"
        );
        let after_recreate = driver.run_telemetry();
        assert_eq!(after_recreate["workCounts"]["generation"].as_u64(), Some(2));
        assert_eq!(
            after_recreate["workCounts"]["bridgeCalls"].as_u64(),
            Some(before_recreate_calls + wc4["bridgeCalls"].as_u64().unwrap()),
            "run workCounts must remain cumulative across generation retirement"
        );
        assert_eq!(
            after_recreate["workCounts"]["nodesCreated"].as_u64(),
            Some(before_recreate_created + wc4["nodesCreated"].as_u64().unwrap())
        );

        let (_, fault, _) = driver.finish();
        assert!(fault.is_none(), "{fault:?}");
    }
}
