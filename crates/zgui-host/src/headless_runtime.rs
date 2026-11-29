//! Persistent wall-clock blocking headless runtime driver (`--headless`).
//!
//! Drives [`Application`](crate::Application) over [`zgui_platform_headless::Headless`] paired with
//! offscreen `wgpu` rendering without requiring a Wayland display or busy-spinning a CPU core.

use std::{
    error::Error,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use zgui::{
    geom::{CssPx, DevicePx, Point, Size},
    platform::{
        AppHandler, Clipboard, ClipboardFormat, Clock, ColorScheme, FocusGrabId, IdlePolicy,
        MonitorId, MonitorInfo, PlatformCapabilities, PlatformCx, PlatformError, ScrollSettings,
        SessionLockState, Surface, SurfaceAttributes, SurfaceEvent, SurfaceId, SurfaceRole,
        WakeReason, Waker,
    },
};
use zgui_platform_headless::Headless;

use crate::Application;

const DEFAULT_MONITOR_LOGICAL_WIDTH: f64 = 1920.0;
const DEFAULT_MONITOR_LOGICAL_HEIGHT: f64 = 1080.0;
const MAX_SETTLE_PASSES_PER_TURN: usize = 64;

#[derive(Default)]
struct ParkSignal {
    notified: Mutex<bool>,
    condvar: Condvar,
}

impl ParkSignal {
    fn notify(&self) {
        let mut guard = match self.notified.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = true;
        self.condvar.notify_all();
    }

    fn clear(&self) {
        let mut guard = match self.notified.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = false;
    }

    fn wait(&self, should_stop: impl Fn() -> bool) {
        let mut guard = match self.notified.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while !*guard && !should_stop() {
            guard = match self.condvar.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        *guard = false;
    }

    fn wait_timeout(&self, timeout: Duration, should_stop: impl Fn() -> bool) {
        if timeout.is_zero() {
            return;
        }
        let mut guard = match self.notified.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !*guard && !should_stop() {
            let (next_guard, _) = match self.condvar.wait_timeout(guard, timeout) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
        }
        *guard = false;
    }
}

struct NotifyingWaker {
    inner: Arc<dyn Waker>,
    signal: Arc<ParkSignal>,
}

impl Waker for NotifyingWaker {
    fn wake(&self, reason: WakeReason) {
        self.inner.wake(reason);
        self.signal.notify();
    }
}

/// Platform context wrapper over [`Headless`] that hands out a [`Condvar`]-notifying waker and
/// applies `--scale` to newly created surfaces.
struct HeadlessCx<'a> {
    platform: &'a Headless,
    waker: Arc<dyn Waker>,
    signal: &'a Arc<ParkSignal>,
    scale: f64,
}

impl PlatformCx for HeadlessCx<'_> {
    fn create_surface(&self, attributes: &SurfaceAttributes) -> Result<Arc<dyn Surface>, PlatformError> {
        let surface = self.platform.create_surface(attributes)?;
        if (self.scale - 1.0).abs() > f64::EPSILON
            && !matches!(attributes.role, SurfaceRole::Lock(_))
            && let Some(offscreen) = self.platform.offscreen(surface.id())
        {
            let logical = surface.size();
            let scaled = Size::new(
                DevicePx((f64::from(logical.width.0) * self.scale).round().max(1.0) as f32),
                DevicePx((f64::from(logical.height.0) * self.scale).round().max(1.0) as f32),
            );
            offscreen.set_scale_factor(self.scale);
            offscreen.resize(scaled);
        }
        self.signal.notify();
        Ok(surface)
    }

    fn destroy_surface(&self, id: SurfaceId) {
        self.platform.destroy_surface(id);
        self.signal.notify();
    }

    fn surface(&self, id: SurfaceId) -> Option<Arc<dyn Surface>> {
        self.platform.surface(id)
    }

    fn surfaces(&self) -> Vec<Arc<dyn Surface>> {
        self.platform.surfaces()
    }

    fn monitors(&self) -> Vec<MonitorInfo> {
        self.platform.monitors()
    }

    fn primary_monitor(&self) -> Option<MonitorInfo> {
        self.platform.primary_monitor()
    }

    fn create_focus_grab(&self) -> Option<FocusGrabId> {
        self.platform.create_focus_grab()
    }

    fn set_focus_grab(&self, grab: FocusGrabId, surfaces: &[SurfaceId]) {
        self.platform.set_focus_grab(grab, surfaces);
    }

    fn destroy_focus_grab(&self, grab: FocusGrabId) {
        self.platform.destroy_focus_grab(grab);
    }

    fn lock_session(&self) -> Result<(), PlatformError> {
        let res = self.platform.lock_session();
        self.signal.notify();
        res
    }

    fn request_session_lock(&self) -> Result<(), PlatformError> {
        let res = self.platform.request_session_lock();
        self.signal.notify();
        res
    }

    fn session_lock_state(&self) -> SessionLockState {
        self.platform.session_lock_state()
    }

    fn unlock_session(&self) {
        self.platform.unlock_session();
        self.signal.notify();
    }

    fn try_unlock_session(&self) -> Result<(), PlatformError> {
        let res = self.platform.try_unlock_session();
        self.signal.notify();
        res
    }

    fn color_scheme(&self) -> Option<ColorScheme> {
        self.platform.color_scheme()
    }

    fn reduced_motion(&self) -> Option<bool> {
        self.platform.reduced_motion()
    }

    fn clipboard(&self) -> &dyn Clipboard {
        self.platform.clipboard()
    }

    fn capabilities(&self) -> &PlatformCapabilities {
        self.platform.capabilities()
    }

    fn scroll_settings(&self) -> ScrollSettings {
        self.platform.scroll_settings()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.platform.clock()
    }

    fn waker(&self) -> Arc<dyn Waker> {
        Arc::clone(&self.waker)
    }

    fn request_exit(&self) {
        self.platform.request_exit();
        self.signal.notify();
    }

    fn is_exiting(&self) -> bool {
        self.platform.is_exiting()
    }
}

