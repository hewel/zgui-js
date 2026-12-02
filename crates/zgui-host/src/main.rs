mod assets;
mod bounded_fs;
mod build_status;
mod bytecode_cache;
mod control_cli;
mod dev_banner;
mod dev_state;
mod dnd;
#[cfg(test)]
mod editing_tests;
mod environment;
mod extensions;
mod fallback;
mod frame_stream;
mod handoff;
mod headless_runtime;
mod inspector;
mod instance;
mod integration;
mod invocation;
mod lock_recovery;
mod native_snapshot;
#[cfg(test)]
mod native_tests;
mod offscreen_capture;
mod package;
mod preflight;
mod preview;
#[cfg(test)]
mod reload_tests;
mod runtime_capabilities;
mod runtime_paths;
mod schema;
mod session;
mod session_host;
mod shell;
#[cfg(test)]
mod test_package;
mod watcher;
mod work;

use integration::{ExternalWake, IntegrationHarness};
use js_runtime::{JsRuntime, RuntimeLimits};
use package::Package;
use runtime_capabilities::RuntimeBindings;
use session::{SessionModule, SessionPolicy};
use session_host::{
    ImageChoice, RecoveryPolicy, ReloadOutcome, Root, RuntimeSurface, SessionHost, SessionSurface,
    SurfaceOpacity, TurnError,
};
use std::{
    cell::RefCell,
    error::Error,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, mpsc},
    time::Duration,
};
use zgui::{
    platform::{AppHandler, IdlePolicy, PlatformCx, SurfaceEvent, SurfaceId, WakeReason},
    view::DocumentId,
};

enum Completion {
    Update {
        document: DocumentId,
        generation: u64,
    },
    Retry {
        document: DocumentId,
        generation: u64,
    },
    Exit,
}

struct Application {
    native: zgui::runtime::Runtime,
    host: SessionHost,
    control: control_cli::Control,
    instance: Option<instance::Primary>,
    harness: IntegrationHarness,
    sender: mpsc::SyncSender<Completion>,
    inbox: mpsc::Receiver<Completion>,
    exit_after: Option<Duration>,
    exit_armed: bool,
    failure: Rc<RefCell<Option<String>>>,
    external_teardown_fault: Rc<RefCell<Option<String>>>,
    lock_recovery: lock_recovery::LockRecovery,
    watch_path: Option<PathBuf>,
    watcher: Option<watcher::PackageWatcher>,
    overlay_path: Option<PathBuf>,
    overlay_watcher: Option<extensions::watcher::OverlayWatcher>,
    monitors: Vec<shell::Monitor>,
    layer_primary: bool,
    dev_inspector: Option<Rc<inspector::DevInspector>>,
    dev_inspect_path: Option<PathBuf>,
    dev_inspect_server: Option<inspector::DevInspectorServer>,
}
impl Application {
    fn new(
        native: zgui::runtime::Runtime,
        pending: Rc<RefCell<Vec<session_host::MountRegion>>>,
        package: Option<Rc<Package>>,
        bindings: RuntimeBindings,
    ) -> std::io::Result<Self> {
        let (sender, inbox) = mpsc::sync_channel(8);
        let module = package.map_or_else(integration::baseline_module, SessionModule::package);
        let failure = Rc::new(RefCell::new(None));
        let external_teardown_fault = Rc::new(RefCell::new(None));
        let teardown_failure = Rc::clone(&external_teardown_fault);
        let policy = SessionPolicy::live(host_services::Executor::new(2, 64)?)
            .with_runtime_bindings(bindings)
            .with_teardown_reporter(Rc::new(move |counts| {
                teardown_failure.borrow_mut().get_or_insert_with(|| {
                    format!(
                        "E_TEARDOWN: external service resources remained after cleanup: {counts:?}"
                    )
                });
            }));
        let host = SessionHost::new(
            pending,
            module,
            policy,
            RecoveryPolicy::Fallback,
            SurfaceOpacity::Transparent,
        );
        Ok(Self {
            native,
            host,
            harness: IntegrationHarness::new(),
            control: control_cli::Control::default(),
            instance: None,
            sender,
            inbox,
            exit_after: None,
            exit_armed: false,
            failure,
            external_teardown_fault,
            lock_recovery: lock_recovery::LockRecovery::default(),
            watch_path: None,
            watcher: None,
            overlay_path: None,
            overlay_watcher: None,
            monitors: Vec::new(),
            layer_primary: false,
            dev_inspector: None,
            dev_inspect_path: None,
            dev_inspect_server: None,
        })
    }

    fn drain_dev_inspector(&mut self) {
        let Some(inspector) = &self.dev_inspector else {
            return;
        };
        if let Some(session) = self.host.live_sessions().next() {
            inspector.record_checkpoint(
                session.generation,
                session.checkpoint_queue_depth(),
                session.live_telemetry(),
            );
        }
        let Some(server) = &self.dev_inspect_server else {
            return;
        };
        while let Some(req) = server.try_recv() {
            let session = self.host.live_sessions().next().map(AsRef::as_ref);
            let response = match &req.action {
                inspector::InspectAction::Snapshot {
                    include_tree,
                    include_profile,
                } => inspector.capture_snapshot(
                    &self.native,
                    session,
                    *include_tree,
                    *include_profile,
                    req.surface.as_deref(),
                ),
                inspector::InspectAction::Pick { action, token } => inspector.handle_pick_command(
                    &self.native,
                    session,
                    action,
                    req.surface.as_deref(),
                    token.as_deref(),
                ),
            };
            req.reply(&response);
        }
    }

    fn fail(&self, cx: &dyn PlatformCx, error: impl std::fmt::Display) {
        self.record_failure(error);
        cx.request_exit();
    }

    fn record_failure(&self, error: impl std::fmt::Display) {
        eprintln!("zgui-host error: {error}");
        self.failure
            .borrow_mut()
            .get_or_insert_with(|| error.to_string());
    }

    fn retry_sender(
        sender: &mpsc::SyncSender<Completion>,
        cx: &dyn PlatformCx,
    ) -> Rc<dyn Fn(DocumentId, u64)> {
        let sender = sender.clone();
        let waker = cx.waker();
        Rc::new(move |document, generation| {
            match sender.try_send(Completion::Retry {
                document,
                generation,
            }) {
                Ok(()) => waker.wake(WakeReason::AppWork),
                Err(error) => eprintln!("retry-not-queued: {error}"),
            }
        })
    }

    fn external_wake(&self, cx: &dyn PlatformCx) -> ExternalWake {
        let sender = self.sender.clone();
        let waker = cx.waker();
        Arc::new(move |document, generation, surface| {
            if sender
                .send(Completion::Update {
                    document,
                    generation,
                })
                .is_ok()
            {
                waker.wake(WakeReason::ReactiveWork {
                    surfaces: vec![surface].into_boxed_slice(),
                });
            }
        })
    }

    /// After any host operation, the harness cancels registrations owned by
    /// retired generations and arms new baseline/exercise sessions.
    fn reconcile_harness(&mut self, cx: &dyn PlatformCx) {
        let external = self.external_wake(cx);
        self.harness.reconcile(&self.host, &external);
    }

    fn sync_monitors(&mut self, cx: &dyn PlatformCx) {
        let live = shell::Monitor::snapshot(&cx.monitors());
        if self.monitors != live {
            self.monitors = live;
            self.host.set_monitor_snapshot(&self.monitors);
        }
    }

    fn drain_external_teardown_fault(&mut self) -> Option<String> {
        let fault = self.external_teardown_fault.borrow_mut().take()?;
        self.host.note_teardown_fault(fault.clone());
        Some(fault)
    }

    fn check_external_teardown_fault(&mut self, cx: &dyn PlatformCx) -> bool {
        let Some(error) = self.drain_external_teardown_fault() else {
            return false;
        };
        match self
            .lock_recovery
            .on_teardown_fault(cx.session_lock_state(), error)
        {
            lock_recovery::FaultAction::NormalFail(msg) => self.fail(cx, msg),
            lock_recovery::FaultAction::IgnoreUnlocking => {
                eprintln!("teardown fault observed while session unlock is in flight");
            }
            lock_recovery::FaultAction::TerminalPark(msg) => self.enter_lock_park(cx, &msg),
            lock_recovery::FaultAction::TerminalExit(msg) => self.enter_lock_exit(cx, &msg),
            lock_recovery::FaultAction::ScheduleRetry { .. } => {}
        }
        true
    }

