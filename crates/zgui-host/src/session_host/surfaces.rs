//! Realize one generation's shell requests outside JavaScript and native window frames.
use std::collections::{BTreeMap, BTreeSet};

use zgui::{app::Fonts, geom::{Css, CssPx, Size}, platform::{InputRegion, MonitorTarget, PlatformCx, SessionLockState, SurfaceAttributes, SurfaceId, SurfaceRole}, runtime::{Runtime, WindowContent, WindowSpec, WindowToken}, view::View};

use super::{CurrentReplacement, ImageChoice, MountRegion, PredecessorLeak, ReloadOutcome, Root, RuntimeSurface, SessionHost, SessionSurface, SurfaceOpacity};
use super::overlay::OverlayRecovery;
use crate::{session::{ResourceCounts, Result, Session, SessionError, SessionModule, SessionRetirement}, shell::{LayerSpec, LockCommand, LockSpec, Monitor}};
use std::{cell::RefCell, rc::Rc};

mod popup;
mod window;
use popup::RunningPopup;
use window::RunningWindow;

struct RunningLayer {
    token: WindowToken,
    surface: SurfaceId,
    spec: LayerSpec,
}

struct RunningLock {
    token: WindowToken,
    surface: SurfaceId,
    spec: LockSpec,
}

enum ShellKind { Layer, Lock }

pub(super) enum OpenRegionError {
    TargetUnavailable(String),
    Fatal(SessionError),
}

impl OpenRegionError {
    pub(super) fn into_session_error(self) -> SessionError {
        match self {
            Self::TargetUnavailable(detail) => detail.into(),
            Self::Fatal(error) => error,
        }
    }
}

#[derive(Clone, Copy)]
enum LockReconcile<'a> { Current, Stage(&'a ShellWindows), Release }

#[derive(Default)]
pub(crate) struct ShellWindows {
    pub(super) generation: Option<u64>,
    opacity: SurfaceOpacity,
    running: BTreeMap<u32, RunningLayer>,
    dismissed: BTreeSet<u32>,
    windows: BTreeMap<u32, RunningWindow>,
    dismissed_windows: BTreeSet<u32>,
    popups: Vec<RunningPopup>,
    dismissed_popups: BTreeSet<u32>,
    popups_waiting_for_geometry: bool,
    locks: BTreeMap<u32, RunningLock>,
    lock_ui_suspended: bool,
    deferred_layers: bool,
    deferred_locks: bool,
    deferred_popups: bool,
    topology_retry_layers: bool,
    topology_retry_locks: bool,
    topology_retry_popups: bool,
    teardown_fault: Option<String>,
}

impl ShellWindows {
    pub(super) fn has_active_lock(&self) -> bool {
        !self.locks.is_empty()
    }

    pub(super) fn is_lock_ui_suspended(&self) -> bool {
        self.lock_ui_suspended
    }

    pub(super) fn has_teardown_fault(&self) -> bool {
        self.teardown_fault.is_some()
    }

    pub(super) fn teardown_fault(&self) -> Option<&str> {
        self.teardown_fault.as_deref()
    }

    pub(super) fn record_teardown_fault(&mut self, error: impl std::fmt::Display) {
        self.teardown_fault
            .get_or_insert_with(|| error.to_string());
    }

    pub(super) fn note_monitors_changed(&mut self) {
        if self.deferred_layers {
            self.topology_retry_layers = true;
        }
        if self.deferred_locks {
            self.topology_retry_locks = true;
        }
        if self.deferred_popups {
            self.topology_retry_popups = true;
        }
    }

    pub(super) fn note_parent_surface_opened(&mut self) {
        if self.deferred_popups {
            self.topology_retry_popups = true;
        }
    }
}

impl SessionHost {
    /// Configure a generation that launches without a primary mount region.
    pub(crate) fn set_pure_shell(&mut self, fonts: Fonts) { self.pure_fonts = Some(fonts); }

    pub(crate) fn is_pure_shell(&self) -> bool { self.pure_fonts.is_some() }

    /// Supply the live monitor inventory before candidate mounting or event delivery.
    pub(crate) fn set_monitor_snapshot(&mut self, monitors: &[Monitor]) {
        if self.monitors != monitors {
            self.monitor_topology_rebuilds = self.monitor_topology_rebuilds.saturating_add(1);
            self.monitors.clear();
            self.monitors.extend_from_slice(monitors);
            self.shell_windows.note_monitors_changed();
        }
    }

    /// Replace the configured shell or the current primary region.
    /// Return the unmounted module if the primary region has not attached.
    pub(crate) fn replace_current(
        &mut self,
        surface: &mut RuntimeSurface<'_>,
        module: SessionModule,
        primary_retry: impl FnOnce() -> Rc<dyn Fn(zgui::view::DocumentId, u64)>,
    ) -> std::result::Result<CurrentReplacement, SessionModule> {
        if self.is_pure_shell() {
            let outcome = self.replace_shell(surface.runtime, surface.cx, surface.images, module);
            return Ok(CurrentReplacement { document: None, outcome });
        }
        let Some(document) = self.region_documents().next() else { return Err(module); };
        let waker = surface.cx.waker();
        let outcome = self.mount_module(surface, waker, document, module, &primary_retry());
        Ok(CurrentReplacement { document: Some(document), outcome })
    }

