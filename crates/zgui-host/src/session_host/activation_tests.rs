//! Seam 1 verification for gesture-bound `requestActivationToken`,
//! `NativeEvent.modifiers.{capsLock, numLock}`, `getCapsLock()`, and `subscribeCapsLock()`.

use super::*;
use crate::{
    package::{Capabilities, Package},
    session::{ResourceCounts, SessionModule},
    test_package::{Fixture, capture_app, no_retry},
};
use js_runtime::{PendingException, v8, v8_helpers};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zgui::{
    geom::{Css, CssPx, Device, DevicePx, Point, Scale, Size},
    platform::{
        ActivationToken, ActivationTokenSerial, ActivationTokenSerials, AppHandler, Clipboard,
        Clock, ColorScheme, CursorStyle, Decorations, FocusGrabId, FullscreenMode, IdlePolicy,
        InputGrant, InputSerial, MonitorId, MonitorInfo, OutboundDragPayload,
        PendingActivationToken, PlatformCapabilities, PlatformCx, PlatformError, ScrollSettings,
        SessionLockState as PlatformLockState, Surface, SurfaceAttributes, SurfaceEvent, SurfaceId,
        SurfaceRole, TextInput, WakeReason, Waker,
    },
    prelude::IntoView,
    vocab::{
        ImeEvent, Key, KeyEvent, KeyState, Modifiers, NamedKey, PhysicalKey, PointerAction,
        PointerButton, PointerEvent,
    },
};