    fn enter_lock_park(&mut self, cx: &dyn PlatformCx, reason: &str) {
        eprintln!("session-lock UI fault (compositor lock retained, parked on lock cover): {reason}");
        self.host.hide_lock_ui();
        self.stop_sessions(cx);
        if let Err(error) = self.control.stop() {
            eprintln!("control socket stop error while parked under lock: {error}");
        }
        // Keep `park` absorbing: never let an earlier diagnostic trigger `request_exit()`.
        self.failure.borrow_mut().take();
    }

    fn enter_lock_exit(&mut self, cx: &dyn PlatformCx, reason: &str) {
        eprintln!(
            "session-lock UI fault (fail-closed supervised exit, lock retained by compositor): {reason}"
        );
        self.host.hide_lock_ui();
        self.stop_sessions(cx);
        let _ = self.control.stop();
        self.fail(cx, reason);
    }

    fn handle_owner_fault(
        &mut self,
        cx: &dyn PlatformCx,
        document_hint: Option<DocumentId>,
        error: session::SessionError,
    ) {
        let _ = self.drain_external_teardown_fault();
        let (target, clean_teardown) =
            self.host
                .retire_faulted_owner(&mut self.native, cx, document_hint);
        let extra_teardown = self.drain_external_teardown_fault();
        let clean_teardown = clean_teardown && extra_teardown.is_none();
        let reason = if clean_teardown {
            error.to_string()
        } else {
            self.host
                .teardown_fault_message()
                .map(str::to_owned)
                .or(extra_teardown)
                .unwrap_or_else(|| error.to_string())
        };
        let state = cx.session_lock_state();
        let now = cx.clock().now();
        match self
            .lock_recovery
            .on_fault(state, now, clean_teardown, target, reason)
        {
            lock_recovery::FaultAction::NormalFail(msg) => self.fail(cx, msg),
            lock_recovery::FaultAction::IgnoreUnlocking => {
                eprintln!("session fault ignored while session unlock is in flight: {error}");
            }
            lock_recovery::FaultAction::ScheduleRetry { attempt, .. } => {
                eprintln!(
                    "session-lock UI fault (compositor lock retained; scheduling in-process recovery attempt {attempt}/{}): {error}",
                    lock_recovery::MAX_ATTEMPTS
                );
                self.reconcile_harness(cx);
            }
            lock_recovery::FaultAction::TerminalPark(msg) => self.enter_lock_park(cx, &msg),
            lock_recovery::FaultAction::TerminalExit(msg) => self.enter_lock_exit(cx, &msg),
        }
    }

    fn drive_lock_recovery(&mut self, cx: &dyn PlatformCx) {
        if self.check_external_teardown_fault(cx) {
            return;
        }
        if self.lock_recovery.is_parked() || cx.is_exiting() || self.failure.borrow().is_some() {
            return;
        }
        let state = cx.session_lock_state();
        let now = cx.clock().now();
        match self
            .lock_recovery
            .take_due(state, now, self.host.has_teardown_fault())
        {
            lock_recovery::DueAction::None => {}
            lock_recovery::DueAction::TerminalPark(msg) => self.enter_lock_park(cx, &msg),
            lock_recovery::DueAction::TerminalExit(msg) => self.enter_lock_exit(cx, &msg),
            lock_recovery::DueAction::Rebuild { target, attempt } => {
                let reason = self
                    .lock_recovery
                    .last_reason()
                    .unwrap_or("session fault")
                    .to_owned();
                let retry = Self::retry_sender(&self.sender, cx);
                let outcome = self.host.remount_lock_recovery(
                    &mut self.native,
                    cx,
                    ImageChoice::Live,
                    target,
                    &reason,
                    &retry,
                );
                let extra_teardown = self.drain_external_teardown_fault();
                let document_hint = match target {
                    lock_recovery::RecoveryTarget::Primary(doc) => Some(doc),
                    lock_recovery::RecoveryTarget::PureShell => None,
                };
                match outcome {
                    None => {}
                    Some(ReloadOutcome::Mounted {
                        generation,
                        predecessor_leak: None,
                        ..
                    }) if !self.host.has_teardown_fault() && extra_teardown.is_none() => {
                        eprintln!(
                            "session-lock UI recovered in-process: generation={generation} attempt={attempt}"
                        );
                        self.lock_recovery.note_recovered_commit(cx.clock().now());
                        self.reconcile_harness(cx);
                    }
                    Some(ReloadOutcome::Mounted { .. }) => {
                        let msg = self
                            .host
                            .teardown_fault_message()
                            .map(str::to_owned)
                            .or(extra_teardown)
                            .unwrap_or_else(|| "E_TEARDOWN during lock recovery".to_owned());
                        self.handle_owner_fault(cx, document_hint, msg.into());
                    }
                    Some(ReloadOutcome::Rejected(err) | ReloadOutcome::Fallback(err)) => {
                        self.handle_owner_fault(cx, document_hint, err);
                    }
                }
            }
        }
    }

    fn replace_session(
        &mut self,
        cx: &dyn PlatformCx,
        module: SessionModule,
    ) -> Option<ReloadOutcome> {
        self.sync_monitors(cx);
        let sender = &self.sender;
        let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
        let replacement = match self
            .host
            .replace_current(&mut surface, module, || Self::retry_sender(sender, cx))
        {
            Ok(replacement) => replacement,
            Err(module) => {
                self.host.set_module(module);
                return None;
            }
        };
        if let Some(document) = replacement.document {
            self.reconcile_harness(cx);
            let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
            if let ReloadOutcome::Rejected(error) | ReloadOutcome::Fallback(error) = &replacement.outcome {
                self.host.show_dev_banner(
                    &mut surface,
                    document,
                    "Reload rejected",
                    &error.to_string(),
                );
            }
        }
        Some(replacement.outcome)
    }

    fn attach(&mut self, cx: &dyn PlatformCx) -> Result<(), Box<dyn Error>> {
        {
            let retry = Self::retry_sender(&self.sender, cx);
            let waker = cx.waker();
            let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
            self.host.attach(&mut surface, waker, retry)?;
        }
        self.reconcile_harness(cx);
        if self.watcher.is_none()
            && let Some(path) = &self.watch_path
        {
            let initial = self
                .host
                .module()
                .as_package()
                .ok_or("--watch requires a package")?
                .directory
                .clone();
            let waker = cx.waker();
            self.watcher = Some(watcher::PackageWatcher::start(
                path.clone(),
                initial,
                Arc::new(move || waker.wake(WakeReason::AppWork)),
            )?);
        }
        if self.overlay_watcher.is_none()
            && let Some(path) = &self.overlay_path
        {
            let initial_digest = self.host.initial_overlay_digest();
            let waker = cx.waker();
            self.overlay_watcher = Some(extensions::watcher::OverlayWatcher::start(
                path.clone(),
                initial_digest,
                Arc::new(move || waker.wake(WakeReason::AppWork)),
            )?);
        }
        if !self.exit_armed
            && let Some(after) = self.exit_after
        {
            self.exit_armed = true;
            let sender = self.sender.clone();
            let waker = cx.waker();
            std::thread::spawn(move || {
                std::thread::sleep(after);
                if sender.send(Completion::Exit).is_ok() {
                    waker.wake(WakeReason::AppWork);
                }
            });
        }
        Ok(())
    }

    fn after_native(&mut self, cx: &dyn PlatformCx) {
        self.sync_monitors(cx);
        if self.lock_recovery.is_parked() {
            return;
        }
        if let Some(error) = self.native.failure().take() {
            self.fail(cx, error);
            return;
        }
        self.drive_lock_recovery(cx);
        if self.lock_recovery.is_parked()
            || self.lock_recovery.is_waiting()
            || cx.is_exiting()
            || self.failure.borrow().is_some()
        {
            return;
        }
        if let Err(error) = self.attach(cx) {
            self.fail(cx, error);
            return;
        }
        if let Some(path) = self
            .overlay_watcher
            .as_ref()
            .and_then(extensions::watcher::OverlayWatcher::poll)
        {
            self.host.queue_overlay_update(path);
        }
        let retry = Self::retry_sender(&self.sender, cx);
        match self.host.turn(
            &mut self.native,
            cx,
            ImageChoice::Live,
            &self.monitors,
            &retry,
        ) {
            Ok(()) => {}
            Err(TurnError::Checkpoint(error)) => {
                self.handle_owner_fault(cx, None, error);
                return;
            }
            Err(TurnError::Shell(error)) => self.handle_owner_fault(cx, None, error),
        }
        let _ = self.check_external_teardown_fault(cx);
        // Checkpoint faults can retire a generation; cancel its registrations
        // before the event loop continues.
        self.reconcile_harness(cx);
    }