    /// Mount a candidate and its shell surfaces before replacing the active generation.
    pub(super) fn replace_shell(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, module: SessionModule) -> ReloadOutcome {
        let outcome = self.mount_shell(runtime, cx, images, &module);
        self.record_outcome(&module, None, &outcome);
        outcome
    }

    fn mount_shell(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, module: &SessionModule) -> ReloadOutcome {
        self.pure_attempted = true;
        let Some(fonts) = &self.pure_fonts else { return ReloadOutcome::Rejected("pure-shell startup was not configured".into()); };
        let lock_state = platform_lock_state(cx);
        if self.policy.dev_state_enabled()
            && !self.is_session_locked(lock_state)
            && self.overlay.observation.is_none()
            && !self.overlay.is_rollback_mount
            && let Some(session) = &self.pure_session
            && self.shell_windows.generation == Some(session.generation)
            && let Some(previous) = session.active_package()
            && let Some(next) = module.as_package()
            && previous.is_css_only_successor(next)
        {
            match session.replace_packaged_stylesheets(next) {
                Ok(()) => {
                    self.module = module.clone();
                    self.last_good = Some(module.clone());
                    let surface = RuntimeSurface::new(runtime, cx, images);
                    session.request_frames(|doc| surface.request_frame(doc));
                    return ReloadOutcome::Mounted { generation: session.generation, predecessor_leak: None, css_only: true };
                }
                Err(error) => eprintln!("css-live-swap-fallback: {error}"),
            }
        }
        let Some(generation) = Self::allocate_generation(&mut self.generation) else { return ReloadOutcome::Rejected("session generation exhausted".into()); };
        let hydrated = if self.policy.dev_state_enabled()
            && !self.is_session_locked(lock_state)
        {
            self.pure_session.as_ref().and_then(|prev| prev.capture_dev_state(module))
        } else {
            None
        };
        let policy = self
            .policy
            .clone()
            .with_session_lock(lock_state)
            .with_hydrated_dev_state(hydrated)
            .with_extension_overlay(self.overlay.policy_overlay())
            .with_bytecode_cache(self.overlay.bytecode_cache.clone())
            .with_safe_base_shell(self.overlay.safe_base_shell)
            .with_last_overlay_failure(self.overlay.last_failure.clone());
        let candidate = match Session::prepare_shell(fonts.clone(), runtime.app_timers(), module.clone(), generation, cx.waker(), policy) {
            Ok(candidate) => candidate,
            Err(error) => return ReloadOutcome::Rejected(error),
        };
        let mut staged = self.shell_windows.empty_successor();
        candidate.begin_staged_mount();
        let result = candidate.update_monitors(&self.monitors)
            .and_then(|_| candidate.update_reduced_motion(cx.reduced_motion()))
            .and_then(|_| candidate.update_background_blur_mode(cx.capabilities().background_blur_mode()))
            .and_then(|_| candidate.mount())
            .and_then(|()| staged.mount(runtime, cx, images, &self.shell_windows, &self.monitors, &candidate));
        if let Err(error) = result {
            let report = staged.retire(&candidate, |token, id| close_native_surface(runtime, cx, token, id));
            self.note_retirement(&report);
            if let Some(detail) = staged.teardown_fault() {
                self.note_teardown_fault(detail.to_owned());
            }
            if self.pure_session.is_none() && matches!(self.recovery, super::RecoveryPolicy::Propagate) {
                self.pure_session = Some(candidate);
            }
            return ReloadOutcome::Rejected(error);
        }
        let capture_handoff = self.overlay.enabled && !self.overlay.safe_base_shell && !self.overlay.is_rollback_mount;
        let mut handoff = None;
        let predecessor_leak = self.pure_session.take().and_then(|previous| {
            previous.invoke_before_commit();
            if capture_handoff && !self.is_session_locked(lock_state) {
                handoff = previous.capture_session_handoff();
            }
            let report = self.shell_windows.retire(&previous, |token, id| close_native_surface(runtime, cx, token, id));
            staged.fence_after_predecessor(report, &candidate, platform_lock_state(cx), |token, id| close_native_surface(runtime, cx, token, id))
        });
        self.shell_windows = staged;
        if capture_handoff {
            candidate.set_incoming_handoff(handoff);
        }
        candidate.commit_staged_mount();
        if self.overlay.enabled
            && let Err(error) = candidate.notify_session_committed(self.overlay.initial_notification_phase())
        {
            let report = self.shell_windows.retire(&candidate, |token, id| close_native_surface(runtime, cx, token, id));
            self.note_retirement(&report);
            return ReloadOutcome::Rejected(error);
        }
        if self.overlay.enabled && !self.overlay.safe_base_shell && let Some(overlay) = self.overlay.active_overlay.clone() {
            self.overlay.start_observation(generation, overlay);
        }
        self.module = module.clone();
        self.last_good = Some(module.clone());
        let surface = RuntimeSurface::new(runtime, cx, images);
        self.dev_banners.retain(|document, _| surface.surface(*document).is_some());
        self.drain_session_dev_warning(&surface, &candidate);
        self.pure_session = Some(candidate);
        ReloadOutcome::Mounted { generation, predecessor_leak, css_only: false }
    }