#[derive(Clone, Debug)]
struct MintRecord {
    serial: ActivationTokenSerial,
    surface: SurfaceId,
    grant: InputGrant,
    app_id: Option<String>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
struct MintLog {
    serials: Arc<ActivationTokenSerials>,
    records: Arc<Mutex<Vec<MintRecord>>>,
}

impl MintLog {
    fn take_records(&self) -> Vec<MintRecord> {
        std::mem::take(&mut *self.records.lock().expect("mint records lock"))
    }
}

struct GrantingSurface {
    inner: Arc<dyn Surface>,
    is_lock: bool,
    log: MintLog,
}

impl Surface for GrantingSurface {
    fn id(&self) -> SurfaceId { self.inner.id() }
    fn size(&self) -> Size<DevicePx, Device> { self.inner.size() }
    fn scale_factor(&self) -> f64 { self.inner.scale_factor() }
    fn request_size(&self, size: Size<CssPx, Css>) -> Option<Size<DevicePx, Device>> { self.inner.request_size(size) }
    fn set_min_size(&self, size: Option<Size<CssPx, Css>>) { self.inner.set_min_size(size) }
    fn set_max_size(&self, size: Option<Size<CssPx, Css>>) { self.inner.set_max_size(size) }
    fn request_redraw(&self) { self.inner.request_redraw() }
    fn pre_present_notify(&self) { self.inner.pre_present_notify() }
    fn set_title(&self, title: &str) { self.inner.set_title(title) }
    fn set_visible(&self, visible: bool) { self.inner.set_visible(visible) }
    fn set_decorations(&self, decorations: Decorations) { self.inner.set_decorations(decorations) }
    fn set_resizable(&self, resizable: bool) { self.inner.set_resizable(resizable) }
    fn set_maximized(&self, maximized: bool) { self.inner.set_maximized(maximized) }
    fn set_minimized(&self, minimized: bool) { self.inner.set_minimized(minimized) }
    fn set_fullscreen(&self, mode: Option<FullscreenMode>) { self.inner.set_fullscreen(mode) }
    fn set_cursor(&self, cursor: CursorStyle) { self.inner.set_cursor(cursor) }
    fn set_text_input(&self, state: Option<TextInput>) { self.inner.set_text_input(state) }
    fn push_a11y_update(&self, build: &mut dyn FnMut() -> accesskit::TreeUpdate) { self.inner.push_a11y_update(build) }
    fn popup_dismissed(&self) -> bool { self.inner.popup_dismissed() }
    fn begin_outbound_drag(&self, payload: OutboundDragPayload) -> Result<(), PlatformError> { self.inner.begin_outbound_drag(payload) }
    fn cancel_outbound_drag(&self) { self.inner.cancel_outbound_drag() }
    fn request_activation_token(&self, grant: InputGrant, app_id: Option<&str>) -> Option<PendingActivationToken> {
        if self.is_lock || self.inner.popup_dismissed() || grant.surface() != self.inner.id() {
            return None;
        }
        let serial = self.log.serials.take();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.log.records.lock().expect("mint records lock").push(MintRecord {
            serial, surface: self.inner.id(), grant, app_id: app_id.map(ToOwned::to_owned),
            cancelled: Arc::clone(&cancelled),
        });
        Some(PendingActivationToken::new(serial, Some(Arc::new(move || cancelled.store(true, Ordering::Relaxed)))))
    }
}

struct GrantingPlatform {
    headless: zgui_platform_headless::Headless,
    surfaces: Mutex<HashMap<SurfaceId, Arc<GrantingSurface>>>,
    log: MintLog,
}

impl GrantingPlatform {
    fn new() -> Self {
        let mut caps = PlatformCapabilities::none();
        caps.window_controls = true;
        caps.layer_surfaces = true;
        caps.native_popup_surfaces = true;
        caps.input_regions = true;
        caps.session_lock = true;
        caps.drag_source = true;
        let mut m = MonitorInfo::new(Point::new(DevicePx(0.0), DevicePx(0.0)), Size::new(DevicePx(1920.0), DevicePx(1080.0)), 1.0);
        m.id = Some(MonitorId::new(1));
        m.name = Some("DP-1".into());
        Self {
            headless: zgui_platform_headless::Headless::new().with_capabilities(caps).with_monitors(vec![m]),
            surfaces: Mutex::new(HashMap::new()),
            log: MintLog::default(),
        }
    }
    fn wrap(&self, inner: Arc<dyn Surface>, is_lock: bool) -> Arc<dyn Surface> {
        let mut map = self.surfaces.lock().unwrap();
        let entry = map.entry(inner.id()).or_insert_with(|| Arc::new(GrantingSurface { inner, is_lock, log: self.log.clone() }));
        Arc::clone(entry) as Arc<dyn Surface>
    }
}

impl PlatformCx for GrantingPlatform {
    fn create_surface(&self, attributes: &SurfaceAttributes) -> Result<Arc<dyn Surface>, PlatformError> {
        Ok(self.wrap(self.headless.create_surface(attributes)?, matches!(attributes.role, SurfaceRole::Lock(_))))
    }
    fn destroy_surface(&self, id: SurfaceId) {
        self.headless.destroy_surface(id);
        self.surfaces.lock().unwrap().retain(|&sid, _| self.headless.surface(sid).is_some());
    }
    fn surface(&self, id: SurfaceId) -> Option<Arc<dyn Surface>> { Some(self.wrap(self.headless.surface(id)?, false)) }
    fn surfaces(&self) -> Vec<Arc<dyn Surface>> { self.headless.surfaces().into_iter().map(|s| self.wrap(s, false)).collect() }
    fn monitors(&self) -> Vec<MonitorInfo> { self.headless.monitors() }
    fn monitors_generation(&self) -> Option<u64> { self.headless.monitors_generation() }
    fn primary_monitor(&self) -> Option<MonitorInfo> { self.headless.primary_monitor() }
    fn create_focus_grab(&self) -> Option<FocusGrabId> { self.headless.create_focus_grab() }
    fn set_focus_grab(&self, grab: FocusGrabId, surfaces: &[SurfaceId]) { self.headless.set_focus_grab(grab, surfaces) }
    fn destroy_focus_grab(&self, grab: FocusGrabId) { self.headless.destroy_focus_grab(grab) }
    fn lock_session(&self) -> Result<(), PlatformError> { self.headless.lock_session() }
    fn request_session_lock(&self) -> Result<(), PlatformError> { self.headless.request_session_lock() }
    fn session_lock_state(&self) -> PlatformLockState { self.headless.session_lock_state() }
    fn unlock_session(&self) { self.headless.unlock_session() }
    fn try_unlock_session(&self) -> Result<(), PlatformError> { self.headless.try_unlock_session() }
    fn color_scheme(&self) -> Option<ColorScheme> { self.headless.color_scheme() }
    fn clipboard(&self) -> &dyn Clipboard { self.headless.clipboard() }
    fn capabilities(&self) -> &PlatformCapabilities { self.headless.capabilities() }
    fn scroll_settings(&self) -> ScrollSettings { self.headless.scroll_settings() }
    fn clock(&self) -> Arc<dyn Clock> { self.headless.clock() }
    fn waker(&self) -> Arc<dyn Waker> { self.headless.waker() }
    fn request_exit(&self) { self.headless.request_exit() }
    fn is_exiting(&self) -> bool { self.headless.is_exiting() }
}

struct ActivationRig {
    host: SessionHost,
    runtime: zgui::runtime::Runtime,
    cx: GrantingPlatform,
}

impl ActivationRig {
    fn primary(package: Rc<Package>) -> Self {
        let pending = Rc::new(RefCell::new(Vec::new()));
        let roots = pending.clone();
        let fonts = zgui::app::Fonts::shipped_only();
        let mut runtime = capture_app().with_size(400.0, 300.0)
            .into_handler(move |cx| { zgui::reactive::provide_context(fonts.clone()); Box::new(Root(roots.clone()).build(cx)) })
            .unwrap();
        let cx = GrantingPlatform::new();
        runtime.surfaces_available(&cx);
        let mut host = SessionHost::new(pending, SessionModule::package(package),
            SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()), RecoveryPolicy::Propagate, SurfaceOpacity::Transparent);
        let monitors = Monitor::snapshot(&cx.monitors());
        host.set_monitor_snapshot(&monitors);
        host.attach(&mut RuntimeSurface::new(&mut runtime, &cx, ImageChoice::PackageOnly), cx.waker(), no_retry()).unwrap();
        let mut rig = Self { host, runtime, cx };
        rig.settle();
        rig
    }