    fn after_shell(&mut self, cx: &dyn PlatformCx) {
        self.sync_monitors(cx);
        if self.lock_recovery.is_parked()
            || self.lock_recovery.is_waiting()
            || cx.is_exiting()
            || self.failure.borrow().is_some()
        {
            return;
        }
        let retry = Self::retry_sender(&self.sender, cx);
        if let Err(error) = self.host.shell_turn(
            &mut self.native,
            cx,
            ImageChoice::Live,
            &self.monitors,
            &retry,
        ) {
            self.handle_owner_fault(cx, None, error);
        }
        let _ = self.check_external_teardown_fault(cx);
    }

    fn poll_reload(&mut self, cx: &dyn PlatformCx) {
        if let Some(status) = self
            .watcher
            .as_ref()
            .and_then(watcher::PackageWatcher::next_status)
        {
            let document = self.host.region_documents().next();
            if let Some(document) = document {
                let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
                match status {
                    watcher::DevBuildStatus::Failed { title, detail } => {
                        self.host
                            .show_dev_banner(&mut surface, document, &title, &detail);
                    }
                    watcher::DevBuildStatus::Clear => {
                        self.host.clear_dev_banner(&mut surface, document);
                    }
                }
            }
        }
        let Some(publication) = self
            .watcher
            .as_ref()
            .and_then(watcher::PackageWatcher::next)
        else {
            return;
        };
        match publication {
            Ok(package) => {
                let launch_package = self.host.module().as_package();
                let original_instance = launch_package
                    .filter(|p| p.manifest.capabilities.single_instance)
                    .map(|p| p.manifest.id.as_str());
                let next_instance = package
                    .manifest
                    .capabilities
                    .single_instance
                    .then_some(package.manifest.id.as_str());
                if original_instance != next_instance {
                    let outcome = ReloadOutcome::Rejected(
                        "changing single-instance launch policy requires a restart".into(),
                    );
                    let document = self.host.region_documents().next();
                    self.host.record_outcome(
                        &SessionModule::package(Rc::new(package)),
                        document,
                        &outcome,
                    );
                    return;
                }
                let module = SessionModule::package(Rc::new(package));
                if self.layer_primary
                    && !module
                        .as_package()
                        .is_some_and(|package| package.manifest.capabilities.shell_surfaces)
                {
                    let outcome = ReloadOutcome::Rejected(
                        assets::ContractFailure {
                            code: "E_CAPABILITY",
                            message: "--layer-config requires capabilities.shellSurfaces".into(),
                        }
                        .into(),
                    );
                    let document = self.host.region_documents().next();
                    self.host.record_outcome(&module, document, &outcome);
                    return;
                }
                if self.replace_session(cx, module).is_some() {
                    self.after_shell(cx);
                }
            }
            Err(error) => {
                eprintln!("reload-package-rejected: {error}");
                let document = self.host.region_documents().next();
                if let Some(document) = document {
                    let mut surface = RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
                    self.host
                        .show_dev_banner(&mut surface, document, "Package rejected", &error);
                }
            }
        }
    }

    fn reconcile_control(&mut self, cx: &dyn PlatformCx) {
        if self.lock_recovery.is_parked() {
            let _ = self.control.stop();
            return;
        }
        if self.failure.borrow().is_some() {
            self.host.hide_lock_ui();
            self.stop_control(cx);
            cx.request_exit();
            return;
        }
        let app_id = self
            .host
            .live_sessions()
            .find_map(|session| session.control_app_id());
        if let Some(app_id) = app_id {
            let host = &self.host;
            let sessions = || {
                host.live_sessions()
                    .filter(move |session| session.control_app_id() == Some(app_id))
            };
            let result = self.control.reconcile(
                app_id,
                || sessions().map(|session| session.generation),
                || {
                    let waker = cx.waker();
                    move || waker.wake(WakeReason::AppWork)
                },
            );
            match result {
                Ok(false) if sessions().any(|session| session.has_control_handler()) => {
                    self.fail(
                        cx,
                        "control handler requires --control-socket or XDG_RUNTIME_DIR",
                    );
                }
                Err(error) => self.fail(cx, format_args!("control socket: {error}")),
                Ok(_) => {}
            }
        } else {
            self.stop_control(cx);
        }
    }

    fn drain_control(&self, cx: &dyn PlatformCx) {
        if self.lock_recovery.is_parked() {
            return;
        }
        for _ in 0..8 {
            let Some((app_id, generations, request)) = self.control.try_recv() else {
                return;
            };
            let mut handlers = self.host.live_sessions().filter(|session| {
                session.control_app_id() == Some(app_id)
                    && generations.contains(&session.generation)
                    && session.has_control_handler()
            });
            match handlers.next() {
                None => request.reply(Err("no active control handler".into())),
                Some(session) if handlers.any(|other| !Rc::ptr_eq(session, other)) => {
                    request.reply(Err("multiple active control handlers".into()));
                }
                Some(session) => session.offer_control(request),
            }
        }
        cx.waker().wake(WakeReason::AppWork);
    }

    fn stop_control(&mut self, cx: &dyn PlatformCx) {
        if let Err(error) = self.control.stop() {
            self.fail(cx, format_args!("control socket: {error}"));
        }
    }

    fn stop_sessions(&mut self, cx: &dyn PlatformCx) {
        if let Some(inspector) = &self.dev_inspector {
            inspector.clear_overlay();
        }
        self.harness.stop();
        self.host.stop(&mut RuntimeSurface::new(
            &mut self.native,
            cx,
            ImageChoice::Live,
        ));
    }