    /// Reconcile shell surfaces and consume a deferred overlay only on its configured mount target.
    pub(crate) fn shell_turn(
        &mut self,
        runtime: &mut Runtime,
        cx: &dyn PlatformCx,
        images: ImageChoice,
        monitors: &[Monitor],
        retry: &Rc<dyn Fn(zgui::view::DocumentId, u64)>,
    ) -> Result<()> {
        if cx.is_exiting() { return Ok(()); }
        if self.monitors != monitors { self.set_monitor_snapshot(monitors); }
        if self.is_pure_shell() && !self.pure_attempted {
            match self.replace_shell(runtime, cx, images, self.module.clone()) {
                ReloadOutcome::Mounted { .. } => {}
                ReloadOutcome::Rejected(error) | ReloadOutcome::Fallback(error) => {
                    if !self.overlay.enabled || self.is_session_locked(platform_lock_state(cx)) {
                        return Err(error);
                    }
                    let failed_meta = self.active_overlay_failed_meta();
                    self.recover_overlay(None, OverlayRecovery {
                        phase: "mount", reason: error.to_string(), failed_meta: &failed_meta,
                    }, |host| host.replace_shell(runtime, cx, images, host.module.clone()))?;
                }
            }
        }
        let session = self.sessions().find(|session| Some(session.generation) == self.shell_windows.generation && !session.is_retired()).cloned();
        if let Some(session) = session {
            let step = self.step_shell(runtime, cx, images, &session).and_then(|()| {
                self.apply_window_commands(runtime, cx, images)?;
                // A window command can open or close a surface and make more requests ready.
                if session.shell.is_dirty() {
                    self.step_shell(runtime, cx, images, &session)
                } else {
                    Ok(())
                }
            });
            if let Err(error) = step {
                let locked = self.is_session_locked(platform_lock_state(cx));
                let report = self.shell_windows.retire(&session, |token, id| close_native_surface(runtime, cx, token, id));
                self.note_retirement(&report);
                self.clear_retired_owner(&session);
                if self.overlay.observation.as_ref().is_some_and(|obs| obs.generation == session.generation) {
                    self.overlay.observation = None;
                    if !locked {
                        let failed_meta = self.active_overlay_failed_meta();
                        let recovery = OverlayRecovery { phase: "observation", reason: error.to_string(), failed_meta: &failed_meta };
                        if let Some(primary) = session.primary() {
                            let document = primary.region.document;
                            self.sessions.remove(&document);
                            let mut surface = RuntimeSurface::new(runtime, cx, images);
                            return self.recover_primary_overlay(&mut surface, cx.waker(), retry, document, recovery);
                        }
                        self.pure_session = None;
                        return self.recover_overlay(None, recovery,
                            |host| host.replace_shell(runtime, cx, images, host.module.clone()));
                    }
                }
                return Err(error);
            }
        }
        self.tick_observation();
        self.drain_pending_overlay_if_unlocked(runtime, cx, images, retry);
        Ok(())
    }