    fn pure_shell(package: Rc<Package>) -> Self {
        let fonts = zgui::app::Fonts::shipped_only();
        let mut runtime = capture_app().without_primary_window().with_exit_policy(zgui::runtime::ExitPolicy::Explicit)
            .into_handler(move |cx| { zgui::reactive::provide_context(fonts.clone()); Box::new(zgui::elements::column().into_view().build(cx)) })
            .unwrap();
        let cx = GrantingPlatform::new();
        runtime.surfaces_available(&cx);
        let mut host = SessionHost::new(Rc::default(), SessionModule::package(package),
            SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()), RecoveryPolicy::Propagate, SurfaceOpacity::Transparent);
        host.set_pure_shell(zgui::app::Fonts::shipped_only());
        let monitors = Monitor::snapshot(&cx.monitors());
        host.set_monitor_snapshot(&monitors);
        host.shell_turn(&mut runtime, &cx, ImageChoice::PackageOnly, &monitors, &no_retry()).unwrap();
        let mut rig = Self { host, runtime, cx };
        rig.settle();
        rig
    }

    fn session(&self) -> Rc<Session> { self.host.sessions().next().unwrap().clone() }
    fn surface_id(&self, name: &str) -> SurfaceId {
        self.session().mount_regions().into_iter().find(|(r, _)| r == name).unwrap().1.surface
    }
    fn redraw_all(&mut self) {
        let ids: Vec<_> = self.runtime.windows().iter().map(|w| w.surface().id()).collect();
        for id in ids { self.host.surface_event(&mut self.runtime, &self.cx, id, SurfaceEvent::RedrawRequested).unwrap(); }
    }
    fn settle(&mut self) {
        let monitors = Monitor::snapshot(&self.cx.monitors());
        let _ = self.host.turn(&mut self.runtime, &self.cx, ImageChoice::PackageOnly, &monitors, &no_retry());
        self.redraw_all();
        loop {
            let wakes = self.cx.headless.drain_wakes();
            if wakes.is_empty() { break; }
            for reason in wakes {
                match reason {
                    WakeReason::ActivationToken { serial, token } => self.host.resolve_activation_token(serial, token),
                    WakeReason::ClipboardRead { serial, result } => {
                        if let Err(result) = self.host.resolve_clipboard_read(serial, result) {
                            self.runtime.wake(&self.cx, WakeReason::ClipboardRead { serial, result });
                        }
                    }
                    other => self.runtime.wake(&self.cx, other),
                }
            }
            let _ = self.host.turn(&mut self.runtime, &self.cx, ImageChoice::PackageOnly, &monitors, &no_retry());
        }
        self.redraw_all();
    }
    fn send(&mut self, surface: SurfaceId, event: SurfaceEvent) {
        self.host.surface_event(&mut self.runtime, &self.cx, surface, event).unwrap();
    }
    fn center_of_class(&self, surface: SurfaceId, class: &str) -> Point<CssPx, Css> {
        let w = self.runtime.windows().iter().find(|w| w.surface().id() == surface).unwrap();
        let b = w.box_with_class(class).unwrap();
        let device: Point<DevicePx, Device> = Point::new(DevicePx(b.origin.x.0 + b.size.width.0 * 0.5), DevicePx(b.origin.y.0 + b.size.height.0 * 0.5));
        device * Scale::<Css, Device>::new(w.surface().scale_factor() as f32).invert()
    }
    fn click_with_grant(&mut self, surface: SurfaceId, class: &str, serial: u32) {
        let pos = self.center_of_class(surface, class);
        let ts = self.cx.clock().timestamp();
        self.send(surface, SurfaceEvent::Pointer { action: PointerAction::Moved, event: PointerEvent::mouse(pos), modifiers: Modifiers::NONE, timestamp: ts });
        self.send(surface, SurfaceEvent::InputGrant(InputGrant::new(1, surface, InputSerial::new(serial))));
        self.send(surface, SurfaceEvent::Pointer { action: PointerAction::Pressed, event: PointerEvent::mouse(pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
        self.send(surface, SurfaceEvent::Pointer { action: PointerAction::Released, event: PointerEvent::mouse(pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
        self.settle();
    }
    fn key_with_grant(&mut self, surface: SurfaceId, key: Key, serial: Option<u32>, repeat: bool, modifiers: Modifiers) {
        let ts = self.cx.clock().timestamp();
        if let Some(raw) = serial { self.send(surface, SurfaceEvent::InputGrant(InputGrant::new(1, surface, InputSerial::new(raw)))); }
        let make = |k: &Key| match k {
            Key::Named(n) => KeyEvent::named(*n, PhysicalKey::Unidentified(0)),
            Key::Character(c) => KeyEvent::character(c.clone()),
            _ => unreachable!(),
        };
        let mut down = make(&key); down.repeat = repeat;
        self.send(surface, SurfaceEvent::Key { state: KeyState::Pressed, event: down, modifiers, timestamp: ts });
        self.send(surface, SurfaceEvent::Key { state: KeyState::Released, event: make(&key), modifiers, timestamp: ts });
        self.settle();
    }
    fn report_json(&self, surface: SurfaceId, class: &str) -> serde_json::Value {
        let w = self.runtime.windows().iter().find(|w| w.surface().id() == surface).unwrap();
        let node = w.nodes_with_class(class)[0];
        serde_json::from_str(&self.session().region_for_surface(surface).unwrap().region.dom.text_content(node)).unwrap()
    }
}

impl Drop for ActivationRig {
    fn drop(&mut self) {
        let mut surface = RuntimeSurface::new(&mut self.runtime, &self.cx, ImageChoice::PackageOnly);
        self.host.stop(&mut surface);
        self.runtime.shutting_down(&self.cx);
        zgui::reactive::shutdown();
    }
}

#[test]
fn headless_degrades_to_null_immediately_without_scheduling_timers() {
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        let settled = 'unset';
        export function mount(root) {
            const btn = __zgui.createElement('control');
            __zgui.setProperty(btn, 'class', 'act-btn');
            __zgui.setProperty(btn, 'onClick', () => {
                __zguiShell.requestActivationToken({ appId: 'org.gnome.Calculator' }).then(tok => { settled = String(tok); });
            });
            __zgui.insertNode(root, btn, null);
            return () => __zgui.clearRoot(root);
        }
        export function assertNull() { if (settled !== 'null') throw Error('got ' + settled); }
    "#, ".act-btn { width: 80px; height: 32px; }");
    let pending = Rc::new(RefCell::new(Vec::new()));
    let roots = pending.clone();
    let fonts = zgui::app::Fonts::shipped_only();
    let mut runtime = capture_app().with_size(200.0, 120.0)
        .into_handler(move |cx| { zgui::reactive::provide_context(fonts.clone()); Box::new(Root(roots.clone()).build(cx)) }).unwrap();
    let cx = zgui_platform_headless::Headless::new();
    runtime.surfaces_available(&cx);
    let mut host = SessionHost::new(pending, SessionModule::package(fixture.package()),
        SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()), RecoveryPolicy::Propagate, SurfaceOpacity::Opaque);
    host.attach(&mut RuntimeSurface::new(&mut runtime, &cx, ImageChoice::PackageOnly), cx.waker(), no_retry()).unwrap();
    let surface = runtime.windows()[0].surface().id();
    host.surface_event(&mut runtime, &cx, surface, SurfaceEvent::RedrawRequested).unwrap();
    let idle_before = runtime.idle(&cx);
    let now = cx.clock().now();
    let ts = cx.clock().timestamp();
    let pos = Point::new(CssPx(20.0), CssPx(16.0));
    host.surface_event(&mut runtime, &cx, surface, SurfaceEvent::InputGrant(InputGrant::new(1, surface, InputSerial::new(55)))).unwrap();
    for action in [PointerAction::Pressed, PointerAction::Released] {
        host.surface_event(&mut runtime, &cx, surface, SurfaceEvent::Pointer { action, event: PointerEvent::mouse(pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts }).unwrap();
    }
    let _ = host.turn(&mut runtime, &cx, ImageChoice::PackageOnly, &[], &no_retry());
    host.surface_event(&mut runtime, &cx, surface, SurfaceEvent::RedrawRequested).unwrap();
    let idle_after = runtime.idle(&cx);
    assert_ne!(idle_after, IdlePolicy::BlockUntil(now + Duration::from_millis(500)));
    assert_eq!(idle_after, idle_before);
    host.sessions().next().unwrap().invoke("assertNull").unwrap();
    host.stop(&mut RuntimeSurface::new(&mut runtime, &cx, ImageChoice::PackageOnly));
    runtime.shutting_down(&cx);
    zgui::reactive::shutdown();
}

#[test]
fn raw_js_minting_validates_options_enforces_single_use_and_tracks_caps_lock() {
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        export function mount(root) {
            const results = [];
            let syncErrors = 0;
            for (const bad of [null, 42, [], () => {}, { appId: 123 }, { appId: "bad\napp" }, { appId: "x".repeat(257) }]) {
                try { __zguiShell.requestActivationToken(bad); } catch (e) { if (e instanceof TypeError) syncErrors++; }
            }
            let capsSub = __zgui.getCapsLock();
            const unsub = __zgui.subscribeCapsLock(v => { capsSub = v; sync(); });
            const out = __zgui.createElement('text');
            __zgui.setProperty(out, 'class', 'report');
            const txt = __zgui.createTextNode('');
            __zgui.insertNode(out, txt, null);
            const sync = () => __zgui.replaceText(txt, JSON.stringify({ syncErrors, capsSub, capsNow: __zgui.getCapsLock(), results }));
            const rec = (tag, p) => p.then(t => { results.push(`${tag}:${t ?? 'null'}`); sync(); });

            const btn = __zgui.createElement('control');
            __zgui.setProperty(btn, 'class', 'btn');
            __zgui.setProperty(btn, 'tabIndex', 0);
            __zgui.setProperty(btn, 'onClick', () => {
                rec('b1', __zguiShell.requestActivationToken({ appId: 'org.mozilla.firefox' }));
                rec('b2', __zguiShell.requestActivationToken({ appId: 'org.mozilla.firefox' }));
            });
            __zgui.setProperty(btn, 'onKeyDown', ev => {
                if (ev.key === 'Enter') rec('enter', __zguiShell.requestActivationToken({ appId: '' }));
            });
            __zgui.insertNode(root, btn, null);
            __zgui.insertNode(root, out, null);
            sync();
            return () => { unsub(); __zgui.clearRoot(root); };
        }
    "#, ".btn { width: 80px; height: 28px; }");
    let mut rig = ActivationRig::primary(fixture.package());
    let main = rig.surface_id("main");
    let init = rig.report_json(main, "report");
    assert_eq!((init["syncErrors"].as_u64(), init["capsSub"].as_bool(), init["capsNow"].as_bool()), (Some(7), Some(false), Some(false)));

    rig.click_with_grant(main, "btn", 13);
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 1);
    assert_eq!((recs[0].grant.serial().raw(), recs[0].app_id.as_deref()), (13, Some("org.mozilla.firefox")));
    rig.host.resolve_activation_token(recs[0].serial, ActivationToken::new("tok-click"));
    rig.settle();

    rig.key_with_grant(main, Key::Named(NamedKey::Enter), Some(14), false, Modifiers::NONE);
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 1);
    assert_eq!((recs[0].grant.serial().raw(), recs[0].app_id.as_deref()), (14, None));
    rig.host.resolve_activation_token(recs[0].serial, ActivationToken::new("tok-enter"));
    rig.send(main, SurfaceEvent::ModifiersChanged(Modifiers::CAPS_LOCK));
    rig.settle();

    let report = rig.report_json(main, "report");
    assert_eq!((report["capsSub"].as_bool(), report["capsNow"].as_bool()), (Some(true), Some(true)));
    // Enter on focused <control> triggers onKeyDown (consumes grant -> tok-enter) and synthesized onClick (grant exhausted -> null).
    assert_eq!(report["results"], serde_json::json!(["b2:null", "b1:tok-click", "b1:null", "b2:null", "enter:tok-enter"]));
}

#[test]
fn revocations_denials_interleaved_surfaces_timeout_lock_and_pure_shell_teardown() {
    // 1. Staged candidate mount denies requestActivationToken during mount().
    let staged = Fixture::new(r#"
        export const hostApiVersion = 1;
        let mountToken = 'unset';
        export function mount(root) {
            __zguiShell.requestActivationToken().then(t => { mountToken = String(t); });
            return () => __zgui.clearRoot(root);
        }
        export function checkStaged() { if (mountToken !== 'null') throw Error(mountToken); }
    "#, "");
    {
        let rig = ActivationRig::primary(staged.package());
        assert!(rig.cx.log.take_records().is_empty());
        rig.session().invoke("checkStaged").unwrap();
    }

    // 2. Pure-shell multi-surface interleaved batches, drag/cancel/repeat/IME denial, 500ms timeout,
    // mid-flight & pre-existing SessionLock revocation, and same-turn popup close + clean retirement.
    let shell_src = r#"
        export const hostApiVersion = 1;
        const log = [];
        let popId = null, dragMode = 'none', syncBarLog = null;
        const pushLog = e => { log.push(e); if (syncBarLog) syncBarLog(); };
        export function setDrag(m) { dragMode = m; }
        export function clearLog() { log.length = 0; if (syncBarLog) syncBarLog(); }
        export function outsideGestureCall() { __zguiShell.requestActivationToken().then(t => pushLog('outside:' + t)); }
        export function mount() {
            __zguiShell.openLayer('bar', {
                layer: 'top', anchor: ['top', 'left'], width: 200, height: 48,
                margin: { top: 0, right: 0, bottom: 0, left: 0 }, exclusiveZone: 0, keyboard: 'on-demand',
            }, (root, bridge) => {
                const btn = bridge.createElement('control');
                bridge.setProperty(btn, 'class', 'bar-btn');
                bridge.setProperty(btn, 'tabIndex', 0);
                bridge.setProperty(btn, 'onPointerDown', () => {
                    if (dragMode === 'internal') {
                        const h = __zguiDnd.startInternalDrag(btn, { types: ['text/plain'], payload: 'x' });
                        __zguiShell.requestActivationToken().then(t => pushLog('drag:' + t));
                        h.cancel();
                    } else if (dragMode === 'outbound') {
                        const h = __zguiDnd.startOutboundDrag(btn, { items: [{ mime: 'text/plain', data: 'x' }] });
                        __zguiShell.requestActivationToken().then(t => pushLog('drag:' + t));
                        h.cancel();
                    }
                });
                bridge.setProperty(btn, 'onClick', () => {
                    if (dragMode !== 'none') return;
                    __zguiShell.requestActivationToken({ appId: 'bar.app' }).then(t => pushLog('bar-click:' + t));
                    Promise.resolve().then(() => __zguiShell.requestActivationToken().then(t => pushLog('post-await:' + t)));
                    setTimeout(() => __zguiShell.requestActivationToken().then(t => pushLog('timeout-cb:' + t)), 0);
                });
                bridge.setProperty(btn, 'onKeyDown', ev => {
                    __zguiShell.requestActivationToken({ appId: 'key.app' }).then(
                        t => pushLog(`key(${ev.repeat},${ev.isComposing},${ev.modifiers.capsLock},${ev.modifiers.numLock}):${t}`)
                    );
                });
                const out = bridge.createElement('text');
                bridge.setProperty(out, 'class', 'log-node');
                const txt = bridge.createTextNode('[]');
                bridge.insertNode(out, txt, null);
                const mySync = () => bridge.replaceText(txt, JSON.stringify(log));
                syncBarLog = mySync;
                bridge.insertNode(root, btn, null);
                bridge.insertNode(root, out, null);
                return () => { if (syncBarLog === mySync) syncBarLog = null; bridge.clearRoot(root); };
            });
            popId = __zguiShell.openPopup('launcher', {
                parent: 'bar', width: 120, height: 80, anchorRect: { x: 4, y: 4, width: 24, height: 24 },
                offset: { x: 0, y: 0 }, anchor: 'bottom-left', gravity: 'bottom-right',
                grab: false, slide: true, flip: true, resize: false, reactive: false,
                geometryInsets: { top: 0, right: 0, bottom: 0, left: 0 },
            }, (root, bridge) => {
                for (const [cls, fn] of [
                    ['pop-btn', () => __zguiShell.requestActivationToken({ appId: 'pop.app' }).then(t => pushLog('pop-click:' + t))],
                    ['pop-close-btn', () => { __zguiShell.requestActivationToken({ appId: 'closing.app' }).then(t => pushLog('closing:' + t)); __zguiShell.closePopup(popId); }],
                ]) {
                    const el = bridge.createElement('control');
                    bridge.setProperty(el, 'class', cls);
                    bridge.setProperty(el, 'onClick', fn);
                    bridge.insertNode(root, el, null);
                }
                return () => bridge.clearRoot(root);
            }, () => {});
            return () => {};
        }
    "#;
    let pkg = Fixture::new(shell_src, ".bar-btn,.pop-btn,.pop-close-btn { width: 80px; height: 24px; }")
        .with_capabilities(Capabilities { shell_surfaces: true, session_lock: true, ..Default::default() });
    let mut rig = ActivationRig::pure_shell(pkg.package());
    let (bar, pop) = (rig.surface_id("bar"), rig.surface_id("launcher"));

    // Outside gesture -> null.
    rig.session().invoke("outsideGestureCall").unwrap();
    rig.settle();
    assert_eq!(rig.report_json(bar, "log-node"), serde_json::json!(["outside:null"]));
    rig.session().invoke("clearLog").unwrap();

    // Interleaved multi-surface batch -> 2 independent tokens; one resolves, one times out at 500ms.
    let (bar_pos, pop_pos, ts) = (rig.center_of_class(bar, "bar-btn"), rig.center_of_class(pop, "pop-btn"), rig.cx.clock().timestamp());
    rig.send(bar, SurfaceEvent::InputGrant(InputGrant::new(1, bar, InputSerial::new(201))));
    rig.send(bar, SurfaceEvent::Pointer { action: PointerAction::Pressed, event: PointerEvent::mouse(bar_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.send(pop, SurfaceEvent::InputGrant(InputGrant::new(1, pop, InputSerial::new(202))));
    rig.send(pop, SurfaceEvent::Pointer { action: PointerAction::Pressed, event: PointerEvent::mouse(pop_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.send(bar, SurfaceEvent::Pointer { action: PointerAction::Released, event: PointerEvent::mouse(bar_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.send(pop, SurfaceEvent::Pointer { action: PointerAction::Released, event: PointerEvent::mouse(pop_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.settle();
    rig.cx.headless.virtual_clock().advance(Duration::from_millis(10));
    rig.runtime.deadline_reached(&rig.cx);
    rig.settle();
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 2);
    assert_eq!((recs[0].surface, recs[0].grant.serial().raw()), (bar, 201));
    assert_eq!((recs[1].surface, recs[1].grant.serial().raw()), (pop, 202));
    rig.host.resolve_activation_token(recs[0].serial, ActivationToken::new("tok-bar-201"));
    rig.settle();
    rig.cx.headless.virtual_clock().advance(Duration::from_millis(500));
    rig.runtime.deadline_reached(&rig.cx);
    rig.settle();
    assert!(!recs[0].cancelled.load(Ordering::Relaxed) && recs[1].cancelled.load(Ordering::Relaxed));
    let entries: Vec<String> = serde_json::from_value(rig.report_json(bar, "log-node")).unwrap();
    for expected in ["post-await:null", "timeout-cb:null", "bar-click:tok-bar-201", "pop-click:null"] {
        assert!(entries.contains(&expected.to_owned()), "missing {expected} in {entries:?}");
    }
    rig.session().invoke("clearLog").unwrap();

    // CancelPressGrants + internal/outbound drag consume and revoke the active gesture grant.
    rig.send(bar, SurfaceEvent::InputGrant(InputGrant::new(1, bar, InputSerial::new(203))));
    rig.send(bar, SurfaceEvent::Pointer { action: PointerAction::Pressed, event: PointerEvent::mouse(bar_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.send(bar, SurfaceEvent::CancelPressGrants);
    rig.send(bar, SurfaceEvent::Pointer { action: PointerAction::Released, event: PointerEvent::mouse(bar_pos).with_button(PointerButton::Primary), modifiers: Modifiers::NONE, timestamp: ts });
    rig.settle();
    assert!(rig.cx.log.take_records().is_empty());
    let session = rig.session();
    let set_drag = |mode: &str| {
        session.engine.borrow_mut().as_mut().unwrap().with_module(|s, module| {
            let set = crate::session::module_function(s, module, "setDrag")?;
            let mode = v8_helpers::alloc_string(s, mode)?;
            let receiver = v8::undefined(s);
            set.call(s, receiver.into(), &[mode.into()]).ok_or(PendingException)?;
            Ok(())
        }).unwrap();
    };
    for mode in ["internal", "outbound"] {
        set_drag(mode);
        if mode == "outbound" { rig.cx.headless.offscreen(bar).unwrap().set_live_press(true); }
        rig.click_with_grant(bar, "bar-btn", 204);
        if mode == "outbound" { rig.cx.headless.offscreen(bar).unwrap().set_live_press(false); }
        assert!(rig.cx.log.take_records().is_empty(), "{mode} drag must revoke grant");
    }
    set_drag("none");

    // Focus bar-btn, test queue-time CapsLock/NumLock snapshot, repeat denial, and IME preedit denial.
    rig.click_with_grant(bar, "bar-btn", 206);
    for r in rig.cx.log.take_records() { rig.host.resolve_activation_token(r.serial, ActivationToken::new("focus")); }
    rig.settle();
    rig.session().invoke("clearLog").unwrap();
    rig.send(bar, SurfaceEvent::ModifiersChanged(Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK));
    rig.send(bar, SurfaceEvent::InputGrant(InputGrant::new(1, bar, InputSerial::new(207))));
    rig.send(bar, SurfaceEvent::Key { state: KeyState::Pressed, event: KeyEvent::character("a"), modifiers: Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK, timestamp: ts });
    rig.send(bar, SurfaceEvent::ModifiersChanged(Modifiers::NONE));
    rig.settle();
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 1);
    rig.host.resolve_activation_token(recs[0].serial, ActivationToken::new("tok-key"));
    rig.settle();
    rig.key_with_grant(bar, Key::Character("a".into()), Some(208), true, Modifiers::NONE);
    rig.send(bar, SurfaceEvent::Ime(ImeEvent::Preedit { text: "ni".into(), cursor: Some(2..2) }));
    rig.key_with_grant(bar, Key::Character("n".into()), Some(209), false, Modifiers::NONE);
    rig.send(bar, SurfaceEvent::Ime(ImeEvent::Commit("ni".into())));
    rig.settle();
    assert!(rig.cx.log.take_records().is_empty());
    assert_eq!(rig.report_json(bar, "log-node"), serde_json::json!([
        "key(false,false,true,true):tok-key", "key(true,false,false,false):null", "key(false,true,false,false):null"
    ]));
    rig.session().invoke("clearLog").unwrap();

    // Mid-flight SessionLock cancels in-flight token -> null; pre-existing Pending lock denies new tokens.
    rig.click_with_grant(bar, "bar-btn", 210);
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 1);
    rig.cx.request_session_lock().unwrap();
    rig.settle();
    assert!(recs[0].cancelled.load(Ordering::Relaxed));
    rig.cx.try_unlock_session().unwrap();
    rig.settle();
    let bar = rig.surface_id("bar");
    let lock_log: Vec<String> = serde_json::from_value(rig.report_json(bar, "log-node")).unwrap();
    assert!(lock_log.contains(&"bar-click:null".to_owned()));
    rig.cx.headless.set_session_lock_decision(zgui_platform_headless::SessionLockDecision::Lock);
    rig.cx.lock_session().unwrap();
    rig.click_with_grant(bar, "bar-btn", 211);
    assert!(rig.cx.log.take_records().is_empty());
    rig.cx.headless.finish_lock();
    rig.settle();

    // Same-turn popup close preserves in-flight token until whole-session retirement, with zero leaks.
    let pop = rig.surface_id("launcher");
    rig.click_with_grant(pop, "pop-close-btn", 212);
    let recs = rig.cx.log.take_records();
    assert_eq!(recs.len(), 1);
    assert!(!recs[0].cancelled.load(Ordering::Relaxed));
    let session = rig.session();
    rig.host.stop(&mut RuntimeSurface::new(&mut rig.runtime, &rig.cx, ImageChoice::PackageOnly));
    assert!(recs[0].cancelled.load(Ordering::Relaxed));
    let retirement = session.retire();
    assert!(retirement.failure.is_none() && retirement.counts == ResourceCounts::default());
}