    pub(crate) fn service_node_captures(
        &mut self,
        cx: &dyn PlatformCx,
        headless: Option<&zgui_platform_headless::Headless>,
    ) -> bool {
        if self.lock_recovery.is_parked() || cx.is_exiting() || self.failure.borrow().is_some() {
            return false;
        }
        self.sync_monitors(cx);
        let produced = self
            .host
            .service_node_captures(&mut self.native, cx, headless);
        if produced {
            self.after_native(cx);
            self.reconcile_control(cx);
            self.drain_dev_inspector();
        }
        produced
    }
}
impl AppHandler for Application {
    fn surfaces_available(&mut self, cx: &dyn PlatformCx) {
        self.native.surfaces_available(cx);
        if let Some(primary) = &self.instance {
            primary.set_waker(cx.waker());
        }
        self.monitors = shell::Monitor::snapshot(&cx.monitors());
        self.host.set_monitor_snapshot(&self.monitors);
        if self.dev_inspect_server.is_none()
            && let Some(path) = self.dev_inspect_path.clone()
        {
            match inspector::DevInspectorServer::start(path, cx.waker()) {
                Ok(server) => self.dev_inspect_server = Some(server),
                Err(error) => eprintln!("dev-inspector-error: {error}"),
            }
        }
        self.after_native(cx);
        self.drain_dev_inspector();
        self.reconcile_control(cx);
    }
    fn surfaces_lost(&mut self, cx: &dyn PlatformCx) {
        self.stop_control(cx);
        self.stop_sessions(cx);
        self.native.surfaces_lost(cx);
        if self.failure.borrow().is_some() {
            cx.request_exit();
        }
    }
    fn surface_event(&mut self, cx: &dyn PlatformCx, surface: SurfaceId, event: SurfaceEvent) {
        self.sync_monitors(cx);
        if self.lock_recovery.is_parked() {
            return;
        }
        if let Some(inspector) = &self.dev_inspector {
            let session = self.host.live_sessions().next().map(AsRef::as_ref);
            let consumed = match &event {
                SurfaceEvent::Key {
                    state,
                    event: key_ev,
                    modifiers,
                    ..
                } => inspector.handle_key_event(&self.native, session, *state, key_ev, *modifiers),
                SurfaceEvent::Pointer {
                    action,
                    event: ptr_ev,
                    ..
                } => {
                    inspector.handle_pointer_event(&self.native, session, surface, *action, ptr_ev)
                }
                _ => false,
            };
            if consumed {
                return;
            }
        }
        if let Err(error) = self
            .host
            .surface_event(&mut self.native, cx, surface, event)
        {
            self.handle_owner_fault(cx, None, error);
            self.reconcile_control(cx);
            return;
        }
        self.after_native(cx);
        self.reconcile_control(cx);
    }
    fn wake(&mut self, cx: &dyn PlatformCx, reason: WakeReason) {
        self.sync_monitors(cx);
        match reason {
            WakeReason::ClipboardRead { serial, result } => {
                if !self.lock_recovery.is_parked()
                    && let Err(result) = self.host.resolve_clipboard_read(serial, result)
                {
                    self.native
                        .wake(cx, WakeReason::ClipboardRead { serial, result });
                }
            }
            WakeReason::ActivationToken { serial, token } => {
                if !self.lock_recovery.is_parked() {
                    self.host.resolve_activation_token(serial, token);
                }
            }
            WakeReason::MonitorsChanged => {
                self.native.wake(cx, WakeReason::MonitorsChanged);
            }
            other => self.native.wake(cx, other),
        }
        if self.lock_recovery.is_parked() {
            return;
        }
        self.after_native(cx);
        if self.lock_recovery.is_parked() || self.lock_recovery.is_waiting() {
            self.reconcile_control(cx);
            return;
        }
        if self.failure.borrow().is_none() {
            self.poll_reload(cx);
        }
        if self.failure.borrow().is_some() {
            self.reconcile_control(cx);
            return;
        }
        for _ in 0..8 {
            let Ok(completion) = self.inbox.try_recv() else {
                break;
            };
            match completion {
                Completion::Exit => cx.request_exit(),
                Completion::Update {
                    document,
                    generation,
                } => {
                    if let Some(session) = self
                        .host
                        .session(document)
                        .filter(|session| session.generation == generation && !session.is_retired())
                        .cloned()
                    {
                        match session.invoke("external") {
                            Ok(()) => RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live)
                                .request_frame(document),
                            Err(error) => {
                                session.record_fault(error);
                                let retry = Self::retry_sender(&self.sender, cx);
                                let checkpoint_err = {
                                    let mut surface = RuntimeSurface::new(
                                        &mut self.native,
                                        cx,
                                        ImageChoice::Live,
                                    );
                                    self.host.checkpoint(&mut surface, retry).err()
                                };
                                if let Some(error) = checkpoint_err {
                                    self.handle_owner_fault(cx, Some(document), error);
                                }
                                self.reconcile_harness(cx);
                            }
                        }
                    }
                }
                Completion::Retry {
                    document,
                    generation,
                } => {
                    let retry = Self::retry_sender(&self.sender, cx);
                    let waker = cx.waker();
                    let outcome = {
                        let mut surface =
                            RuntimeSurface::new(&mut self.native, cx, ImageChoice::Live);
                        self.host
                            .retry(&mut surface, waker, document, generation, retry)
                    };
                    if outcome.is_some() {
                        self.reconcile_harness(cx);
                    }
                }
            }
        }
        // A publication or retry may replace the active generation or revoke
        // its capability. Route only after committing the resulting ownership.
        self.reconcile_control(cx);
        self.drain_control(cx);
        self.drain_dev_inspector();
    }
    fn idle(&mut self, cx: &dyn PlatformCx) -> IdlePolicy {
        let base = self.native.idle(cx);
        let with_overlay = match self.host.next_overlay_deadline() {
            None => base,
            Some(obs_deadline) => match base {
                IdlePolicy::Spin => IdlePolicy::Spin,
                IdlePolicy::Block => IdlePolicy::BlockUntil(obs_deadline),
                IdlePolicy::BlockUntil(other) => IdlePolicy::BlockUntil(other.min(obs_deadline)),
                _ => base,
            },
        };
        self.lock_recovery
            .merge_idle(with_overlay, cx.clock().now())
    }
    fn deadline_reached(&mut self, cx: &dyn PlatformCx) {
        self.sync_monitors(cx);
        self.native.deadline_reached(cx);
        if self.lock_recovery.is_parked() {
            return;
        }
        self.after_native(cx);
        self.reconcile_control(cx);
    }
    fn shutting_down(&mut self, cx: &dyn PlatformCx) {
        if let Some(mut server) = self.dev_inspect_server.take() {
            server.stop();
        }
        self.watcher.take();
        self.overlay_watcher.take();
        if let Err(error) = self.control.close() {
            self.record_failure(format_args!("control socket: {error}"));
        }
        if let Some(primary) = self.instance.take()
            && let Err(error) = primary.close()
        {
            self.record_failure(format_args!("instance socket: {error}"));
        }
        self.stop_sessions(cx);
        self.native.shutting_down(cx);
    }
}

pub(crate) const APPLICATION_STYLESHEET: &str = "@layer zgui.ua, zgui.tokens, zgui.components; @layer zgui.ua { :root { margin: 0; padding: 0; color-scheme: light dark; background-color: var(--zui-color-background, light-dark(#ffffff, #111318)); color: var(--zui-color-foreground, light-dark(#191c20, #e2e2e9)); font-family: var(--zui-type-family-sans, system-ui, sans-serif); font-size: 14px; } }";
pub(crate) const PURE_SHELL_STYLESHEET: &str = "@layer zgui.ua, zgui.tokens, zgui.components; @layer zgui.ua { :root { margin: 0; padding: 0; background: transparent; color: #edf2fa; font-family: system-ui, sans-serif; font-size: 14px; } }";

const USAGE: &str = "\
Usage: zgui-host [OPTIONS] [-- APP_ARGS...]
       zgui-host preview <COMMAND> [OPTIONS]
       zgui-host msg <APP_ID> [ARGS...]
       zgui-host inspect --socket <PATH> [--op snapshot|tree|profile] [--surface <NAME>]
       zgui-host compile-bytecode --input <JS> --output <QJSB> [--module-name <NAME>]
       zgui-host preflight --bundle <DIR>

Options:
  -h, --help                   Show this help message and exit
  -V, --version [--json]       Print zgui-host version and ABI handshake metadata
  --bundle <DIR>               Load a built zgui-js application package directory
  --watch                      Watch --bundle for new generations and hot-reload
  --dev-inspect <PATH>         Enable dev-only read-only inspector/profiler on Unix socket PATH
  --pure-shell                 Start without a primary window (requires shellSurfaces or sessionLock)
  --lock-fault-policy <MODE>   Terminal retained-lock fault policy: park (default) or exit
  --headless                   Run offscreen without a Wayland display
  --scale <FACTOR>             Override initial headless surface scale factor (default 1.0, requires --headless)
  --extensions-overlay <PATH>  Load and watch a verified extensions overlay JSON manifest
  --bytecode-cache-dir <DIR>   Persistent 0600 QuickJS bytecode cache directory (64 MiB LRU)
  --layer-config <FILE>        Mount primary surface as a Wayland layer-shell surface
  --width <PX>                 Override initial primary window width (logical px, default 1024)
  --height <PX>                Override initial primary window height (logical px, default 720)
  --title <TEXT>               Override initial primary window title
  --reduced-motion             Force reduced motion on for this session
  --max-js-heap-bytes <N>      Override QuickJS heap memory limit in bytes (default from resourceProfile)
  --max-js-stack-bytes <N>     Override QuickJS stack size limit in bytes (default from resourceProfile)
  --bind-socket <NAME=PATH>    Bind a declared named Unix socket capability
  --bind-image-prefix <NAME>=<DIR>  Bind a declared image directory prefix (repeatable)
  --control-socket <PATH>      Override control channel Unix socket path
  --exit-after-ms <MS>         Exit cleanly after MS milliseconds
  --exercise                   Run built-in host self-exercise harness
  --smoke-module <PATH>        Run a standalone JS smoke module and exit";

fn host_platform_id() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{}-{arch}", std::env::consts::OS)
}

fn format_version(json_mode: bool) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let platform = host_platform_id();
    if json_mode {
        serde_json::json!({
            "name": "zgui-host",
            "version": version,
            "hostApiVersion": package::HOST_API_VERSION,
            "schemaVersion": package::SCHEMA_VERSION,
            "platform": platform,
            "engine": "QuickJS-NG",
            "engineRevision": "6d46d07d",
            "bytecodeFormat": js_runtime::BYTECODE_FORMAT,
            "quickjsAbi": js_runtime::quickjs_abi_tag(),
            "styleProfile": "lightningcss-v1",
            "preflight": true,
        })
        .to_string()
    } else {
        format!(
            "zgui-host {version} (hostApiVersion={} schemaVersion={} platform={platform})",
            package::HOST_API_VERSION,
            package::SCHEMA_VERSION,
        )
    }
}