fn build_headless_platform(scale: f64) -> Headless {
    let mut capabilities = PlatformCapabilities::none();
    capabilities.window_controls = true;
    capabilities.layer_surfaces = true;
    capabilities.native_popup_surfaces = true;
    capabilities.focus_grab = true;
    capabilities.session_lock = true;
    capabilities.clipboard_formats = vec![
        ClipboardFormat::Text,
        ClipboardFormat::Image,
        ClipboardFormat::FileSelection,
    ];
    let physical = Size::new(
        DevicePx((DEFAULT_MONITOR_LOGICAL_WIDTH * scale).round().max(1.0) as f32),
        DevicePx((DEFAULT_MONITOR_LOGICAL_HEIGHT * scale).round().max(1.0) as f32),
    );
    let mut monitor = MonitorInfo::new(Point::new(DevicePx(0.0), DevicePx(0.0)), physical, scale)
        .with_logical_size(Size::new(
            CssPx(DEFAULT_MONITOR_LOGICAL_WIDTH as f32),
            CssPx(DEFAULT_MONITOR_LOGICAL_HEIGHT as f32),
        ))
        .with_name("HEADLESS-1")
        .with_refresh_rate_millihertz(60_000);
    monitor.id = Some(MonitorId::new(1));
    Headless::new()
        .with_capabilities(capabilities)
        .with_monitors(vec![monitor])
}

fn sync_virtual_clock(platform: &Headless, last_wall: &mut Instant) {
    let now = Instant::now();
    let delta = now.saturating_duration_since(*last_wall);
    *last_wall = now;
    if !delta.is_zero() {
        platform.virtual_clock().advance(delta);
    }
}

fn drain_wakes(app: &mut Application, cx: &HeadlessCx<'_>, platform: &Headless, last_wall: &mut Instant) {
    for _ in 0..MAX_SETTLE_PASSES_PER_TURN {
        if cx.is_exiting() {
            break;
        }
        let wakes = platform.drain_wakes();
        if wakes.is_empty() {
            break;
        }
        sync_virtual_clock(platform, last_wall);
        for reason in wakes {
            app.wake(cx, reason);
            if cx.is_exiting() {
                break;
            }
        }
    }
}

/// Runs `app` on an offscreen [`Headless`] platform using wall-clock [`Condvar`] parking.
pub(crate) fn run(mut app: Application, scale: f64, pure_shell: bool) -> Result<(), Box<dyn Error>> {
    let platform = build_headless_platform(scale);
    let signal = Arc::new(ParkSignal::default());
    let waker: Arc<dyn Waker> = Arc::new(NotifyingWaker {
        inner: platform.waker(),
        signal: Arc::clone(&signal),
    });
    platform
        .memory_clipboard()
        .attach_waker(Arc::clone(&waker));

    let cx = HeadlessCx {
        platform: &platform,
        waker,
        signal: &signal,
        scale,
    };

    let mut last_wall = Instant::now();
    app.surfaces_available(&cx);

    while !cx.is_exiting() {
        signal.clear();
        sync_virtual_clock(&platform, &mut last_wall);

        for _ in 0..MAX_SETTLE_PASSES_PER_TURN {
            if cx.is_exiting() {
                break;
            }
            drain_wakes(&mut app, &cx, &platform, &mut last_wall);
            if cx.is_exiting() {
                break;
            }

            let mut drew = false;
            for surface in platform.offscreens() {
                if surface.take_pending_redraw() {
                    drew = true;
                    sync_virtual_clock(&platform, &mut last_wall);
                    app.surface_event(
                        &cx,
                        Surface::id(surface.as_ref()),
                        SurfaceEvent::RedrawRequested,
                    );
                    drain_wakes(&mut app, &cx, &platform, &mut last_wall);
                    if cx.is_exiting() {
                        break;
                    }
                }
            }

            let serviced_captures = app.service_node_captures(&cx, Some(&platform));
            let pending_redraw = platform
                .offscreens()
                .iter()
                .any(|surface| surface.has_pending_redraw());
            if !drew && !serviced_captures && !platform.has_pending_wakes() && !pending_redraw {
                break;
            }
        }

        if cx.is_exiting() {
            break;
        }
        if !pure_shell && app.native.windows().is_empty() {
            cx.request_exit();
            break;
        }

        sync_virtual_clock(&platform, &mut last_wall);
        let policy = app.idle(&cx);
        let has_work = || {
            cx.is_exiting()
                || platform.has_pending_wakes()
                || platform
                    .offscreens()
                    .iter()
                    .any(|surface| surface.has_pending_redraw())
        };
        if has_work() {
            continue;
        }

        match policy {
            IdlePolicy::Spin => {
                std::thread::yield_now();
            }
            IdlePolicy::Block => {
                signal.wait(has_work);
            }
            IdlePolicy::BlockUntil(deadline) => {
                sync_virtual_clock(&platform, &mut last_wall);
                let now_virtual = platform.virtual_clock().now();
                if now_virtual < deadline {
                    let wait = deadline.saturating_duration_since(now_virtual);
                    signal.wait_timeout(wait, has_work);
                }
                sync_virtual_clock(&platform, &mut last_wall);
                if !cx.is_exiting() && platform.virtual_clock().now() >= deadline {
                    app.deadline_reached(&cx);
                }
            }
            _ => {
                signal.wait_timeout(Duration::from_millis(16), has_work);
            }
        }
    }

    app.shutting_down(&cx);
    Ok(())
}