    fn step_shell(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, session: &Rc<Session>) -> Result<()> {
        let state = cx.session_lock_state();
        let mut needs_frame = session.update_monitors(&self.monitors)?;
        needs_frame |= session.update_lock_state(state)?;
        if session.primary().is_none() {
            needs_frame |= Self::sync_preferences(session, cx)?;
        }
        self.shell_windows.settle(runtime, cx, images, &self.monitors, session, LockReconcile::Current)?;
        let surface = RuntimeSurface::new(runtime, cx, images);
        if session.primary().is_none() || session.shell.has_lock_command() {
            surface.validate_fonts(session)?;
            needs_frame |= session.checkpoint_outcome()?.needs_frame;
        }
        self.dev_banners.retain(|document, _| surface.surface(*document).is_some());
        self.clear_locked_dev_banners(&surface);
        self.drain_session_dev_warning(&surface, session);
        if needs_frame { session.request_frames(|document| surface.request_frame(document)); }
        // A checkpoint can close an existing lock UI or enqueue a child
        // mount. Let that structural work succeed before performing commands.
        if cx.is_exiting() || session.shell.is_dirty() || session.shell.locks_are_dirty() || !session.lock_commands_ready() {
            return Ok(());
        }
        match session.shell.take_lock_command() {
            Some(LockCommand::Request) => cx.request_session_lock().map_err(|error| error.to_string())?,
            Some(LockCommand::Unlock) if cx.session_lock_state() == SessionLockState::Locked => {
                // Return UI claims to the dark fallback before unlocking. A
                // child disposer fault must prevent the protocol request.
                self.shell_windows.settle(runtime, cx, images, &self.monitors, session, LockReconcile::Release)?;
                // Observe synchronous rejections before any disposer continuation can handle them.
                session.check_unlock_teardown_rejections()?;
                session.drain_unlock_cleanup_jobs()?;
                session.check_unlock_teardown_rejections()?;
                if session.shell.is_dirty() || session.shell.locks_are_dirty() || !session.lock_commands_ready() {
                    return Err("lock UI disposal did not settle before unlock".into());
                }
                if !cx.is_exiting() && cx.session_lock_state() == SessionLockState::Locked {
                    cx.try_unlock_session().map_err(|error| error.to_string())?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Target the current extent/monitor of a named preview surface without querying Wayland.
    pub(crate) fn shell_geometry(&self, surface: SurfaceId) -> Option<(f64, f64, Option<&str>)> {
        if let Some(lock) = self.shell_windows.locks.values().find(|lock| lock.surface == surface) {
            let monitor = self.monitors.iter().find(|monitor| monitor.id == lock.spec.monitor)?;
            let size = lock_size(monitor);
            return Some((f64::from(size.width.0), f64::from(size.height.0), Some(&lock.spec.monitor)));
        }
        if let Some(popup) = self.shell_windows.popups.iter().find(|popup| popup.surface == surface) {
            let mut parent = popup.parent;
            while let Some(ancestor) = self.shell_windows.popups.iter().find(|popup| popup.surface == parent) {
                parent = ancestor.parent;
            }
            let output = self.shell_windows.running.values().find(|layer| layer.surface == parent)
                .and_then(|layer| monitor_name(layer.spec.placement.monitor.as_ref()));
            let size = popup.spec.size();
            return Some((f64::from(size.width.0), f64::from(size.height.0), output));
        }
        if let Some(window) = self.shell_windows.windows.values().find(|window| window.surface == surface) {
            return Some((f64::from(window.spec.size.width.0), f64::from(window.spec.size.height.0), None));
        }
        let running = self.shell_windows.running.values().find(|running| running.surface == surface)?;
        Some((f64::from(running.spec.size.width.0), f64::from(running.spec.size.height.0), monitor_name(running.spec.placement.monitor.as_ref())))
    }

    /// Outer drawable bleed insets declared for a preview popup surface, or zeros for other roles.
    #[must_use]
    pub(crate) fn shell_geometry_insets(&self, surface: SurfaceId) -> zgui::geom::Edges<f64> {
        if let Some(popup) = self.shell_windows.popups.iter().find(|popup| popup.surface == surface) {
            let insets = popup.spec.geometry_insets();
            return zgui::geom::Edges::new(
                f64::from(insets.top.0),
                f64::from(insets.right.0),
                f64::from(insets.bottom.0),
                f64::from(insets.left.0),
            );
        }
        zgui::geom::Edges::new(0.0, 0.0, 0.0, 0.0)
    }

    /// Recreate one named surface for preview while retaining its session and other regions.
    pub(crate) fn recreate_shell_surface(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, monitors: &[Monitor], name: &str) -> Result<()> {
        let session = self.sessions().next().cloned().ok_or("no active session")?;
        let id = self.shell_windows.running.iter().find(|(_, layer)| layer.spec.name == name).map(|(&id, _)| id)
            .ok_or_else(|| format!("shell surface {name:?} is not active"))?;
        let mut spec = session.shell.specs().remove(&id).ok_or("shell surface was closed")?;
        spec.size = used_size(&spec, monitors, images)?;
        let result = self.shell_windows.close(runtime, cx, &session, id)
            .and_then(|()| self.shell_windows.open(runtime, cx, images, &session, id, spec));
        if result.is_err() {
            self.shell_windows.retire(&session, |token, id| close_native_surface(runtime, cx, token, id));
        }
        result
    }

    /// Dispose the shell owner and destroy its native surfaces before checking for leaks.
    pub(crate) fn stop_shell_surfaces(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx) {
        let owner = self.sessions().find(|session| Some(session.generation) == self.shell_windows.generation).cloned();
        if let Some(owner) = owner {
            self.shell_windows.retire(&owner, |token, id| close_native_surface(runtime, cx, token, id));
        }
    }

    /// Restore platform-owned fallback without running application cleanup or losing fault evidence.
    pub(crate) fn hide_lock_ui(&mut self) {
        let owner = self.sessions().find(|session| Some(session.generation) == self.shell_windows.generation).cloned();
        if let Some(owner) = owner {
            self.shell_windows.hide_lock_ui(&owner);
        }
    }
}

impl ShellWindows {
    /// Start with no shell surfaces and retain the same policy across replacements.
    #[must_use]
    pub(super) fn new(opacity: SurfaceOpacity) -> Self {
        Self { opacity, ..Self::default() }
    }

    /// Give a candidate generation empty surface ownership under the same opacity policy.
    #[must_use]
    pub(super) fn empty_successor(&self) -> Self {
        Self::new(self.opacity)
    }

    pub(super) fn mount(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, previous: &Self, monitors: &[Monitor], session: &Rc<Session>) -> Result<()> {
        self.generation = Some(session.generation);
        // Stage replacement claims without dropping the currently presented content.
        self.settle(runtime, cx, images, monitors, session, LockReconcile::Stage(previous))
    }

    fn settle(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, monitors: &[Monitor], session: &Rc<Session>, locks: LockReconcile<'_>) -> Result<()> {
        for _ in 0..=2 * crate::shell::MAX_LAYERS {
            self.reconcile(runtime, cx, images, monitors, session)?;
            self.reconcile_locks(runtime, cx, images, monitors, session, locks)?;
            if !session.shell.is_dirty() && !session.shell.locks_are_dirty() { return Ok(()); }
            if matches!(locks, LockReconcile::Release) {
                // A lock disposer can close other surfaces. Fence its rejections before
                // another reconciliation pass can run jobs while detaching those surfaces.
                session.check_unlock_teardown_rejections()?;
            }
        }
        Err("shell surface requests did not settle".into())
    }

    pub(super) fn has_windows(&self) -> bool {
        !self.running.is_empty() || !self.windows.is_empty() || !self.popups.is_empty() || !self.locks.is_empty()
    }

    pub(super) fn retire(
        &mut self,
        session: &Session,
        mut close: impl FnMut(WindowToken, Option<SurfaceId>) -> bool,
    ) -> SessionRetirement {
        if self.generation == Some(session.generation) {
            session.dispose(self.popups.iter().rev().map(|popup| popup.id));
            for popup in self.popups.drain(..).rev() {
                if close(popup.token, Some(popup.surface)) { session.shell_surface_closed(); }
            }
            self.dismissed_popups.clear();
            self.popups_waiting_for_geometry = false;
            for lock in std::mem::take(&mut self.locks).into_values() {
                if close(lock.token, None) { session.shell_surface_closed(); }
            }
            for window in std::mem::take(&mut self.windows).into_values() {
                if close(window.token, Some(window.surface)) { session.shell_surface_closed(); }
            }
            self.dismissed_windows.clear();
            for layer in std::mem::take(&mut self.running).into_values() {
                if close(layer.token, Some(layer.surface)) { session.shell_surface_closed(); }
            }
            self.dismissed.clear();
            self.deferred_layers = false;
            self.deferred_locks = false;
            self.deferred_popups = false;
            self.topology_retry_layers = false;
            self.topology_retry_locks = false;
            self.topology_retry_popups = false;
            self.generation = None;
        }
        session.retire()
    }

    pub(super) fn hide_lock_ui(&mut self, session: &Session) {
        if self.generation != Some(session.generation) { return; }
        session.shell.take_lock_command();
        self.lock_ui_suspended = true;
        session.hide_lock_ui();
    }

    pub(super) fn fence_after_predecessor(
        &mut self,
        report: SessionRetirement,
        session: &Session,
        state: Option<SessionLockState>,
        close: impl FnMut(WindowToken, Option<SurfaceId>) -> bool,
    ) -> Option<PredecessorLeak> {
        let leaked = report.counts != ResourceCounts::default();
        if (report.failure.is_some() || leaked) && state.is_some_and(SessionLockState::is_retained) {
            session.shell.fence_lock_authority();
            self.suspend_lock_ui(session, close);
        }
        leaked.then_some(PredecessorLeak {
            code: "E_TEARDOWN", generation: report.generation, resources: report.counts,
        })
    }

    fn suspend_lock_ui(&mut self, session: &Session, mut close: impl FnMut(WindowToken, Option<SurfaceId>) -> bool) {
        self.hide_lock_ui(session);
        for (id, lock) in std::mem::take(&mut self.locks) {
            if let Err(error) = session.detach_layer(id) { session.record_fault(error); }
            if close(lock.token, None) {
                session.shell_surface_closed();
            } else {
                session.record_fault("E_TEARDOWN: lock UI claim remained open".into());
            }
        }
    }

    pub(super) fn close_lock(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, session: &Session, id: u32) -> Result<()> {
        self.close_lock_with(runtime, cx, session, id, Session::detach_layer)
    }

    fn close_lock_with(
        &mut self,
        runtime: &mut Runtime,
        cx: &dyn PlatformCx,
        session: &Session,
        id: u32,
        detach: fn(&Session, u32) -> Result<()>,
    ) -> Result<()> {
        let Some(lock) = self.locks.remove(&id) else { return Ok(()); };
        if let Some(claim) = cx.surface(lock.surface) { claim.set_visible(false); }
        let cleanup = detach(session, id);
        if !close_native_surface(runtime, cx, lock.token, None) {
            let error: SessionError = "E_TEARDOWN: lock UI claim remained open".into();
            self.record_teardown_fault(&error);
            return Err(error);
        }
        session.shell_surface_closed();
        if let Err(error) = cleanup {
            self.record_teardown_fault(&error);
            return Err(error);
        }
        Ok(())
    }

    fn reconcile_locks(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, monitors: &[Monitor], session: &Rc<Session>, mode: LockReconcile<'_>) -> Result<()> {
        let state = match mode {
            LockReconcile::Release => SessionLockState::Unlocking,
            _ => cx.session_lock_state(),
        };
        let detach = match mode {
            LockReconcile::Release => Session::detach_layer_deferred,
            _ => Session::detach_layer,
        };
        let mut needs_sync = session.shell.take_lock_dirty() || std::mem::take(&mut self.topology_retry_locks);
        while let Some((&id, _)) = self.locks.iter().find(|(id, lock)| {
            state != SessionLockState::Locked || runtime.surface_id(lock.token) != Some(lock.surface) || cx.surface(lock.surface).is_none()
                || !session.shell.owns_lock(**id) || !monitors.iter().any(|output| output.id == lock.spec.monitor)
        }) {
            needs_sync = true;
            self.close_lock_with(runtime, cx, session, id, detach)?;
        }
        if state != SessionLockState::Locked || self.lock_ui_suspended || !needs_sync { return Ok(()); }
        self.deferred_locks = false;
        for (id, spec) in session.shell.lock_specs() {
            if self.locks.contains_key(&id) || !session.shell.owns_lock(id) { continue; }
            let Some(monitor) = monitors.iter().find(|monitor| monitor.id == spec.monitor) else {
                self.deferred_locks = true;
                continue;
            };
            let mut attrs = SurfaceAttributes::new(spec.name.as_str());
            attrs.role = SurfaceRole::Lock(MonitorTarget::Name(spec.monitor.clone()));
            if let LockReconcile::Stage(previous) = mode {
                attrs.replacing_lock = previous.locks.values().find(|lock| {
                    lock.spec.monitor == spec.monitor && cx.surface(lock.surface).is_some()
                }).map(|lock| lock.surface);
            }
            attrs.size = Some(lock_size(monitor));
            attrs.transparent = false;
            let (token, surface, region) = match open_region(runtime, cx, session, attrs, WindowContent::default()) {
                Ok(opened) => opened,
                Err(OpenRegionError::TargetUnavailable(_)) => {
                    self.deferred_locks = true;
                    continue;
                }
                Err(OpenRegionError::Fatal(error)) => return Err(error),
            };
            let document = region.document;
            let name = spec.name.clone();
            self.locks.insert(id, RunningLock { token, surface, spec });
            let mut binding = RuntimeSurface::new(runtime, cx, images);
            binding.attach_shell(session, id, name, region, surface, ShellKind::Lock)?;
            binding.request_frame(document);
        }
        Ok(())
    }

    fn reconcile(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, monitors: &[Monitor], session: &Rc<Session>) -> Result<()> {
        let mut needs_sync = session.shell.take_dirty() || std::mem::take(&mut self.topology_retry_layers);
        needs_sync |= self.reconcile_popup_removals(runtime, cx, session)?;
        needs_sync |= self.reconcile_window_removals(runtime, cx, session)?;
        while let Some((&id, _)) = self.running.iter().find(|(_, layer)| runtime.surface_id(layer.token) != Some(layer.surface)) {
            // A compositor closes a role permanently. A disconnected output may
            // return with a new proxy; a dismissed role on a live output must not loop.
            if present(&self.running[&id].spec, monitors) { self.dismissed.insert(id); }
            self.close(runtime, cx, session, id)?;
            needs_sync = true;
        }
        let retry_popups = std::mem::take(&mut self.topology_retry_popups);
        if !needs_sync {
            return if self.popups_waiting_for_geometry || retry_popups {
                self.reconcile_popups(runtime, cx, images, session)
            } else {
                Ok(())
            };
        }
        let specs = session.shell.specs();
        self.dismissed.retain(|id| specs.get(id).is_some_and(|spec| present(spec, monitors)));
        while let Some((&id, _)) = self.running.iter().find(|(id, _)| !specs.get(id).is_some_and(|spec| present(spec, monitors))) {
            self.close(runtime, cx, session, id)?;
        }
        self.deferred_layers = false;
        for (id, mut spec) in specs {
            if self.dismissed.contains(&id) || !session.shell.owns(id) { continue; }
            if !present(&spec, monitors) {
                self.deferred_layers = true;
                continue;
            }
            spec.size = used_size(&spec, monitors, images)?;
            let dead_running = self.running.get(&id).is_some_and(|running| {
                runtime.surface_id(running.token) != Some(running.surface) || cx.surface(running.surface).is_none()
            });
            if dead_running {
                self.close(runtime, cx, session, id)?;
                self.open(runtime, cx, images, session, id, spec)?;
                continue;
            }
            if let Some(running) = self.running.get_mut(&id) {
                if running.spec.placement != spec.placement || running.spec.size != spec.size {
                    runtime.reconfigure_layer(running.token, spec.placement.clone(), spec.size)
                        .map_err(|error| error.to_string())?;
                }
                if running.spec.input != spec.input {
                    let Some(surface) = cx.surface(running.surface) else {
                        self.close(runtime, cx, session, id)?;
                        self.deferred_layers = true;
                        self.topology_retry_layers = true;
                        continue;
                    };
                    surface.set_shell_input_region(&spec.input).map_err(|error| error.to_string())?;
                }
                running.spec = spec;
            } else {
                self.open(runtime, cx, images, session, id, spec)?;
            }
        }
        self.reconcile_windows(runtime, cx, images, session)?;
        self.reconcile_popups(runtime, cx, images, session)
    }

    fn close(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, session: &Session, id: u32) -> Result<()> {
        let Some(running) = self.running.get(&id) else { return Ok(()); };
        self.close_child_popups(runtime, cx, session, running.surface)?;
        let running = self.running.remove(&id).expect("layer remains tracked until its popups close");
        let result = session.detach_layer(id);
        if !close_native_surface(runtime, cx, running.token, Some(running.surface)) {
            let error: SessionError = "E_TEARDOWN: native shell surface remained open".into();
            self.record_teardown_fault(&error);
            return Err(error);
        }
        session.shell_surface_closed();
        if let Err(error) = result {
            self.record_teardown_fault(&error);
            return Err(error);
        }
        Ok(())
    }

    fn open(&mut self, runtime: &mut Runtime, cx: &dyn PlatformCx, images: ImageChoice, session: &Rc<Session>, id: u32, spec: LayerSpec) -> Result<()> {
        if matches!(images, ImageChoice::Live) && !cx.capabilities().layer_surfaces {
            return Err("selected native backend does not support layer surfaces".into());
        }
        let name = spec.name.clone();
        let mut attrs = SurfaceAttributes::new(spec.name.as_str());
        attrs.role = SurfaceRole::Layer(spec.placement.clone());
        attrs.size = Some(spec.size);
        attrs.transparent = self.opacity == SurfaceOpacity::Transparent;
        let content = shell_window_content(attrs.transparent, images);
        let (token, surface, region) = match open_region(runtime, cx, session, attrs, content) {
            Ok(opened) => opened,
            Err(OpenRegionError::TargetUnavailable(_)) => {
                self.deferred_layers = true;
                return Ok(());
            }
            Err(OpenRegionError::Fatal(error)) => return Err(error),
        };
        let document = region.document;
        self.running.insert(id, RunningLayer { token, surface, spec });
        self.note_parent_surface_opened();
        RuntimeSurface::new(runtime, cx, images).attach_shell(session, id, name, region, surface, ShellKind::Layer)?;
        let running = self.running.get_mut(&id).expect("new layer is tracked before its first frame");
        if let Some(input) = session.shell.updated_input(id, &running.spec.input) { running.spec.input = input; }
        let input = &running.spec.input;
        if *input != InputRegion::Full {
            cx.surface(surface).ok_or("opened shell window has no platform surface")?
                .set_shell_input_region(input).map_err(|error| error.to_string())?;
        }
        RuntimeSurface::new(runtime, cx, images).request_frame(document);
        Ok(())
    }
}

pub(super) fn platform_lock_state(cx: &dyn PlatformCx) -> Option<SessionLockState> {
    let state = cx.session_lock_state();
    (state.is_retained() || cx.capabilities().session_lock).then_some(state)
}

fn lock_size(monitor: &Monitor) -> Size<CssPx, Css> {
    Size::new(CssPx(monitor.logical_width().max(1.0) as f32),
        CssPx(monitor.logical_height().max(1.0) as f32))
}

pub(super) fn shell_window_content(transparent: bool, images: ImageChoice) -> WindowContent {
    let mut content = WindowContent::default();
    // A live transparent surface can share the application stylesheet with an opaque primary.
    // Preview supplies the profile backdrop instead.
    if transparent && matches!(images, ImageChoice::Live) {
        content
            .window_stylesheets
            .push(":root { background: transparent; padding: 0; }".into());
    }
    content
}

fn open_region(
    runtime: &mut Runtime, cx: &dyn PlatformCx, session: &Session, attrs: SurfaceAttributes, content: WindowContent,
) -> std::result::Result<(WindowToken, SurfaceId, MountRegion), OpenRegionError> {
    let is_lock = matches!(&attrs.role, SurfaceRole::Lock(_));
    let fonts = session.fonts.clone();
    let pending = Rc::new(RefCell::new(Vec::new()));
    let roots = pending.clone();
    let token = runtime.open_surface(cx, WindowSpec::new(attrs, content, Box::new(move |cx| {
        zgui::reactive::provide_context(fonts.clone());
        Box::new(Root(roots.clone()).build(cx))
    }))).map_err(|error| match error {
        zgui::runtime::AppError::Platform(zgui::platform::PlatformError::TargetUnavailable(detail)) => {
            OpenRegionError::TargetUnavailable(detail)
        }
        other => OpenRegionError::Fatal(other.to_string().into()),
    })?;
    let Some(surface) = runtime.surface_id(token) else {
        runtime.close_surface(cx, token);
        return Err(OpenRegionError::Fatal("opened shell window has no platform surface".into()));
    };
    session.shell_surface_opened();
    let Some(mut region) = pending.borrow_mut().pop() else {
        if close_native_surface(runtime, cx, token, (!is_lock).then_some(surface)) { session.shell_surface_closed(); }
        return Err(OpenRegionError::Fatal("opened shell window has no mount region".into()));
    };
    region.root = region.root_anchor.get();
    Ok((token, surface, region))
}

impl RuntimeSurface<'_> {
    fn attach_shell(&mut self, session: &Rc<Session>, id: u32, name: String, region: MountRegion, surface: SurfaceId, kind: ShellKind) -> Result<()> {
        let document = region.document;
        let claim = match kind {
            ShellKind::Lock => Some(std::sync::Arc::downgrade(&self.cx.surface(surface).ok_or("lock UI has no platform claim")?)),
            ShellKind::Layer => None,
        };
        let blur_slot = match kind {
            ShellKind::Lock => None,
            ShellKind::Layer => self.runtime.blur_slot(document),
        };
        self.bind(document, session);
        let checkpoint = self.image_source_checkpoint(document);
        if let Err(error) = session.attach_layer(id, name, region, surface, claim, blur_slot) {
            self.discard_image_source_writes(document, checkpoint);
            return Err(error);
        }
        let writes = self.seal_image_source_writes(document, checkpoint);
        self.commit_image_policy(document, session, writes);
        if self.runtime.windows().iter().any(|window| window.surface().id() == surface && window.is_occluded()) {
            session.set_surface_occluded(surface, true);
        }
        Ok(())
    }
}

pub(super) fn close_native_surface(runtime: &mut Runtime, cx: &dyn PlatformCx, token: WindowToken, removed_surface: Option<SurfaceId>) -> bool {
    runtime.close_surface(cx, token);
    runtime.surface_id(token).is_none() && removed_surface.is_none_or(|id| cx.surface(id).is_none())
}

fn monitor_name(target: Option<&MonitorTarget>) -> Option<&str> {
    match target {
        Some(MonitorTarget::Name(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn present(spec: &LayerSpec, monitors: &[Monitor]) -> bool {
    monitor_name(spec.placement.monitor.as_ref()).is_none_or(|id| monitors.iter().any(|monitor| monitor.id == id))
}

fn used_size(spec: &LayerSpec, monitors: &[Monitor], images: ImageChoice) -> Result<Size<CssPx, Css>> {
    if matches!(images, ImageChoice::Live) { return Ok(spec.size); }
    let monitor = monitor_name(spec.placement.monitor.as_ref()).map_or_else(|| monitors.first(), |id| monitors.iter().find(|monitor| monitor.id == id));
    let margin = &spec.placement.margin;
    let width = if spec.size.width.0 == 0.0 {
        monitor.map_or(1.0, |output| (output.logical_width() - f64::from(margin.left.0 + margin.right.0)).round().clamp(1.0, 16384.0))
    } else { f64::from(spec.size.width.0) };
    let height = if spec.size.height.0 == 0.0 {
        monitor.map_or(1.0, |output| (output.logical_height() - f64::from(margin.top.0 + margin.bottom.0)).round().clamp(1.0, 16384.0))
    } else { f64::from(spec.size.height.0) };
    let scale = monitor.map_or(1.0, |output| output.scale);
    let physical_width = (width * scale).ceil();
    let physical_height = (height * scale).ceil();
    if physical_width > 16384.0 || physical_height > 16384.0 || (physical_width * physical_height).max(width * height) > 16_777_216.0 {
        return Err("preview shell surface exceeds its physical extent budget".into());
    }
    Ok(Size::new(CssPx(width as f32), CssPx(height as f32)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_transparent_shell_windows_override_root_background_and_padding() {
        let live = shell_window_content(true, ImageChoice::Live);
        assert_eq!(live.window_stylesheets.len(), 1);
        assert!(live.window_stylesheets[0].contains("background: transparent"));
        assert!(live.window_stylesheets[0].contains("padding: 0"));

        let opaque = shell_window_content(false, ImageChoice::Live);
        assert!(opaque.window_stylesheets.is_empty());

        let preview = shell_window_content(true, ImageChoice::PackageOnly);
        assert!(preview.window_stylesheets.is_empty());
    }
}