fn parse_window_dim(flag: &str, raw: &str) -> Result<f32, Box<dyn Error>> {
    let value: f32 = raw.parse()?;
    if !value.is_finite() || value <= 0.0 || value > 16384.0 {
        return Err(format!("{flag} must be a positive finite number <= 16384").into());
    }
    Ok(value)
}

fn run_compile_bytecode(args: &[String]) -> Result<(), Box<dyn Error>> {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut module_name: Option<String> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--input" => {
                idx += 1;
                let value = args.get(idx).ok_or("--input requires a JS file path")?;
                input = Some(PathBuf::from(value));
            }
            "--output" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or("--output requires a .qjsb output path")?;
                output = Some(PathBuf::from(value));
            }
            "--module-name" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or("--module-name requires a module identifier")?;
                module_name = Some(value.clone());
            }
            "--source-dir" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or("--source-dir requires a directory path")?;
                source_dir = Some(PathBuf::from(value));
            }
            other => {
                return Err(format!("unknown compile-bytecode option: {other}").into());
            }
        }
        idx += 1;
    }
    let input = input.ok_or("compile-bytecode requires --input <JS>")?;
    let output = output.ok_or("compile-bytecode requires --output <QJSB>")?;
    let name = module_name.unwrap_or_else(|| {
        input
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app.mjs")
            .to_owned()
    });
    let source = std::fs::read_to_string(&input)?;
    let bytecode =
        js_runtime::compile_module_bytecode_in_dir(&name, &source, source_dir.as_deref())?;
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = output.with_extension(format!("qjsb.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytecode)?;
    if let Err(err) = std::fs::rename(&tmp, &output) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    // SAFETY: capture and removal run at binary entry, before any worker,
    // renderer or runtime is created. Only this thread can access the environment.
    let token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    unsafe { std::env::remove_var("XDG_ACTIVATION_TOKEN") };
    let token = token.filter(|token| invocation::valid_token(token));
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "msg") {
        return control_cli::command(std::env::args_os().skip(2));
    }
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("preview") => {
            std::process::exit(i32::from(preview::command(std::env::args().skip(2))))
        }
        Some("inspect") => {
            return inspector::run_cli_inspect(&std::env::args().skip(2).collect::<Vec<_>>());
        }
        Some("compile-bytecode") => {
            return run_compile_bytecode(&std::env::args().skip(2).collect::<Vec<_>>());
        }
        Some("preflight") => {
            if let Err(error) = preflight::command(std::env::args_os().skip(2)) {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return Ok(());
        }
        _ => {}
    }
    let mut raw = std::env::args_os().skip(1);
    let mut args = raw.by_ref().take_while(|arg| arg != "--").map(|arg| {
        arg.into_string()
            .map_err(|_| "host options must be valid UTF-8")
    });
    let mut exit_after = None;
    let mut bundle: Option<PathBuf> = None;
    let mut exercise = false;
    let mut watch = false;
    let mut reduced_motion = false;
    let mut max_js_heap_bytes: Option<usize> = None;
    let mut max_js_stack_bytes: Option<usize> = None;
    let mut width_override: Option<f32> = None;
    let mut height_override: Option<f32> = None;
    let mut title_override: Option<String> = None;
    let mut layer_config_path: Option<PathBuf> = None;
    let mut pure_shell = false;
    let mut lock_fault_policy = lock_recovery::LockFaultPolicy::default();
    let mut lock_fault_policy_set = false;
    let mut headless = false;
    let mut scale_override: Option<f64> = None;
    let mut extensions_overlay: Option<PathBuf> = None;
    let mut bytecode_cache_dir: Option<PathBuf> = None;
    let mut control_socket = None;
    let mut dev_inspect_path: Option<PathBuf> = None;
    let mut bindings = RuntimeBindings::default();
    while let Some(arg) = args.next().transpose()? {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                let mut json_mode = false;
                for extra in args {
                    match extra?.as_str() {
                        "--json" => json_mode = true,
                        other => {
                            return Err(format!("unknown argument for --version: {other}").into());
                        }
                    }
                }
                println!("{}", format_version(json_mode));
                return Ok(());
            }
            "--smoke-module" => {
                let path = args
                    .next()
                    .transpose()?
                    .ok_or("--smoke-module requires a path")?;
                let mut engine = JsRuntime::new(RuntimeLimits::default())?;
                let result = engine.run_smoke_module_file(path)?;
                if result != "solid-smoke:ok" {
                    return Err(format!("unexpected smoke result: {result}").into());
                }
                println!("{result}");
                return Ok(());
            }
            "--exit-after-ms" => {
                exit_after = Some(Duration::from_millis(
                    args.next()
                        .transpose()?
                        .ok_or("--exit-after-ms requires milliseconds")?
                        .parse()?,
                ));
            }
            "--bundle" => {
                bundle = Some(
                    args.next()
                        .transpose()?
                        .ok_or("--bundle requires a directory")?
                        .into(),
                );
            }
            "--exercise" => {
                exercise = true;
            }
            "--watch" => {
                watch = true;
            }
            "--pure-shell" => {
                pure_shell = true;
            }
            "--lock-fault-policy" => {
                if lock_fault_policy_set {
                    return Err("--lock-fault-policy can only be specified once".into());
                }
                let raw = args
                    .next()
                    .transpose()?
                    .ok_or("--lock-fault-policy requires \"park\" or \"exit\"")?;
                lock_fault_policy = lock_recovery::LockFaultPolicy::parse(&raw)?;
                lock_fault_policy_set = true;
            }
            "--headless" => {
                headless = true;
            }
            "--scale" => {
                let raw = args
                    .next()
                    .transpose()?
                    .ok_or("--scale requires a scale factor")?;
                let value: f64 = raw.parse()?;
                if !value.is_finite() || value <= 0.0 {
                    return Err("--scale must be a positive finite number".into());
                }
                scale_override = Some(value);
            }
            "--extensions-overlay" => {
                if extensions_overlay.is_some() {
                    return Err("--extensions-overlay can only be specified once".into());
                }
                extensions_overlay = Some(
                    args.next()
                        .transpose()?
                        .ok_or("--extensions-overlay requires a file path")?
                        .into(),
                );
            }
            "--bytecode-cache-dir" => {
                if bytecode_cache_dir.is_some() {
                    return Err("--bytecode-cache-dir can only be specified once".into());
                }
                bytecode_cache_dir = Some(
                    args.next()
                        .transpose()?
                        .ok_or("--bytecode-cache-dir requires a directory path")?
                        .into(),
                );
            }
            "--reduced-motion" => {
                reduced_motion = true;
            }
            "--width" => {
                let raw = args
                    .next()
                    .transpose()?
                    .ok_or("--width requires logical pixels")?;
                width_override = Some(parse_window_dim("--width", &raw)?);
            }
            "--height" => {
                let raw = args
                    .next()
                    .transpose()?
                    .ok_or("--height requires logical pixels")?;
                height_override = Some(parse_window_dim("--height", &raw)?);
            }
            "--title" => {
                let title = args
                    .next()
                    .transpose()?
                    .ok_or("--title requires a window title")?;
                if title.trim().is_empty() || title.chars().any(char::is_control) {
                    return Err(
                        "--title must be a non-empty string without control characters".into(),
                    );
                }
                title_override = Some(title);
            }
            "--max-js-heap-bytes" => {
                let bytes: usize = args
                    .next()
                    .transpose()?
                    .ok_or("--max-js-heap-bytes requires a byte count")?
                    .parse()?;
                if bytes == 0 {
                    return Err("--max-js-heap-bytes must be positive".into());
                }
                max_js_heap_bytes = Some(bytes);
            }
            "--max-js-stack-bytes" => {
                let bytes: usize = args
                    .next()
                    .transpose()?
                    .ok_or("--max-js-stack-bytes requires a byte count")?
                    .parse()?;
                if bytes == 0 {
                    return Err("--max-js-stack-bytes must be positive".into());
                }
                max_js_stack_bytes = Some(bytes);
            }
            "--bind-socket" => {
                let binding = args
                    .next()
                    .transpose()?
                    .ok_or("--bind-socket requires name=path")?;
                runtime_capabilities::add_socket_binding(&mut bindings.sockets, &binding)?;
            }
            "--bind-image-prefix" => {
                let binding = args
                    .next()
                    .transpose()?
                    .ok_or("--bind-image-prefix requires name=dir")?;
                runtime_capabilities::add_image_prefix_binding(
                    &mut bindings.image_prefixes,
                    &binding,
                )?;
            }
            "--control-socket" => {
                if control_socket.is_some() {
                    return Err("--control-socket can only be specified once".into());
                }
                control_socket = Some(
                    args.next()
                        .transpose()?
                        .ok_or("--control-socket requires a path")?
                        .into(),
                );
            }
            "--dev-inspect" => {
                if dev_inspect_path.is_some() {
                    return Err("--dev-inspect can only be specified once".into());
                }
                dev_inspect_path = Some(
                    args.next()
                        .transpose()?
                        .ok_or("--dev-inspect requires a socket path")?
                        .into(),
                );
            }
            "--layer-config" => {
                let path: PathBuf = args
                    .next()
                    .transpose()?
                    .ok_or("--layer-config requires a JSON file")?
                    .into();
                layer_config_path = Some(path);
            }
            _ => return Err(format!("unknown argument: {arg} (run with --help for usage)").into()),
        }
    }
    let mut activation = invocation::Activation {
        info: invocation::ActivationInfo::launch(raw)?,
        token,
    };
    if watch && bundle.is_none() {
        return Err("--watch requires --bundle".into());
    }
    if extensions_overlay.is_some() && bundle.is_none() {
        return Err("--extensions-overlay requires --bundle".into());
    }
    if headless && layer_config_path.is_some() {
        return Err("--headless cannot be combined with --layer-config".into());
    }
    if scale_override.is_some() && !headless {
        return Err("--scale requires --headless".into());
    }
    if layer_config_path.is_some() && bundle.is_none() {
        return Err("--layer-config requires --bundle".into());
    }
    let layer_config = layer_config_path
        .as_deref()
        .map(shell::LayerConfig::load)
        .transpose()?;
    let headless_scale = scale_override.unwrap_or(1.0);
    let package = bundle
        .as_deref()
        .map(Package::load)
        .transpose()?
        .map(Rc::new);
    if pure_shell && (exercise || layer_config.is_some()) {
        return Err("--pure-shell cannot be combined with --exercise or --layer-config".into());
    }
    let capabilities = package
        .as_ref()
        .map(|package| &package.manifest.capabilities);
    if capabilities.is_some_and(|capabilities| capabilities.system_files.read) {
        activation.info.resolve_operands();
    }
    if layer_config.is_some()
        && !capabilities.is_some_and(|capabilities| capabilities.shell_surfaces)
    {
        return Err("E_CAPABILITY: --layer-config requires capabilities.shellSurfaces".into());
    }
    if pure_shell
        && !capabilities
            .is_some_and(|capabilities| capabilities.shell_surfaces || capabilities.session_lock)
    {
        return Err("E_CAPABILITY: --pure-shell requires capabilities.shellSurfaces or capabilities.sessionLock".into());
    }
    let instance = if let Some(package) = package
        .as_ref()
        .filter(|package| package.manifest.capabilities.single_instance)
    {
        let primary = instance::coordinate(&package.manifest.id, &activation)
            .map_err(|error| format!("instance socket for {}: {error}", package.manifest.id))?;
        let Some(primary) = primary else {
            return Ok(());
        };
        Some(primary)
    } else {
        None
    };
    let pending = Rc::new(RefCell::new(Vec::new()));
    let roots = pending.clone();
    let app_id = package
        .as_ref()
        .map_or("dev.zgui.js", |pkg| pkg.manifest.id.as_str());
    let namespace = layer_config
        .as_ref()
        .map_or(app_id, |config| config.namespace.as_str());
    let stylesheet = if pure_shell
        || layer_config
            .as_ref()
            .is_some_and(shell::LayerConfig::is_transparent)
    {
        PURE_SHELL_STYLESHEET
    } else {
        APPLICATION_STYLESHEET
    };
    let manifest_window = package
        .as_ref()
        .and_then(|pkg| pkg.manifest.window.as_ref());
    let default_title = package
        .as_ref()
        .map_or("zgui-js integration baseline", |pkg| {
            pkg.manifest.id.as_str()
        });
    let title = title_override
        .as_deref()
        .or_else(|| manifest_window.and_then(|win| win.title.as_deref()))
        .unwrap_or(default_title);
    let width = width_override
        .or_else(|| {
            manifest_window
                .and_then(|win| win.width)
                .map(|px| px as f32)
        })
        .unwrap_or(1024.0);
    let height = height_override
        .or_else(|| {
            manifest_window
                .and_then(|win| win.height)
                .map(|px| px as f32)
        })
        .unwrap_or(720.0);
    let mut app = zgui::app()
        .with_title(title)
        .with_application_id(namespace)
        .with_size(width, height)
        .with_stylesheet(stylesheet);
    if let Some(win) = manifest_window {
        if win.min_width.is_some() || win.min_height.is_some() {
            app = app.with_min_size(
                win.min_width.unwrap_or(0) as f32,
                win.min_height.unwrap_or(0) as f32,
            );
        }
        if let Some(resizable) = win.resizable {
            app = app.with_resizable(resizable);
        }
    }
    let dev_inspector = dev_inspect_path
        .as_ref()
        .map(|_| inspector::DevInspector::new());
    if let Some(insp) = &dev_inspector {
        app = app.with_probe(insp.probe());
    } else if headless {
        app = app.with_probe(offscreen_capture::coherence_probe());
    }
    if pure_shell {
        app = app
            .without_primary_window()
            .with_exit_policy(zgui::runtime::ExitPolicy::Explicit);
    }
    let capture_registry = if headless {
        let registry = offscreen_capture::CaptureRegistry::new();
        let factory_reg = registry.clone();
        app = app.with_renderer(offscreen_capture::renderer_factory(move |surface| {
            factory_reg.register(surface)
        }));
        Some(registry)
    } else {
        None
    };
    let mut native = app
        .into_handler(move || Root(roots.clone()))?
        .into_runtime();
    if reduced_motion {
        native.set_reduced_motion(Some(true));
    }
    let fonts = pure_shell.then(|| {
        native
            .scope()
            .with(zgui::reactive::use_context::<zgui::app::Fonts>)
            .expect("the native application provides a font collection")
    });
    let native_failure = native.failure();
    let mut application = Application::new(native, pending, package, bindings)?;
    application.lock_recovery = lock_recovery::LockRecovery::new(lock_fault_policy);
    application.host.set_capture_registry(capture_registry);
    application
        .host
        .set_launch(activation, instance.as_ref().map(instance::Primary::inbox));
    application.control.recover_default_stale = instance.is_some();
    application.instance = instance;
    application.layer_primary = layer_config.is_some();
    application.dev_inspector = dev_inspector;
    application.dev_inspect_path = dev_inspect_path;
    if let Some(fonts) = fonts {
        application.host.set_pure_shell(fonts);
    }
    if reduced_motion {
        application.host.set_reduced_motion(true);
    }
    if let Some(bytes) = max_js_heap_bytes {
        application.host.set_memory_limit_bytes(bytes);
    }
    if let Some(bytes) = max_js_stack_bytes {
        application.host.set_stack_limit_bytes(bytes);
    }
    if watch {
        application.host.set_dev_state(true);
        if !pure_shell {
            application.host.set_dev_banner_enabled(true);
        }
    }
    if let Some(dir) = bytecode_cache_dir {
        let cache =
            bytecode_cache::BytecodeCache::open(&dir, bytecode_cache::DEFAULT_MAX_CACHE_BYTES)?;
        application.host.set_bytecode_cache(Rc::new(cache));
    }
    if let Some(overlay_path) = &extensions_overlay {
        application.host.configure_initial_overlay(overlay_path);
        application.overlay_path = Some(overlay_path.clone());
    }
    application.exit_after = exit_after;
    application.harness.exercise = exercise;
    application.watch_path = watch.then_some(bundle).flatten();
    application.control.override_path = control_socket;
    let failure = application.failure.clone();
    let platform_label = if headless {
        "headless".to_owned()
    } else {
        std::env::var("ZGUI_PLATFORM").unwrap_or_else(|_| "desktop-auto".into())
    };
    eprintln!(
        "zgui=b985e192 rquickjs=73fcd606 QuickJS-NG=6d46d07d fontique=patched platform-selection={platform_label}",
    );
    let result = if headless {
        zgui_profile::latency::start_epoch();
        let result = headless_runtime::run(application, headless_scale, pure_shell);
        zgui_profile::latency::flush();
        result
    } else {
        let handler: Box<dyn AppHandler> = match layer_config {
            Some(config) => Box::new(shell::LayerHost::new(application, config)),
            None => Box::new(application),
        };
        zgui::app::desktop()(handler).map_err(|error| Box::new(error) as Box<dyn Error>)
    };
    zgui::reactive::shutdown();
    if let Some(error) = failure.borrow_mut().take() {
        return Err(error.into());
    }
    result?;
    if let Some(error) = native_failure.take() {
        return Err(error.into());
    }
    eprintln!("zgui-host: clean shutdown");
    Ok(())
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn version_output_exposes_abi_handshake_fields() {
        let text = format_version(false);
        assert!(text.starts_with("zgui-host "));
        assert!(text.contains("hostApiVersion=1"));
        assert!(text.contains("schemaVersion=2"));

        let parsed: serde_json::Value =
            serde_json::from_str(&format_version(true)).expect("valid JSON");
        assert_eq!(parsed["name"], "zgui-host");
        assert_eq!(parsed["hostApiVersion"], 1);
        assert_eq!(parsed["schemaVersion"], 2);
        assert_eq!(parsed["styleProfile"], "lightningcss-v1");
        assert_eq!(parsed["preflight"], true);
        assert!(parsed["platform"].as_str().is_some_and(|p| p.contains('-')));
    }
}

#[cfg(test)]
mod lock_recovery_tests {
    use super::*;
    use crate::{
        lock_recovery::LockFaultPolicy,
        package::Capabilities,
        test_package::Fixture,
    };
    use zgui::{
        geom::{DevicePx, Point, Size},
        platform::{CloseReason, MonitorInfo, PlatformCapabilities},
    };
    use zgui_platform_headless::Headless;

    fn monitor(name: &str, width: f32, height: f32) -> MonitorInfo {
        MonitorInfo::new(
            Point::new(DevicePx(0.0), DevicePx(0.0)),
            Size::new(DevicePx(width), DevicePx(height)),
            1.0,
        )
        .with_name(name)
    }

    fn pure_shell_app(
        source: &str,
        policy: LockFaultPolicy,
        monitors: Vec<MonitorInfo>,
    ) -> (Fixture, Application, Headless) {
        let fixture = Fixture::new(source, "").with_capabilities(Capabilities {
            session_lock: true,
            shell_surfaces: true,
            ..Default::default()
        });
        let pending = Rc::new(RefCell::new(Vec::new()));
        let native = zgui::runtime::App::new()
            .without_primary_window()
            .with_exit_policy(zgui::runtime::ExitPolicy::Explicit)
            .with_renderer(Box::new(|_, target| {
                let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
                zgui::render::Renderer::configure(&mut renderer, target);
                Ok(Box::new(renderer))
            }))
            .into_handler(|_| panic!("pure shell test has no primary document"))
            .expect("create runtime");
        let mut app = Application::new(
            native,
            pending,
            Some(fixture.package()),
            RuntimeBindings::default(),
        )
        .expect("create application");
        app.host.set_pure_shell(zgui::app::Fonts::shipped_only());
        app.lock_recovery = lock_recovery::LockRecovery::new(policy);

        let mut caps = PlatformCapabilities::none();
        caps.session_lock = true;
        caps.layer_surfaces = true;
        let cx = Headless::new()
            .with_capabilities(caps)
            .with_monitors(monitors);
        (fixture, app, cx)
    }

    #[test]
    fn deadline_before_monitors_changed_preserves_locked_session_and_reclaims_replugged_outputs() {
        const APP_JS: &str = r#"
            export const hostApiVersion = 1;
            let lock;
            export function mount() {
                lock = __zguiShell.requestSessionLock(() => {});
                __zguiShell.openLock('lock-dp1', 'DP-1', () => () => {});
                __zguiShell.openLock('lock-dp2', 'DP-2', () => () => {});
                __zguiShell.openLayer('bar-dp2', { monitor: 'DP-2', width: 200, height: 32 }, () => () => {});
                return () => lock.unsubscribe();
            }
        "#;
        let dp1 = monitor("DP-1", 1920.0, 1080.0);
        let dp2 = monitor("DP-2", 2560.0, 1440.0);
        let (_fixture, mut app, cx) = pure_shell_app(
            APP_JS,
            LockFaultPolicy::Park,
            vec![dp1.clone(), dp2.clone()],
        );

        app.surfaces_available(&cx);
        app.wake(&cx, WakeReason::SessionLocked);
        let initial_gen = app
            .host
            .live_sessions()
            .next()
            .expect("live shell session")
            .generation;
        let claimed_names = |app: &Application, cx: &Headless| -> Vec<String> {
            let mut names: Vec<_> = app
                .host
                .live_sessions()
                .next()
                .map(|session| {
                    session
                        .mount_regions()
                        .into_iter()
                        .filter(|(_, region)| {
                            region.is_lock_surface() && cx.surface(region.surface).is_some()
                        })
                        .map(|(name, _)| name)
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        };

        let initial_snap = cx.session_lock_snapshot();
        assert_eq!(initial_snap.covered_outputs, ["DP-1", "DP-2"]);
        assert_eq!(claimed_names(&app, &cx), ["lock-dp1", "lock-dp2"]);
        assert!(
            app.host
                .live_sessions()
                .next()
                .unwrap()
                .mount_regions()
                .iter()
                .any(|(name, _)| name == "bar-dp2"),
            "initial layer on DP-2 should be mounted"
        );

        // Simulate DP-2 disconnecting followed by deadline_reached BEFORE WakeReason::MonitorsChanged.
        cx.set_monitors(vec![dp1.clone()]);
        app.deadline_reached(&cx);

        let session = app
            .host
            .live_sessions()
            .next()
            .expect("session must stay alive across DP-2 disconnect before MonitorsChanged");
        assert_eq!(session.generation, initial_gen);
        assert!(!app.lock_recovery.is_parked());
        assert!(!app.lock_recovery.is_waiting());
        assert!(!cx.is_exiting());
        assert!(app.failure.borrow().is_none());
        let lock_snap = cx.session_lock_snapshot();
        assert_eq!(lock_snap.unlock_count, 0);
        assert_eq!(lock_snap.covered_outputs, ["DP-1"]);
        assert_eq!(claimed_names(&app, &cx), ["lock-dp1"]);

        // Simulate all outputs disappearing temporarily, then both replugging.
        cx.set_monitors(vec![]);
        app.deadline_reached(&cx);
        assert_eq!(
            app.host.live_sessions().next().expect("still alive with 0 outputs").generation,
            initial_gen
        );
        assert!(claimed_names(&app, &cx).is_empty());

        cx.set_monitors(vec![dp1, dp2]);
        app.wake(&cx, WakeReason::MonitorsChanged);
        let recovered_session = app
            .host
            .live_sessions()
            .next()
            .expect("session still live after replug");
        assert_eq!(recovered_session.generation, initial_gen);
        let replug_snap = cx.session_lock_snapshot();
        assert_eq!(replug_snap.covered_outputs, ["DP-1", "DP-2"]);
        assert_eq!(claimed_names(&app, &cx), ["lock-dp1", "lock-dp2"]);
        assert_eq!(replug_snap.unlock_count, 0);
        assert!(
            recovered_session
                .mount_regions()
                .iter()
                .any(|(name, _)| name == "bar-dp2"),
            "static layer declaration with no monitor subscriber must auto-reopen on DP-2 return"
        );
    }

    #[test]
    fn output_gone_same_name_replug_reopens_layer_and_popup_while_desktop_dismiss_stays_dismissed() {
        const APP_JS: &str = r#"
            export const hostApiVersion = 1;
            export function mount() {
                __zguiShell.openLayer('bar', { monitor: 'DP-2', width: 200, height: 32 }, () => () => {});
                __zguiShell.openPopup('menu', {
                    parent: 'bar',
                    width: 120,
                    height: 60,
                    anchorRect: { x: 0, y: 0, width: 40, height: 32 },
                    offset: { x: 0, y: 4 },
                    anchor: 'bottom-left',
                    gravity: 'bottom-right',
                    grab: false,
                    slide: true,
                    flip: true,
                    resize: false,
                    reactive: false,
                }, () => () => {}, () => {});
                return () => {};
            }
        "#;
        let dp2 = monitor("DP-2", 1920.0, 1080.0);
        let (_fixture, mut app, cx) =
            pure_shell_app(APP_JS, LockFaultPolicy::Park, vec![dp2]);

        app.surfaces_available(&cx);
        let session = app.host.live_sessions().next().expect("live session").clone();
        let initial_gen = session.generation;
        let old_bar_surface = session
            .mount_regions()
            .into_iter()
            .find(|(name, _)| name == "bar")
            .expect("bar mounted")
            .1
            .surface;
        assert!(
            session.mount_regions().iter().any(|(name, _)| name == "menu"),
            "child popup mounted"
        );

        // DP-2 is already present in live monitors (same-name replug) when Closed(OutputGone) arrives.
        app.surface_event(
            &cx,
            old_bar_surface,
            SurfaceEvent::Closed(CloseReason::OutputGone),
        );
        let session_after = app
            .host
            .live_sessions()
            .next()
            .expect("session stays alive on OutputGone")
            .clone();
        assert_eq!(session_after.generation, initial_gen);
        let new_bar_surface = session_after
            .mount_regions()
            .into_iter()
            .find(|(name, _)| name == "bar")
            .expect("bar must reopen instead of being marked dismissed")
            .1
            .surface;
        assert_ne!(new_bar_surface, old_bar_surface);
        assert!(
            session_after
                .mount_regions()
                .iter()
                .any(|(name, _)| name == "menu"),
            "child popup must reopen when parent layer returns after native OutputGone"
        );

        // Genuine desktop dismissal on a live output must stay dismissed.
        app.surface_event(
            &cx,
            new_bar_surface,
            SurfaceEvent::Closed(CloseReason::Desktop),
        );
        assert!(
            !session_after
                .mount_regions()
                .iter()
                .any(|(name, _)| name == "bar"),
            "desktop dismissal must keep layer dismissed"
        );
    }

    #[test]
    fn retained_lock_recovery_respects_backoff_budget_park_exit_and_teardown_abort() {
        const FAULTING_LOCK_JS: &str = r#"
            export const hostApiVersion = 1;
            let lock;
            export function mount() {
                lock = __zguiShell.requestSessionLock(() => {});
                __zguiShell.openLock('locker', 'A', () => () => {});
                return () => lock.unsubscribe();
            }
            export function triggerFault() {
                throw Error('simulated runtime lock UI fault');
            }
        "#;

        // 1. Continuous faults exhaust 3 bounded retries (250ms, 1s, 2s) and enter absorbing Park.
        {
            let (_fixture, mut app, cx) = pure_shell_app(
                FAULTING_LOCK_JS,
                LockFaultPolicy::Park,
                vec![monitor("A", 800.0, 600.0)],
            );
            app.surfaces_available(&cx);
            app.wake(&cx, WakeReason::SessionLocked);
            let has_lock_claim = |app: &Application, cx: &Headless| {
                app.host.live_sessions().next().is_some_and(|session| {
                    session.mount_regions().iter().any(|(name, region)| {
                        name == "locker"
                            && region.is_lock_surface()
                            && cx.surface(region.surface).is_some()
                    })
                })
            };
            let snap = cx.session_lock_snapshot();
            assert_eq!(snap.covered_outputs, ["A"]);
            assert!(has_lock_claim(&app, &cx));

            for (attempt, delay) in [
                (1u8, Duration::from_millis(250)),
                (2u8, Duration::from_secs(1)),
                (3u8, Duration::from_secs(2)),
            ] {
                let session = app.host.live_sessions().next().expect("active session").clone();
                let err = session.invoke("triggerFault").unwrap_err();
                session.record_fault(err);
                app.after_native(&cx);
                assert!(app.host.live_sessions().next().is_none(), "faulted generation retired");
                assert!(app.lock_recovery.is_waiting());
                assert_eq!(app.lock_recovery.attempts_in_burst(), attempt);
                assert!(!app.lock_recovery.is_parked());
                assert!(matches!(app.idle(&cx), IdlePolicy::BlockUntil(_)));
                assert_eq!(cx.session_lock_snapshot().unlock_count, 0);

                // Before backoff deadline, no rebuild happens.
                cx.virtual_clock().advance(delay - Duration::from_millis(1));
                app.deadline_reached(&cx);
                assert!(app.host.live_sessions().next().is_none());

                // At deadline, fresh generation mounts and reclaims lock UI.
                cx.virtual_clock().advance(Duration::from_millis(1));
                app.deadline_reached(&cx);
                let recovered = app
                    .host
                    .live_sessions()
                    .next()
                    .expect("recovered generation must mount on due edge");
                assert_eq!(recovered.generation, u64::from(attempt) + 1);
                let rec_snap = cx.session_lock_snapshot();
                assert_eq!(rec_snap.covered_outputs, ["A"]);
                assert!(has_lock_claim(&app, &cx));
                assert_eq!(rec_snap.unlock_count, 0);
            }

            // 4th fault exhausts budget -> absorbing Park (no exit, no unlock).
            let session = app.host.live_sessions().next().expect("active session").clone();
            let err = session.invoke("triggerFault").unwrap_err();
            session.record_fault(err);
            app.after_native(&cx);
            assert!(app.lock_recovery.is_parked());
            assert!(!cx.is_exiting());
            assert!(app.failure.borrow().is_none());
            assert!(app.host.live_sessions().next().is_none());
            assert_eq!(cx.session_lock_snapshot().unlock_count, 0);
            assert_eq!(cx.session_lock_snapshot().fallback_outputs, ["A"]);

            // Subsequent ticks/wakes never escape Park.
            cx.virtual_clock().advance(Duration::from_secs(60));
            app.deadline_reached(&cx);
            app.wake(&cx, WakeReason::AppWork);
            assert!(app.lock_recovery.is_parked());
            assert!(app.host.live_sessions().next().is_none());
            assert!(!cx.is_exiting());
        }

        // 2. Under LockFaultPolicy::Exit, budget exhaustion requests clean exit without unlock.
        {
            let (_fixture, mut app, cx) = pure_shell_app(
                FAULTING_LOCK_JS,
                LockFaultPolicy::Exit,
                vec![monitor("A", 800.0, 600.0)],
            );
            app.surfaces_available(&cx);
            app.wake(&cx, WakeReason::SessionLocked);
            for delay in [
                Duration::from_millis(250),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ] {
                let session = app.host.live_sessions().next().expect("active session").clone();
                let err = session.invoke("triggerFault").unwrap_err();
                session.record_fault(err);
                app.after_native(&cx);
                cx.virtual_clock().advance(delay);
                app.deadline_reached(&cx);
            }
            let session = app.host.live_sessions().next().expect("active session").clone();
            let err = session.invoke("triggerFault").unwrap_err();
            session.record_fault(err);
            app.after_native(&cx);
            assert!(cx.is_exiting(), "exit policy must request clean exit");
            assert!(app.failure.borrow().is_some(), "exit policy must record nonzero failure");
            assert_eq!(cx.session_lock_snapshot().unlock_count, 0);
        }

        // 3. A teardown fault during retirement aborts in-process recovery immediately with 0 retries.
        const DIRTY_TEARDOWN_LOCK_JS: &str = r#"
            export const hostApiVersion = 1;
            let lock;
            export function mount() {
                lock = __zguiShell.requestSessionLock(() => {});
                __zguiShell.openLock('locker', 'A', () => () => {
                    throw Error('child disposer teardown fault');
                });
                return () => {
                    lock.unsubscribe();
                    throw Error('root disposer teardown fault');
                };
            }
            export function triggerFault() {
                throw Error('runtime fault');
            }
        "#;
        for (policy, expect_exit) in [
            (LockFaultPolicy::Park, false),
            (LockFaultPolicy::Exit, true),
        ] {
            let (_fixture, mut app, cx) = pure_shell_app(
                DIRTY_TEARDOWN_LOCK_JS,
                policy,
                vec![monitor("A", 800.0, 600.0)],
            );
            app.surfaces_available(&cx);
            app.wake(&cx, WakeReason::SessionLocked);
            let session = app.host.live_sessions().next().expect("active session").clone();
            let err = session.invoke("triggerFault").unwrap_err();
            session.record_fault(err);
            app.after_native(&cx);
            assert_eq!(app.lock_recovery.attempts_in_burst(), 0);
            assert!(!app.lock_recovery.is_waiting());
            assert_eq!(cx.is_exiting(), expect_exit);
            assert_eq!(app.lock_recovery.is_parked(), !expect_exit);
            assert_eq!(cx.session_lock_snapshot().unlock_count, 0);
        }
    }

    #[test]
    fn lock_fault_policy_cli_parser_validates_values() {
        assert_eq!(LockFaultPolicy::parse("park"), Ok(LockFaultPolicy::Park));
        assert_eq!(LockFaultPolicy::parse("exit"), Ok(LockFaultPolicy::Exit));
        assert!(LockFaultPolicy::parse("reboot").is_err());
    }
}
