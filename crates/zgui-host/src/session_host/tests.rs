use super::*;
use crate::{
    integration::{self, ExternalWake, IntegrationHarness},
    package::Capabilities,
    session::{ResourceCounts, SessionModule},
    test_package::{
        Fixture, SIMPLE_APP as SIMPLE, StubSessionSurface, capture_app, channel_waker,
        make_mount_region, no_retry,
    },
};
use js_runtime::{PendingException, v8, v8_helpers};
use std::{sync::mpsc, time::Duration};
use zgui::{
    geom::{DevicePx, Point, Size},
    platform::{AppHandler, MonitorInfo, PlatformCapabilities, PlatformCx, SurfaceEvent, SurfaceId, Waker},
    view::{IntoView, stub::StubHost},
};
use zgui_view_dom::DocumentDom;

struct Native {
    host: SessionHost,
    surface: StubSessionSurface,
    stub: Rc<StubHost>,
    region: MountRegion,
    waker: Arc<dyn Waker>,
    backend: Rc<DocumentDom>,
}

impl Native {
    fn new(recovery: RecoveryPolicy, module: SessionModule) -> Self {
        Self::with_policy(recovery, module, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()))
    }
    fn with_policy(recovery: RecoveryPolicy, module: SessionModule, policy: SessionPolicy) -> Self {
        let (backend, stub, region) = make_mount_region();
        let (waker, _wakes) = channel_waker();
        let surface = StubSessionSurface::new(region.document);
        let host = SessionHost::new(Rc::new(RefCell::new(vec![region.clone()])), module, policy, recovery, SurfaceOpacity::Transparent);
        Self { host, surface, stub, region, waker, backend }
    }
    fn attach(&mut self) {
        self.host.attach(&mut self.surface, self.waker.clone(), no_retry()).unwrap();
    }
    fn mount(&mut self, module: SessionModule) -> ReloadOutcome {
        self.host.mount_module(&mut self.surface, self.waker.clone(), self.region.document, module, &no_retry())
    }
    fn text(&self) -> String { self.region.dom.text_content(self.region.root_anchor.get()) }
    fn session(&self) -> Rc<Session> { self.host.session(self.region.document).expect("mounted session").clone() }
}

struct PrimaryApp {
    host: SessionHost,
    runtime: zgui::runtime::Runtime,
    cx: zgui_platform_headless::Headless,
    session: Rc<Session>,
}

impl PrimaryApp {
    fn new(package: &Fixture, policy: SessionPolicy) -> Self {
        let pending = Rc::new(RefCell::new(Vec::new()));
        let roots = pending.clone();
        let fonts = zgui::app::Fonts::shipped_only();
        let mut runtime = capture_app()
            .into_handler(move |cx| { zgui::reactive::provide_context(fonts.clone()); Box::new(Root(roots.clone()).build(cx)) })
            .unwrap();
        let cx = zgui_platform_headless::Headless::new();
        runtime.surfaces_available(&cx);
        let mut host = SessionHost::new(pending, SessionModule::package(package.package()), policy, RecoveryPolicy::Propagate, SurfaceOpacity::Opaque);
        host.attach(&mut RuntimeSurface::new(&mut runtime, &cx, ImageChoice::PackageOnly), cx.waker(), no_retry()).unwrap();
        let session = host.sessions().next().unwrap().clone();
        Self { host, runtime, cx, session }
    }
    fn event(&mut self, surface: SurfaceId, event: SurfaceEvent) -> SessionResult<()> {
        self.host.surface_event(&mut self.runtime, &self.cx, surface, event)
    }
    fn turn(&mut self) -> SessionResult<()> {
        self.host.shell_turn(&mut self.runtime, &self.cx, ImageChoice::PackageOnly, &[], &no_retry())
    }
    fn surface(&self, name: &str) -> SurfaceId {
        self.session.mount_regions().into_iter().find(|(r, _)| r == name).unwrap().1.surface
    }
}

struct PureShell {
    host: SessionHost,
    runtime: zgui::runtime::Runtime,
    cx: zgui_platform_headless::Headless,
    monitors: Vec<Monitor>,
}

impl PureShell {
    fn new(package: &Fixture, dev: bool, lock: bool) -> Self {
        let mut runtime = capture_app()
            .into_handler(|cx| Box::new(zgui::elements::column().into_view().build(cx))).unwrap();
        runtime.without_primary_surface();
        let cx = if lock {
            let mut caps = PlatformCapabilities::none();
            caps.session_lock = true;
            zgui_platform_headless::Headless::new().with_capabilities(caps).with_monitors(vec![
                MonitorInfo::new(Point::new(DevicePx(0.0), DevicePx(0.0)), Size::new(DevicePx(32.0), DevicePx(24.0)), 1.0).with_name("A"),
            ])
        } else {
            zgui_platform_headless::Headless::new()
        };
        runtime.surfaces_available(&cx);
        let monitors = Monitor::snapshot(&cx.monitors());
        let mut host = SessionHost::new(
            Rc::default(), SessionModule::package(package.package()),
            SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()),
            RecoveryPolicy::Propagate, SurfaceOpacity::Transparent,
        );
        host.set_pure_shell(zgui::app::Fonts::shipped_only());
        host.set_dev_state(dev);
        host.set_dev_banner_enabled(dev);
        let mut shell = Self { host, runtime, cx, monitors };
        for _ in 0..(if lock { 2 } else { 1 }) { shell.turn().unwrap(); }
        if lock { shell.assert_locked(); }
        shell
    }
    fn turn(&mut self) -> SessionResult<()> {
        self.host.shell_turn(&mut self.runtime, &self.cx, ImageChoice::PackageOnly, &self.monitors, &no_retry())
    }
    fn replace(&mut self, package: &Fixture) -> ReloadOutcome {
        self.host.replace_shell(&mut self.runtime, &self.cx, ImageChoice::PackageOnly, SessionModule::package(package.package()))
    }
    fn session(&self) -> Rc<Session> { self.host.sessions().next().unwrap().clone() }
    fn surface(&self, name: &str) -> SurfaceId {
        self.session().mount_regions().into_iter().find(|(r, _)| r == name).unwrap().1.surface
    }
    fn assert_locked(&self) {
        let lock = self.cx.session_lock_snapshot();
        assert_eq!((lock.state, lock.unlock_count), (SessionLockState::Locked, 0));
    }
}

const BAD_EVAL: &str = "throw Error('evaluation exploded');\nexport const hostApiVersion = 1;\nexport function mount() { return () => {}; }";
const BAD_MOUNT: &str = r#"
export const hostApiVersion = 1;
export function mount(root) {
    __zgui.insertNode(root, __zgui.createTextNode('partial'), null);
    setTimeout(() => {}, 60000);
    requestAnimationFrame(() => {});
    throw Error('mount exploded');
}
"#;
const LOCK_UI: &str = r#"
export const hostApiVersion = 1;
export function mount() {
    const lock = __zguiShell.requestSessionLock(() => {});
    __zguiShell.openLock('locker', 'A', () => () => {});
    return () => lock.unsubscribe();
}
"#;

fn lock_package(source: &str) -> Fixture {
    Fixture::new(source, "").with_capabilities(Capabilities { session_lock: true, shell_surfaces: true, ..Default::default() })
}

#[test]
fn rejected_candidates_preserve_active_session_styles_root_and_monotonic_generations() {
    let good = Fixture::new(SIMPLE, "text { color: red }");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(good.package()));
    native.attach();
    let active = native.session();
    let document = native.region.document;
    let good_build = good.package().manifest.build_id.clone();

    // Preflight eval, mount throw, bad CSS, unregistered font, @font-face, mount-generated invalid sheet, and root mutation.
    let bad_candidates = [
        Fixture::new(BAD_EVAL, "text { color: blue }"),
        Fixture::new(BAD_MOUNT, "text { color: blue }"),
        Fixture::new(SIMPLE, "text { color: definitely-not-a-color }"),
        Fixture::new(SIMPLE, "text { font-family: MisspelledAppSans }"),
        Fixture::new(SIMPLE, "@font-face { font-family: AppSans; src: url(font.ttf) }"),
        Fixture::new("export const hostApiVersion = 1; export function mount(root) { __zgui.installStylesheet('dyn', 'text { width: invalid }'); return () => __zgui.clearRoot(root); }", "text { color: blue }"),
        Fixture::new("export const hostApiVersion = 1; export function mount(root) { __zgui.setProperty(root, 'class', 'bad-root'); throw Error('root rejected'); }", ""),
    ];
    for candidate in &bad_candidates {
        let outcome = native.mount(SessionModule::package(candidate.package()));
        assert!(matches!(outcome, ReloadOutcome::Rejected(_)), "{outcome:?}");
        assert!(Rc::ptr_eq(&active, &native.session()));
        assert_eq!(native.text(), "active");
        assert_eq!(native.stub.stylesheet("application:0").as_deref(), Some("text { color: red }"));
        assert_eq!(native.backend.attribute(active.primary_region().root, zgui::view::AttrName::new("class")), None);
        assert!(native.stub.stylesheet_names().iter().all(|n| !n.ends_with("dyn")));
        assert_eq!(native.host.acceptance().unwrap()["lastSuccessfulBuildId"], good_build);
    }
    assert!(native.host.fallback_generation(document).is_none());
    assert!(native.host.retry(&mut native.surface, native.waker.clone(), document, 2, no_retry()).is_none());

    // Rejected candidates consumed their generations; replacement advances generation and retired shutdown preserves successor stylesheet.
    let second = Fixture::new(SIMPLE, "text { color: green }");
    let expected_gen = 1 + bad_candidates.len() as u64 + 1;
    assert!(matches!(native.mount(SessionModule::package(second.package())), ReloadOutcome::Mounted { generation, .. } if generation == expected_gen));
    active.retire();
    drop(active);
    assert_eq!(native.stub.stylesheet("application:0").as_deref(), Some("text { color: green }"));

    // Stop & reattach never reuses generations.
    native.host.stop(&mut native.surface);
    native.host.pending.borrow_mut().push(native.region.clone());
    native.attach();
    assert_eq!(native.session().generation, expected_gen + 1);
}

#[test]
fn image_policy_commits_only_after_acceptance_and_previous_owner_cleanup() {
    let good = Fixture::new("export const hostApiVersion = 1; export function mount() { const img = __zguiServices.registerImageAsset('test.txt'); return () => img.release(); }", "");
    let bad = Fixture::new("export const hostApiVersion = 1; export function mount() { __zguiServices.registerImageAsset('test.txt'); throw Error('boom'); }", "");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(good.package()));
    native.attach();
    let old = native.session();
    let document = native.region.document;
    assert!(matches!(native.mount(SessionModule::package(bad.package())), ReloadOutcome::Rejected(_)));
    assert!(Rc::ptr_eq(&native.surface.bindings[&document].upgrade().unwrap(), &old));
    assert_eq!(native.surface.images.as_ref().map(|(g, b)| (*g, b.len())), Some((old.generation, 1)));

    assert!(matches!(native.mount(SessionModule::package(good.package())), ReloadOutcome::Mounted { generation: 3, .. }));
    assert_eq!(native.surface.images.as_ref().map(|(g, b)| (*g, b.len())), Some((3, 1)));
    let report = old.retire();
    assert_eq!((report.before.image_handles, report.counts.image_handles), (1, 0));
    assert!(native.host.acceptance().unwrap().get("predecessorLeak").is_none());
}

#[test]
fn reload_records_predecessor_leaks_without_rejecting_the_successor() {
    let first = Fixture::new("export const hostApiVersion = 1; export function mount() { setTimeout(() => {}, 60000); requestAnimationFrame(() => {}); __zguiServices.registerImageAsset('test.txt'); return () => {}; }", "");
    let second = Fixture::new(SIMPLE, "");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(first.package()));
    native.attach();
    let old = native.session();
    let outcome = native.mount(SessionModule::package(second.package()));
    let acceptance = native.host.acceptance().unwrap();
    assert_eq!(acceptance["status"], "accepted", "{outcome:?}");
    let leak = &acceptance["predecessorLeak"];
    assert_eq!((leak["code"].as_str(), leak["generation"].as_u64()), (Some("E_TEARDOWN"), Some(old.generation)));
    assert_eq!(leak["resources"], serde_json::to_value(ResourceCounts { image_handles: 1, ..Default::default() }).unwrap());
    assert_eq!(old.counts(), ResourceCounts::default());
    assert_eq!(native.text(), "active");
}

#[test]
fn propagate_policy_retains_sessions_and_hands_back_typed_faults() {
    // 1. Initial mount failure remains owned until host stop.
    let bad = Fixture::new(BAD_MOUNT, "text { color: red }");
    let mut init = Native::new(RecoveryPolicy::Propagate, SessionModule::package(bad.package()));
    assert!(init.host.attach(&mut init.surface, init.waker.clone(), no_retry()).is_err());
    let failed = init.session();
    assert_eq!((failed.generation, init.host.acceptance().unwrap()["status"].as_str()), (1, Some("rejected")));
    init.host.stop(&mut init.surface);
    assert_eq!(failed.counts(), ResourceCounts::default());

    // 2. Replacement mount failure keeps previous session without fallback view; checkpoint fault hands back Diagnostic.
    let cp = Fixture::new("export const hostApiVersion = 1; export function mount(root) { __zgui.insertNode(root, __zgui.createTextNode('active'), null); queueMicrotask(() => { throw Error('cp exploded'); }); return () => __zgui.clearRoot(root); }", "");
    let mut native = Native::new(RecoveryPolicy::Propagate, SessionModule::package(cp.package()));
    native.attach();
    let document = native.region.document;
    let outcome = native.mount(SessionModule::package(bad.package()));
    assert!(matches!(outcome, ReloadOutcome::Rejected(SessionError::Diagnostic(d)) if d.message == "mount exploded"));
    assert!(native.host.fallback_generation(document).is_none());
    let err = native.host.checkpoint(&mut native.surface, no_retry()).unwrap_err();
    assert!(matches!(err, SessionError::Diagnostic(d) if d.message == "cp exploded"));
    let retired = native.host.retire(document).unwrap();
    assert_eq!(retired.counts(), ResourceCounts::default());
}

#[test]
fn harness_arms_baseline_timer_and_external_wake_then_retirement_cancels() {
    let mut native = Native::new(RecoveryPolicy::Fallback, integration::baseline_module());
    let (sender, wakes) = mpsc::channel();
    let external: ExternalWake = Arc::new(move |doc, generation, surf| { let _ = sender.send((doc, generation, surf)); });
    let mut harness = IntegrationHarness::new();
    native.attach();
    harness.reconcile(&native.host, &external);
    assert_eq!((native.stub.live_timers(), native.text().as_str()), (1, "JavaScript mounted"));
    native.stub.advance(Duration::from_secs(1));
    assert_eq!((native.stub.live_timers(), native.text().as_str()), (0, "Native timer updated JavaScript"));
    let (document, generation, _) = wakes.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((document, generation), (native.region.document, 1));

    let exercise = Fixture::new(r#"export const hostApiVersion = 1; let label; export function mount(root) { label = __zgui.createTextNode('active'); __zgui.insertNode(root, label, null); return () => __zgui.clearRoot(root); } export function advance() { __zgui.replaceText(label, 'exercised'); }"#, "");
    assert!(matches!(native.mount(SessionModule::package(exercise.package())), ReloadOutcome::Mounted { .. }));
    harness.reconcile(&native.host, &external);
    assert_eq!(native.stub.live_timers(), 0);
    harness.exercise = true;
    harness.reconcile(&native.host, &external);
    for _ in 0..4 { native.stub.advance(Duration::from_secs(1)); }
    assert_eq!((native.text().as_str(), native.stub.live_timers()), ("exercised", 0));

    // Checkpoint fault and retry retirement both cancel armed exercise timers.
    assert!(matches!(native.mount(SessionModule::package(exercise.package())), ReloadOutcome::Mounted { .. }));
    harness.reconcile(&native.host, &external);
    native.session().record_fault(SessionError::from("injected"));
    native.host.checkpoint(&mut native.surface, no_retry()).unwrap();
    harness.reconcile(&native.host, &external);
    assert_eq!(native.stub.live_timers(), 0);
    let failed_gen = native.host.fallback_generation(document).unwrap();
    assert!(matches!(native.host.retry(&mut native.surface, native.waker.clone(), document, failed_gen, no_retry()), Some(ReloadOutcome::Mounted { .. })));
    harness.reconcile(&native.host, &external);
    let retired = native.host.retire(document).unwrap();
    harness.reconcile(&native.host, &external);
    assert_eq!((native.stub.live_timers(), retired.counts()), (0, ResourceCounts::default()));
}

#[test]
fn stylesheet_slots_and_mount_sheets_install_in_order_and_survive_replacement() {
    let first = Fixture::with_styles(r#"export const hostApiVersion = 1; export function mount(root) {
        __zgui.installStylesheet('first', 'text { color: red }');
        __zgui.installStylesheet('second', 'text { color: blue }');
        __zgui.installStylesheet('first', 'text { color: green }');
        __zgui.installStylesheet('first', 'text { color: green }');
        __zgui.insertNode(root, __zgui.createTextNode('active'), null);
        return () => __zgui.clearRoot(root);
    }"#, &[("base.css", "text {color:red}"), ("app.css", "text {color:blue}")]);
    let second = Fixture::with_styles(SIMPLE, &[("app.css", "text {color:green}")]);
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(first.package()));
    native.attach();
    assert_eq!(native.stub.stylesheet("application:0").as_deref(), Some("text {color:red}"));
    assert_eq!(native.stub.stylesheet("application:1").as_deref(), Some("text {color:blue}"));
    let dyn_names: Vec<_> = native.stub.stylesheet_names().into_iter().filter(|n| n.ends_with("first") || n.ends_with("second")).collect();
    assert!(dyn_names.len() == 2 && dyn_names[0].ends_with("first") && dyn_names[1].ends_with("second"));
    assert_eq!(native.stub.stylesheet(&dyn_names[0]).as_deref(), Some("text { color: green }"));

    let old = native.session();
    assert!(matches!(native.mount(SessionModule::package(second.package())), ReloadOutcome::Mounted { .. }));
    old.retire();
    assert_eq!((native.stub.stylesheet("application:0").as_deref(), native.stub.stylesheet("application:1")), (Some("text {color:green}"), None));
    native.host.stop(&mut native.surface);
    assert_eq!(native.stub.stylesheet("application:0"), None);
    native.host.pending.borrow_mut().push(native.region.clone());
    native.attach();
    assert_eq!(native.stub.stylesheet("application:0").as_deref(), Some("text {color:green}"));
    native.host.stop(&mut native.surface);
}

#[test]
fn verified_package_fonts_are_registered_before_mount_and_retired_without_withdrawing_successors() {
    let data = include_bytes!("../../../../preview/fonts/NotoSans-Regular.ttf");
    let first = Fixture::new(SIMPLE, "text {font-family: ApplicationSans}").with_font("ApplicationSans", data);
    let second = Fixture::new(SIMPLE, "text {font-family: ApplicationSans}").with_font("ApplicationSans", data);
    let malformed = Fixture::new(SIMPLE, "text {font-family: ApplicationSans}").with_font("ApplicationSans", b"not a font");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(first.package()));
    native.attach();
    let first_session = native.session();
    assert!(first_session.counts().fonts == 1 && native.region.fonts.contains_family("ApplicationSans"));
    assert!(matches!(native.mount(SessionModule::package(malformed.package())), ReloadOutcome::Rejected(_)));
    assert!(Rc::ptr_eq(&first_session, &native.session()) && native.region.fonts.contains_family("ApplicationSans"));
    assert!(matches!(native.mount(SessionModule::package(second.package())), ReloadOutcome::Mounted { .. }));
    first_session.retire();
    assert!(first_session.counts().fonts == 0 && native.region.fonts.contains_family("ApplicationSans"));
    native.host.stop(&mut native.surface);
    assert!(!native.region.fonts.contains_family("ApplicationSans"));
}

#[test]
fn failed_shell_child_mount_keeps_the_predecessor_and_last_successful_build() {
    let cap = Capabilities { shell_surfaces: true, ..Default::default() };
    let good = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        const id = __zguiShell.openLayer('panel', {}, (root, b) => { b.insertNode(root, b.createTextNode('working'), null); return () => b.clearRoot(root); });
        return () => __zguiShell.closeLayer(id);
    }"#, "").with_capabilities(cap.clone());
    let bad = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        __zguiShell.openLayer('partial', {}, () => () => {});
        __zguiShell.openLayer('broken', {}, () => { throw Error('shell child mount failed'); });
        return () => {};
    }"#, "").with_capabilities(cap);
    let good_build = good.package().manifest.build_id.clone();
    let mut shell = PureShell::new(&good, false, false);
    let previous = shell.session();
    let (_, panel) = previous.mount_regions().pop().unwrap();

    let outcome = shell.replace(&bad);
    assert!(matches!(&outcome, ReloadOutcome::Rejected(e) if e.to_string().contains("shell child mount failed")));
    assert!(Rc::ptr_eq(&previous, &shell.session()));
    let acc = shell.host.acceptance().unwrap();
    assert_eq!((acc["status"].as_str(), acc["lastSuccessfulBuildId"].as_str()), (Some("rejected"), Some(good_build.as_str())));
    assert_eq!(panel.region.dom.text_content(panel.region.root), "working");
    assert_eq!(shell.cx.surfaces().iter().map(|s| s.id()).collect::<Vec<_>>(), [panel.surface]);
    shell.host.stop_shell_surfaces(&mut shell.runtime, &shell.cx);
    assert_eq!(previous.retire().counts, ResourceCounts::default());
}

#[test]
fn pure_shell_css_only_reload_gates_in_place_swap_dev_mode_and_staged_fallback() {
    let mk = |css: &str| Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        const id = __zguiShell.openLayer('panel', {}, (root, b) => { b.insertNode(root, b.createTextNode('panel'), null); return () => b.clearRoot(root); });
        return () => __zguiShell.closeLayer(id);
    }"#, css).with_capabilities(Capabilities { shell_surfaces: true, ..Default::default() });
    let (red, blue, bad_font) = (mk(":root { background: red; }"), mk(":root { background: blue; }"), mk(":root { font-family: UnregisteredShellReloadFont; }"));

    // 1. In dev mode: CSS-only swap updates existing surface without restarting; invalid font falls through to staged E_FONT_FAMILY rejection.
    let mut dev = PureShell::new(&red, true, false);
    let session = dev.session();
    let surface = dev.surface("panel");
    dev.runtime.surface_event(&dev.cx, surface, SurfaceEvent::RedrawRequested);
    let rev = dev.runtime.windows().iter().find(|w| w.surface().id() == surface).unwrap().style_revision();
    assert!(matches!(dev.replace(&blue), ReloadOutcome::Mounted { generation, css_only: true, .. } if generation == session.generation));
    assert!(Rc::ptr_eq(&session, &dev.session()));
    dev.runtime.surface_event(&dev.cx, surface, SurfaceEvent::RedrawRequested);
    assert!(dev.runtime.windows().iter().find(|w| w.surface().id() == surface).unwrap().style_revision() > rev);

    let rejected = dev.replace(&bad_font);
    assert!(matches!(rejected, ReloadOutcome::Rejected(SessionError::Style { code: "E_FONT_FAMILY", .. })), "{rejected:?}");
    assert!(Rc::ptr_eq(&session, &dev.session()) && !session.is_retired());
    dev.host.stop(&mut RuntimeSurface::new(&mut dev.runtime, &dev.cx, ImageChoice::PackageOnly));

    // 2. Outside dev mode: CSS change replaces the generation.
    let mut prod = PureShell::new(&red, false, false);
    let prev = prod.session();
    assert!(matches!(prod.replace(&blue), ReloadOutcome::Mounted { generation, css_only: false, .. } if generation > prev.generation));
    assert!(prev.is_retired());
    prod.host.stop(&mut RuntimeSurface::new(&mut prod.runtime, &prod.cx, ImageChoice::PackageOnly));
}

const POPUP_TREE: &str = r#"
export const hostApiVersion = 1;
let menu, dismissals = 0, expectedCleanup = 'menu';
const cleaned = [];
const place = (parent, width = 24) => ({
    parent, width, height: 20, anchorRect: { x: 1, y: 1, width: 6, height: 6 },
    offset: { x: 0, y: 0 }, anchor: 'bottom-left', gravity: 'bottom-right',
    grab: false, slide: true, flip: true, resize: false, reactive: false,
});
const cleanup = name => () => () => cleaned.push(name);
export function mount() {
    __zguiShell.openLayer('panel', {}, cleanup('panel'));
    menu = __zguiShell.openPopup('menu', place('panel'), cleanup('menu'), () => {
        if (cleaned.join() !== 'menu') throw Error('dismissed before unmount');
        dismissals++;
    });
    return () => { if (cleaned.join() !== expectedCleanup) throw Error('primary cleaned before: ' + cleaned.join()); };
}
export function queuePlacement() { __zguiShell.updatePopup(menu, place('panel', 28)); }
export function queueChild() { __zguiShell.openPopup('child', place('menu'), cleanup('child'), () => {}); }
export function expectChildCleanup() { expectedCleanup = 'child,menu'; }
export function checkDismissal() { if (dismissals !== 1) throw Error('dismissals=' + dismissals); }
"#;

#[test]
fn popup_done_wins_over_pending_reposition_and_child_open_and_primary_close_disposes_tree() {
    let pkg = Fixture::new(POPUP_TREE, "").with_capabilities(Capabilities { shell_surfaces: true, ..Default::default() });
    for pending in ["queuePlacement", "queueChild"] {
        let mut app = PrimaryApp::new(&pkg, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()));
        let menu = app.surface("menu");
        app.cx.offscreen(menu).unwrap().mark_popup_done();
        app.session.invoke(pending).unwrap();
        app.turn().unwrap();
        assert!(app.cx.surface(menu).is_none() && app.cx.surfaces().len() == 2);
        app.event(menu, SurfaceEvent::Destroyed).unwrap();
        app.turn().unwrap();
        app.session.invoke("checkDismissal").unwrap();
        app.host.stop_shell_surfaces(&mut app.runtime, &app.cx);
        assert!(app.session.retire().failure.is_none());
    }

    let mut app = PrimaryApp::new(&pkg, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()));
    app.session.invoke("queueChild").unwrap();
    app.session.invoke("expectChildCleanup").unwrap();
    app.turn().unwrap();
    let primary = app.surface("main");
    app.event(primary, SurfaceEvent::CloseRequested).unwrap();
    assert!(app.cx.surfaces().is_empty() && app.runtime.windows().is_empty());
    let report = app.session.retire();
    assert!(report.failure.is_none() && report.counts == ResourceCounts::default());
}

#[test]
fn rejected_lock_candidate_keeps_the_accepted_auth_surface() {
    let good = lock_package(r#"export const hostApiVersion = 1; export function mount() {
        const lock = __zguiShell.requestSessionLock(() => {});
        __zguiShell.openLock('locker', 'A', (root, b) => { b.insertNode(root, b.createTextNode('accepted auth UI'), null); return () => b.clearRoot(root); });
        return () => lock.unsubscribe();
    }"#);
    let failed_child = lock_package(r#"export const hostApiVersion = 1; export function mount() {
        __zguiShell.requestSessionLock(() => {}).unlock();
        __zguiShell.openLock('replacement', 'A', () => { throw Error('candidate lock child failed'); });
        return () => {};
    }"#);
    let mut fx = PureShell::new(&good, false, true);
    let previous = fx.session();
    let (_, auth) = previous.mount_regions().pop().unwrap();
    let surface = fx.cx.offscreen(auth.surface).unwrap();
    fx.runtime.surface_event(&fx.cx, auth.surface, SurfaceEvent::RedrawRequested);
    assert!(fx.cx.session_lock_snapshot().fallback_outputs.is_empty());
    for (candidate, fault) in [(lock_package(BAD_EVAL), "evaluation exploded"), (failed_child, "candidate lock child failed")] {
        assert!(matches!(&fx.replace(&candidate), ReloadOutcome::Rejected(e) if e.to_string().contains(fault)));
        fx.turn().unwrap();
        assert!(Rc::ptr_eq(&previous, &fx.session()));
        assert!(Arc::ptr_eq(&surface, &fx.cx.offscreen(auth.surface).unwrap()));
        assert_eq!(auth.region.dom.text_content(auth.region.root), "accepted auth UI");
        assert!(fx.cx.session_lock_snapshot().fallback_outputs.is_empty());
        fx.assert_locked();
    }
}

#[test]
fn locked_reload_advances_the_daemon_correlation_identity_without_unlocking() {
    let pkg = lock_package(r#"export const hostApiVersion = 1; export function mount() {
        const gen = __zguiShell.getSessionGeneration();
        const lock = __zguiShell.requestSessionLock(() => {});
        __zguiShell.openLock('locker', 'A', (root, b) => { b.insertNode(root, b.createTextNode(`${gen}:${lock.id}`), null); return () => b.clearRoot(root); });
        return () => { if (__zguiShell.getSessionGeneration() !== gen) throw Error('gen changed'); lock.unsubscribe(); };
    }"#);
    let mut fx = PureShell::new(&pkg, false, true);
    let identity = |s: &Session| {
        let (_, lock) = s.mount_regions().pop().unwrap();
        let label = lock.region.dom.text_content(lock.region.root);
        let (g, id) = label.split_once(':').unwrap();
        (g.parse::<u64>().unwrap(), id.parse::<u64>().unwrap())
    };
    let prev = fx.session();
    let (old_gen, old_id) = identity(&prev);
    assert!(matches!(fx.replace(&lock_package(BAD_EVAL)), ReloadOutcome::Rejected(_)));
    assert!(matches!(fx.replace(&pkg), ReloadOutcome::Mounted { .. }));
    assert!(prev.retire().failure.is_none());
    let (generation, id) = identity(&fx.session());
    assert!(generation == old_gen + 2 && id > old_id);
    fx.assert_locked();
}

#[test]
fn lock_cleanup_faults_veto_staged_unlock_and_disposer_cannot_defer_unlock() {
    let good = lock_package(LOCK_UI);
    for (source, fault) in [
        ("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); __zguiShell.openLock('locker', 'A', () => () => { throw Error('lock disposer fault'); }); lock.unlock(); return () => lock.unsubscribe(); }", "lock disposer fault"),
        ("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); __zguiShell.openLock('locker', 'A', () => () => { const p = Promise.reject(Error('synchronous lock rejection')); queueMicrotask(() => { p.catch(() => {}); }); }); lock.unlock(); return () => lock.unsubscribe(); }", "synchronous lock rejection"),
        ("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); __zguiShell.openLock('locker', 'A', () => () => { Promise.resolve().then(() => { throw Error('lock disposal rejected'); }); }); lock.unlock(); return () => lock.unsubscribe(); }", "lock disposal rejected"),
        ("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); const l = __zguiShell.openLayer('panel', {}, () => () => {}); __zguiShell.openLock('locker', 'A', () => () => { __zguiShell.closeLayer(l); const p = Promise.reject(Error('lock rejection during layer close')); queueMicrotask(() => { p.catch(() => {}); }); }); lock.unlock(); return () => lock.unsubscribe(); }", "lock rejection during layer close"),
        ("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); const l = __zguiShell.openLayer('panel', {}, () => () => { throw Error('layer disposer fault'); }); __zguiShell.openLock('locker', 'A', () => () => __zguiShell.closeLayer(l)); lock.unlock(); return () => lock.unsubscribe(); }", "layer disposer fault"),
    ] {
        let mut fx = PureShell::new(&good, false, true);
        assert!(matches!(fx.replace(&lock_package(source)), ReloadOutcome::Mounted { .. }));
        assert!(fx.turn().unwrap_err().to_string().contains(fault));
        fx.assert_locked();
        assert_eq!(fx.cx.session_lock_snapshot().fallback_outputs, ["A"]);
    }

    let defer = lock_package(r#"export const hostApiVersion = 1; let auth; export function closeAuth() { __zguiShell.closeLock(auth); } export function mount() {
        const lock = __zguiShell.requestSessionLock(() => {});
        __zguiShell.openLayer('panel', {}, () => () => {});
        auth = __zguiShell.openLock('locker', 'A', () => () => { try { setTimeout(() => lock.unlock(), 1); } catch {} try { requestAnimationFrame(() => lock.unlock()); } catch {} });
        return () => lock.unsubscribe();
    }"#);
    let mut fx = PureShell::new(&defer, false, true);
    let session = fx.session();
    session.invoke("closeAuth").unwrap();
    fx.turn().unwrap();
    let counts = session.counts();
    fx.cx.virtual_clock().advance(Duration::from_millis(20));
    fx.runtime.deadline_reached(&fx.cx);
    fx.turn().unwrap();
    fx.assert_locked();
    assert_eq!((counts.timers, counts.frame_callbacks), (0, 0));
}

#[test]
fn predecessor_teardown_fault_fences_successor_mount_jobs_until_clean_recovery() {
    let faulty = lock_package("export const hostApiVersion = 1; export function mount() { __zguiShell.requestSessionLock(() => {}); __zguiShell.openLock('locker', 'A', () => () => {}); return () => { throw Error('predecessor fault'); }; }");
    let successor = lock_package("export const hostApiVersion = 1; export function mount() { const lock = __zguiShell.requestSessionLock(() => {}); __zguiShell.openLock('next', 'A', () => () => {}); Promise.resolve().then(() => { try { lock.unlock(); } catch {} }); return () => lock.unsubscribe(); }");
    let mut fx = PureShell::new(&faulty, false, true);
    assert!(matches!(fx.replace(&successor), ReloadOutcome::Mounted { .. }));
    fx.turn().unwrap();
    fx.assert_locked();
    assert_eq!(fx.cx.session_lock_snapshot().fallback_outputs, ["A"]);

    assert!(matches!(fx.replace(&successor), ReloadOutcome::Mounted { .. }));
    fx.turn().unwrap();
    assert_eq!(fx.cx.session_lock_snapshot().unlock_count, 1);
}

#[test]
fn window_surface_hosts_child_popup_and_closes_on_compositor_close_request() {
    let pkg = Fixture::new(r#"export const hostApiVersion = 1; let winId, closed = 0; const cleaned = [];
        export function mount() {
            winId = __zguiShell.openWindow('settings', { title: 'Settings', appId: 'z-shell-settings', width: 820, height: 600, minWidth: 640, minHeight: 480, resizable: true, decorations: 'full', transparent: false },
                () => () => cleaned.push('settings'), () => { if (cleaned.join() !== 'menu,settings') throw Error(cleaned.join()); closed++; });
            __zguiShell.openPopup('menu', { parent: 'settings', width: 220, height: 'auto', minHeight: 40, maxHeight: 300, anchorRect: { x: 16, y: 16, width: 80, height: 28 }, offset: { x: 0, y: 4 }, anchor: 'bottom-left', gravity: 'bottom-right', grab: false, slide: true, flip: true, resize: false, reactive: false },
                () => () => cleaned.push('menu'), () => {});
            return () => {};
        }
        export function resizeWindow() { __zguiShell.updateWindow(winId, { title: 'Settings 2', appId: 'z-shell-settings', width: 900, height: 640, minWidth: 640, minHeight: 480, resizable: true, decorations: 'no-title-bar', transparent: false }); }
        export function checkClosed() { if (closed !== 1) throw Error('closed=' + closed); }
    "#, "").with_capabilities(Capabilities { shell_surfaces: true, ..Default::default() });
    let mut app = PrimaryApp::new(&pkg, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()));
    let (settings, menu) = (app.surface("settings"), app.surface("menu"));
    assert_eq!((app.cx.surfaces().len(), app.host.shell_geometry(settings)), (3, Some((820.0, 600.0, None))));
    app.session.invoke("resizeWindow").unwrap();
    app.turn().unwrap();
    assert_eq!(app.host.shell_geometry(settings), Some((900.0, 640.0, None)));
    app.event(settings, SurfaceEvent::CloseRequested).unwrap();
    assert!(app.cx.surface(settings).is_none() && app.cx.surface(menu).is_none() && app.cx.surfaces().len() == 1);
    app.turn().unwrap();
    assert_eq!(app.cx.surfaces().len(), 1);
    app.session.invoke("checkClosed").unwrap();
    app.host.stop_shell_surfaces(&mut app.runtime, &app.cx);
    assert!(app.session.retire().failure.is_none());
}

#[test]
fn pure_shell_frame_callbacks_isolate_occlusion_migrate_on_close_and_tick_per_surface() {
    let pkg = Fixture::new(r#"export const hostApiVersion = 1; let wallpaperId, dockBridge; const events = [];
        export function mount() {
            const p = { layer: 'top', anchor: ['top', 'left'], width: 120, height: 40, margin: { top: 0, right: 0, bottom: 0, left: 0 }, exclusiveZone: 0, keyboard: 'none' };
            wallpaperId = __zguiShell.openLayer('wallpaper', p, () => () => {});
            __zguiShell.openLayer('dock', p, (_r, b) => { dockBridge = b; return () => {}; });
            return () => {};
        }
        export function scheduleDockOnly() { dockBridge.requestAnimationFrame(() => events.push('dock')); }
        export function scheduleUnscoped() { requestAnimationFrame(() => events.push('unscoped')); }
        export function closeWallpaper() { __zguiShell.closeLayer(wallpaperId); }
        export function check(expected) { if (events.join(',') !== expected) throw Error(events.join(',')); }
    "#, "").with_capabilities(Capabilities { shell_surfaces: true, ..Default::default() });
    let mut sh = PureShell::new(&pkg, false, false);
    let (wp, dock) = (sh.surface("wallpaper"), sh.surface("dock"));
    let check = |sh: &PureShell, expected: &str| {
        sh.session().engine.borrow_mut().as_mut().unwrap().with_module(|s, module| {
            let check = crate::session::module_function(s, module, "check")?;
            let expected = v8_helpers::alloc_string(s, expected)?;
            let receiver = v8::undefined(s);
            check.call(s, receiver.into(), &[expected.into()]).ok_or(PendingException)?;
            Ok(())
        }).unwrap();
    };

    sh.session().invoke("scheduleDockOnly").unwrap();
    sh.host.surface_event(&mut sh.runtime, &sh.cx, wp, SurfaceEvent::RedrawRequested).unwrap();
    sh.turn().unwrap();
    check(&sh, "");
    sh.host.surface_event(&mut sh.runtime, &sh.cx, dock, SurfaceEvent::RedrawRequested).unwrap();
    sh.turn().unwrap();
    check(&sh, "dock");

    sh.session().invoke("scheduleUnscoped").unwrap();
    sh.session().invoke("scheduleDockOnly").unwrap();
    sh.host.surface_event(&mut sh.runtime, &sh.cx, wp, SurfaceEvent::Occluded(true)).unwrap();
    sh.host.surface_event(&mut sh.runtime, &sh.cx, wp, SurfaceEvent::RedrawRequested).unwrap();
    sh.host.surface_event(&mut sh.runtime, &sh.cx, dock, SurfaceEvent::RedrawRequested).unwrap();
    sh.turn().unwrap();
    check(&sh, "dock,dock,unscoped");

    sh.host.surface_event(&mut sh.runtime, &sh.cx, wp, SurfaceEvent::Occluded(false)).unwrap();
    sh.session().invoke("scheduleUnscoped").unwrap();
    sh.session().invoke("closeWallpaper").unwrap();
    sh.turn().unwrap();
    assert!(sh.cx.surface(wp).is_none());
    sh.host.surface_event(&mut sh.runtime, &sh.cx, dock, SurfaceEvent::RedrawRequested).unwrap();
    sh.turn().unwrap();
    check(&sh, "dock,dock,unscoped,unscoped");
    sh.host.stop_shell_surfaces(&mut sh.runtime, &sh.cx);
    assert!(sh.session().retire().failure.is_none());
}

#[test]
fn live_portal_reduced_motion_and_font_validation_behave_as_specified() {
    let motion_pkg = Fixture::new(r#"export const hostApiVersion = 1; const log = [];
        export function mount() { log.push('init:' + __zgui.getReducedMotion()); __zgui.subscribeReducedMotion(v => log.push('sub:' + v)); return () => {}; }
        export function checkLive() { if (log.join(',') !== 'init:false,sub:true,sub:false') throw Error(log.join(',')); }
        export function checkTrue() { if (log.join(',') !== 'init:true') throw Error(log.join(',')); }
        export function checkFalse() { if (log.join(',') !== 'init:false') throw Error(log.join(',')); }
    "#, "");
    for (override_flag, check) in [(None, "checkLive"), (Some(false), "checkFalse"), (Some(true), "checkTrue")] {
        let mut policy = SessionPolicy::live(host_services::Executor::new(2, 64).unwrap());
        if let Some(flag) = override_flag { policy = policy.with_reduced_motion(flag); }
        let app = PrimaryApp::new(&motion_pkg, policy);
        app.session.update_reduced_motion(Some(true)).unwrap();
        app.session.update_reduced_motion(Some(false)).unwrap();
        app.session.invoke(check).unwrap();
        assert!(app.session.retire().failure.is_none());
    }

    // Live font validation skips generic fallback stacks and deduplicates missing families.
    let font_pkg = Fixture::new(r#"export const hostApiVersion = 1; let label;
        export function mount(root) {
            for (const fam of ['Geist, system-ui, sans-serif', '"Geist Mono", monospace', 'TrulyMissingFont']) {
                const el = __zgui.createElement('text');
                __zgui.setProperty(el, 'style', { 'font-family': fam });
                __zgui.insertNode(el, __zgui.createTextNode('v1'), null);
                __zgui.insertNode(root, el, null);
                label = el;
            }
            return () => __zgui.clearRoot(root);
        }
        export function bump() { __zgui.replaceText(__zgui.getFirstChild(label), 'v2'); }
    "#, "");
    let mut app = PrimaryApp::new(&font_pkg, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()));
    let sid = app.runtime.windows()[0].surface().id();
    app.runtime.surface_event(&app.cx, sid, SurfaceEvent::RedrawRequested);
    app.session.validate_font_families(&app.runtime.windows()[0]).unwrap();
    assert_eq!(app.session.reported_unregistered_fonts(), vec!["TrulyMissingFont".to_owned()]);
    app.session.invoke("bump").unwrap();
    app.runtime.surface_event(&app.cx, sid, SurfaceEvent::RedrawRequested);
    app.session.validate_font_families(&app.runtime.windows()[0]).unwrap();
    assert_eq!(app.session.reported_unregistered_fonts(), vec!["TrulyMissingFont".to_owned()]);
    assert!(app.session.retire().failure.is_none());

    // Calling validate_font_families while inline font edits are still pending restyle must NOT
    // prematurely stamp dom.revision() and hide the unregistered font after the next frame redraws.
    let deferred_font_pkg = Fixture::new(r#"export const hostApiVersion = 1; let target;
        export function mount(root) {
            target = __zgui.createElement('text');
            __zgui.insertNode(target, __zgui.createTextNode('ok'), null);
            __zgui.insertNode(root, target, null);
            return () => __zgui.clearRoot(root);
        }
        export function applyMissingFont() {
            __zgui.setProperty(target, 'style', { 'font-family': 'LateMissingFont' });
        }
    "#, "");
    let mut deferred = PrimaryApp::new(&deferred_font_pkg, SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()));
    let dsid = deferred.runtime.windows()[0].surface().id();
    deferred.runtime.surface_event(&deferred.cx, dsid, SurfaceEvent::RedrawRequested);
    deferred.session.validate_font_families(&deferred.runtime.windows()[0]).unwrap();
    assert!(deferred.session.reported_unregistered_fonts().is_empty());
    deferred.session.invoke("applyMissingFont").unwrap();
    // Pre-redraw checkpoint call sees pending style work and must defer stamping.
    deferred.session.validate_font_families(&deferred.runtime.windows()[0]).unwrap();
    assert!(deferred.session.reported_unregistered_fonts().is_empty());
    // Post-redraw validation catches the newly restyled missing font.
    deferred.runtime.surface_event(&deferred.cx, dsid, SurfaceEvent::RedrawRequested);
    deferred.session.validate_font_families(&deferred.runtime.windows()[0]).unwrap();
    assert_eq!(deferred.session.reported_unregistered_fonts(), vec!["LateMissingFont".to_owned()]);
    assert!(deferred.session.retire().failure.is_none());

    // Runtime ThemeProvider-style `:root` token sheets paired with `font-family: var(--...)`
    // component sheets whose definitions resolve to generic fallbacks must NOT gate
    // `validate_font_families` on `dom.revision()`, while redefining the variable to an
    // unresolved missing font immediately re-enables DOM-revision validation.
    let theme_font_pkg = Fixture::new(
        r#"export const hostApiVersion = 1; let boxNode;
        export function mount(root) {
            __zgui.installStylesheet(
                'zgui-ui-theme-0',
                '@layer zgui.tokens { :root { --zui-type-family-sans: Geist, ui-sans-serif, system-ui, sans-serif; --zui-color-tooltip: var(--zui-color-fg); } }'
            );
            boxNode = __zgui.createElement('box');
            __zgui.setProperty(boxNode, 'class', 'themed');
            __zgui.insertNode(boxNode, __zgui.createTextNode('init'), null);
            __zgui.insertNode(root, boxNode, null);
            return () => __zgui.clearRoot(root);
        }
        export function mutateText() {
            __zgui.replaceText(__zgui.getFirstChild(boxNode), 'updated');
        }
        export function installBadThemeFont() {
            __zgui.installStylesheet(
                'zgui-ui-theme-0',
                '@layer zgui.tokens { :root { --zui-type-family-sans: UnregisteredThemeFont; } }'
            );
        }
    "#,
        "@layer zgui.components { .themed { font-family: var(--zui-type-family-sans); } }",
    );
    let mut themed = PrimaryApp::new(
        &theme_font_pkg,
        SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()),
    );
    let tsid = themed.runtime.windows()[0].surface().id();
    themed.runtime.surface_event(&themed.cx, tsid, SurfaceEvent::RedrawRequested);
    themed.session.validate_font_families(&themed.runtime.windows()[0]).unwrap();
    assert!(themed.session.reported_unregistered_fonts().is_empty());
    assert_eq!(themed.session.primary_font_validation_tracks_dom(), Some(false));
    themed.session.invoke("mutateText").unwrap();
    themed.runtime.surface_event(&themed.cx, tsid, SurfaceEvent::RedrawRequested);
    themed.session.validate_font_families(&themed.runtime.windows()[0]).unwrap();
    assert_eq!(themed.session.primary_font_validation_tracks_dom(), Some(false));
    themed.session.invoke("installBadThemeFont").unwrap();
    themed.runtime.surface_event(&themed.cx, tsid, SurfaceEvent::RedrawRequested);
    themed.session.validate_font_families(&themed.runtime.windows()[0]).unwrap();
    assert_eq!(themed.session.primary_font_validation_tracks_dom(), Some(true));
    assert_eq!(
        themed.session.reported_unregistered_fonts(),
        vec!["UnregisteredThemeFont".to_owned()]
    );
    assert!(themed.session.retire().failure.is_none());
}

#[test]
fn staged_network_deferral_and_reload_under_sse_flood() {
    use crate::{assets::fixture::{FixtureDefinition, FixtureRuntime}, environment::Environment, package::NetworkCapabilities};
    let caps = || Capabilities { network: NetworkCapabilities { origins: vec!["https://api.example.com".into()], ..Default::default() }, ..Default::default() };
    let gen1_pkg = Fixture::new(r#"export const hostApiVersion = 1; let closed = false;
        export function mount(root) {
            const s = __zguiServices.openEventStream({ url: 'https://api.example.com/flood' }, { onMessage() { if (closed) throw Error('stale'); } });
            return () => { closed = true; s.close(); __zgui.clearRoot(root); };
        }"#, "").with_capabilities(caps());
    let rejected_pkg = Fixture::new("export const hostApiVersion = 1; export function mount() { __zguiServices.httpRequest({ url: 'https://api.example.com/must-not-send' }); throw Error('aborted'); }", "").with_capabilities(caps());
    let gen3_pkg = Fixture::new(r#"export const hostApiVersion = 1; let n = 0, t = 0;
        export function mount(root) {
            const lbl = __zgui.createTextNode('init'); __zgui.insertNode(root, lbl, null);
            const sync = () => __zgui.replaceText(lbl, `g3:${n}:t${t}`);
            const s = __zguiServices.openEventStream({ url: 'https://api.example.com/flood' }, { onMessage() { n++; sync(); } });
            const tm = setTimeout(() => { t++; sync(); }, 5);
            return () => { clearTimeout(tm); s.close(); __zgui.clearRoot(root); };
        }"#, "").with_capabilities(caps());
    let flood: Vec<_> = (1..=60).map(|i| serde_json::json!({ "kind": "message", "atMs": i / 4, "data": format!("m{i}") })).collect();
    let def: FixtureDefinition = serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "id": "flood", "events": [],
        "services": { "network": { "http": [], "sse": [{ "url": "https://api.example.com/flood", "repeat": true, "atMs": 0, "events": flood }] } }
    })).unwrap();
    let cx = zgui_platform_headless::Headless::new();
    let env = Environment::new(cx.clock(), Some(1_700_000_000_000), 7);
    let rt = FixtureRuntime::new(def, env.clone());
    let policy = SessionPolicy::preview(js_runtime::RuntimeLimits::default(), Rc::new(Cell::new(std::time::Instant::now() + Duration::from_secs(30))), env, rt.clone());
    let mut native = Native::with_policy(RecoveryPolicy::Propagate, SessionModule::package(gen1_pkg.package()), policy);
    native.attach();
    let gen1 = native.session();

    cx.virtual_clock().advance(Duration::from_millis(5));
    rt.release_due().unwrap();
    while gen1.checkpoint().unwrap() {}
    assert!(matches!(native.mount(SessionModule::package(rejected_pkg.package())), ReloadOutcome::Rejected(_)));
    rt.assert_calls("network", "httpRequest", 0, None).unwrap();
    assert!(rt.contract_failure().is_none());

    assert!(matches!(native.mount(SessionModule::package(gen3_pkg.package())), ReloadOutcome::Mounted { .. }));
    assert_eq!(gen1.counts(), ResourceCounts::default());
    let gen3 = native.session();
    for _ in 0..25 {
        cx.virtual_clock().advance(Duration::from_millis(1));
        native.stub.advance(Duration::from_millis(1));
        rt.release_due().unwrap();
        while gen3.checkpoint().unwrap() {}
    }
    assert_eq!(native.text(), "g3:60:t1");
    let report = gen3.retire();
    assert!(report.failure.is_none() && report.counts == ResourceCounts::default());
}

#[test]
fn dev_state_never_snapshots_locked_generations_and_hydrates_unlocked_reloads() {
    let source = r#"export const hostApiVersion = 1; export function mount(root) {
        const hydrated = globalThis.__zguiDevState.read("secret", 1) ?? "cold";
        __zgui.insertNode(root, __zgui.createTextNode(hydrated), null);
        globalThis.__zguiDevState.write("secret", JSON.stringify("persisted"), 1);
        return () => {};
    }"#;
    let module = SessionModule::inline("dev-lock-test", source, vec![]);
    let policy = SessionPolicy::live(host_services::Executor::new(1, 16).unwrap()).with_dev_state(true);
    let mut native = Native::with_policy(RecoveryPolicy::Propagate, module.clone(), policy);
    native.attach();
    assert_eq!(native.text(), "cold");
    assert!(matches!(native.mount(module.clone()), ReloadOutcome::Mounted { .. }));
    assert_eq!(native.text(), "\"persisted\"");

    let live = native.session();
    let _ = live.update_lock_state(SessionLockState::Locked);
    assert!(live.capture_dev_state(&module).is_none());
    assert!(matches!(native.mount(module), ReloadOutcome::Mounted { .. }));
    assert_eq!(native.text(), "cold");
    native.host.stop(&mut native.surface);
}

#[test]
fn css_only_live_reload_preserves_session_generation_and_swaps_stylesheets() {
    let first = Fixture::new(SIMPLE, "text { color: rgb(255, 0, 0); }");
    let green = Fixture::new(SIMPLE, "text { color: rgb(0, 180, 0); }");
    let bad_url = Fixture::new(SIMPLE, "text { background: url(https://evil.invalid/x.png); }");
    let bad_font = Fixture::new(SIMPLE, "text { font-family: UnregisteredDevFont; }");
    let js_updated = Fixture::new(&SIMPLE.replace("active", "updated-js"), "text { color: rgb(0, 0, 255); }");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(first.package()));
    native.host.set_dev_state(true);
    native.attach();
    let initial = native.session();

    assert!(matches!(native.mount(SessionModule::package(green.package())), ReloadOutcome::Mounted { generation: 1, css_only: true, .. }));
    assert!(Rc::ptr_eq(&initial, &native.session()) && native.host.acceptance().unwrap()["cssOnly"] == true);
    assert_eq!(native.stub.stylesheet("application:0").as_deref(), Some("text { color: rgb(0, 180, 0); }"));
    for invalid in [bad_url.package(), bad_font.package()] {
        assert!(matches!(native.mount(SessionModule::package(invalid)), ReloadOutcome::Rejected(_)));
        assert!(Rc::ptr_eq(&initial, &native.session()));
    }
    assert!(matches!(native.mount(SessionModule::package(js_updated.package())), ReloadOutcome::Mounted { css_only: false, .. }));
    assert!(!Rc::ptr_eq(&initial, &native.session()) && native.text() == "updated-js");
}

#[test]
fn auto_to_auto_popup_anchor_update_with_geometry_insets_does_not_inflate_bleed() {
    let pkg = Fixture::new(r#"export const hostApiVersion = 1; let popId;
        const base = { parent: 'bar', width: 320, height: 'auto', minHeight: 80, maxHeight: 400,
            anchor: 'bottom-left', gravity: 'bottom-right', offset: { x: 0, y: 0 },
            slide: true, flip: true, resize: false, reactive: false, grab: false,
            geometryInsets: { top: 28, right: 28, bottom: 28, left: 28 } };
        export function mount() {
            __zguiShell.openLayer('bar', { layer: 'top', anchor: ['top', 'left'], width: 400, height: 40, margin: { top: 0, right: 0, bottom: 0, left: 0 }, exclusiveZone: 0, keyboard: 'none' }, () => () => {});
            popId = __zguiShell.openPopup('card', { ...base, anchorRect: { x: 10, y: 10, width: 40, height: 24 } }, (root, b) => {
                const bleed = b.createElement('column'); b.setProperty(bleed, 'style', { padding: '28px', boxSizing: 'border-box' });
                const body = b.createElement('column'); b.setProperty(body, 'style', { height: '140px' });
                b.insertNode(bleed, body, null); b.insertNode(root, bleed, null);
                return () => {};
            }, () => {});
            return () => {};
        }
        export function moveAnchor() { __zguiShell.updatePopup(popId, { ...base, anchorRect: { x: 80, y: 10, width: 40, height: 24 } }); }
    "#, "").with_capabilities(Capabilities { shell_surfaces: true, ..Default::default() });
    let mut sh = PureShell::new(&pkg, false, false);
    let popup = sh.surface("card");
    sh.host.surface_event(&mut sh.runtime, &sh.cx, popup, SurfaceEvent::RedrawRequested).unwrap();
    assert_eq!(sh.cx.surface(popup).unwrap().size(), Size::new(DevicePx(376.0), DevicePx(196.0)));
    sh.session().invoke("moveAnchor").unwrap();
    sh.turn().unwrap();
    assert_eq!(sh.cx.surface(popup).unwrap().size(), Size::new(DevicePx(376.0), DevicePx(196.0)));
    sh.host.stop_shell_surfaces(&mut sh.runtime, &sh.cx);
    assert!(sh.session().retire().failure.is_none());
}

fn displayed_banner(native: &Native) -> Option<(NodeId, zgui::view::Semantics)> {
    let parent = native.region.dom.parent(native.region.root_anchor.get())?;
    native.backend.children(parent).into_iter().find_map(|node| {
        (native.backend.attribute(node, zgui::view::AttrName::new("data-testid")).as_deref() == Some("zgui-dev-banner"))
            .then(|| (node, native.backend.semantics(node).unwrap()))
    })
}

fn click_node(native: &Native, button: NodeId) {
    use zgui::{geom::{CssPx, Point}, view::{DiscardCommands, EventControl, EventCx}, vocab::{EventKind, Modifiers, Payload, Phase, PointerEvent, Timestamp}};
    let listener = {
        let doc = native.backend.document();
        let key = doc.store().key_of(native.backend.index_of(button));
        doc.store().columns().listeners.get(key).unwrap().iter().next().unwrap().id
    };
    let payload = Payload::Pointer(PointerEvent::mouse(Point::new(CssPx(1.0), CssPx(1.0))));
    native.backend.handler(listener).unwrap()(&mut EventCx::new(
        EventKind::Click, button, button, Phase::Target, Modifiers::NONE, Timestamp::ORIGIN,
        &payload, &EventControl::new(), &mut DiscardCommands,
    ));
}

#[test]
fn dev_banner_respects_dev_flag_session_lock_heap_ratchet_and_input_watermark() {
    use zgui::vocab::Role;
    let good = Fixture::new(SIMPLE, "text { color: red }");
    let mut native = Native::new(RecoveryPolicy::Fallback, SessionModule::package(good.package()));
    native.attach();
    let doc = native.region.document;

    // Suppressed outside dev mode; renders & clears cleanly in dev mode; suppressed under SessionLock.
    native.host.show_dev_banner(&mut native.surface, doc, "Build failed", "src/main.tsx:1:1");
    assert!(!native.host.has_dev_banner(doc));
    native.host.set_dev_banner_enabled(true);
    native.host.show_dev_banner(&mut native.surface, doc, "Build failed", "src/main.tsx:1:1");
    assert!(native.host.has_dev_banner(doc) && native.stub.stylesheet(dev_banner::SHEET_NAME).is_some() && native.text() == "active");
    native.host.clear_dev_banner(&mut native.surface, doc);
    assert!(!native.host.has_dev_banner(doc) && native.stub.stylesheet(dev_banner::SHEET_NAME).is_none());
    native.surface.lock_state.set(Some(SessionLockState::Locked));
    native.host.show_dev_banner(&mut native.surface, doc, "Build failed", "must never appear on lock");
    assert!(!native.host.has_dev_banner(doc));

    // Cross the 65% and 80% retained watermarks in separate turns.
    let heap_pkg = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const mib = 1024 * 1024;
        function allocate() {
            const backing = new ArrayBuffer(84 * mib);
            const heap = [new Array(mib / 8).fill(0.5)];
            return { heap, backing };
        }
        let retained;
        const btn = __zgui.createElement('control');
        __zgui.setProperty(btn, 'onClick', () => { allocate(); });
        __zgui.insertNode(root, btn, null);
        setTimeout(() => { retained = allocate(); }, 1);
        setTimeout(() => { retained.extra = new ArrayBuffer(20 * mib); }, 2);
        return () => { retained = null; __zgui.clearRoot(root); };
    }"#, "");
    for build_error in [false, true] {
        let mut n = Native::new(RecoveryPolicy::Fallback, SessionModule::package(heap_pkg.package()));
        n.host.set_dev_state(true);
        n.host.set_dev_banner_enabled(true);
        n.attach();
        let d = n.region.document;
        if build_error { n.host.show_dev_banner(&mut n.surface, d, "Build failed", "type error"); }
        n.stub.advance(Duration::from_millis(1));
        n.host.checkpoint(&mut n.surface, no_retry()).unwrap();
        let (node, sem) = displayed_banner(&n).unwrap();
        assert_eq!(sem.role, if build_error { Role::Alert } else { Role::Status });
        if !build_error { click_node(&n, n.backend.children(n.backend.children(node)[0])[1]); }
        n.stub.advance(Duration::from_millis(1));
        n.host.checkpoint(&mut n.surface, no_retry()).unwrap();
        let (crit, sem) = displayed_banner(&n).unwrap();
        assert_eq!(sem.role, Role::Alert);
        if build_error { assert_eq!(crit, node); } else { assert_ne!(crit, node); }
    }

    let mut wm = Native::new(RecoveryPolicy::Fallback, SessionModule::package(heap_pkg.package()));
    wm.host.set_dev_state(true);
    wm.host.set_dev_banner_enabled(true);
    wm.attach();
    let sess = wm.session();
    click_node(&wm, wm.backend.children(wm.region.root)[0]);
    assert!(sess.take_dev_warning().is_none(), "a transient peak is not a retained watermark");
    click_node(&wm, wm.backend.children(wm.region.root)[0]);
    let backing = sess.engine.borrow_mut().as_mut().unwrap().array_buffer_live_bytes();
    assert!(backing >= 84 * 1024 * 1024, "the next transient spike must not force another full GC");
    assert!(sess.take_dev_warning().is_none());
    wm.host.checkpoint(&mut wm.surface, no_retry()).unwrap();
    let tel = sess.retire().telemetry.unwrap();
    assert!(tel.js_heap_bytes >= 84 * 1024 * 1024 && tel.js_heap_live_bytes < tel.js_heap_bytes);
}

#[test]
fn memory_ledger_capture_tracks_session_raw_blob_across_zero_one_two_windows_and_release() {
    let pkg = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        let handle;
        const ids = [];
        export function mount() {
            const rgba = new Uint8Array(128 * 128 * 4);
            for (let i = 0; i < rgba.length; i += 4) { rgba[i] = 128; rgba[i + 3] = 128; }
            handle = __zguiServices.registerImagePixels(rgba, 128, 128, { premultiplied: true });
            return () => { handle?.release(); };
        }
        export function openSurface(name) {
            const p = {
                layer: 'top',
                anchor: ['top', 'left'],
                width: 128,
                height: 128,
                margin: { top: 0, right: 0, bottom: 0, left: 0 },
                exclusiveZone: 0,
                keyboard: 'none',
            };
            const id = __zguiShell.openLayer(name, p, (root, bridge) => {
                const img = bridge.createElement('image');
                bridge.setProperty(img, 'src', handle.src);
                bridge.setProperty(img, 'style', { width: '128px', height: '128px' });
                bridge.insertNode(root, img, null);
                return () => bridge.clearRoot(root);
            });
            ids.push(id);
        }
        export function releaseAndCloseAll() {
            handle.release();
            for (const id of ids.splice(0)) __zguiShell.closeLayer(id);
        }
        "#,
        "",
    )
    .with_capabilities(Capabilities {
        shell_surfaces: true,
        ..Default::default()
    });
    let mut sh = PureShell::new(&pkg, false, false);
    let invoke_open = |sh: &mut PureShell, name: &str| {
        sh.session()
            .engine
            .borrow_mut()
            .as_mut()
            .unwrap()
            .with_module(|s, module| {
                let func = crate::session::module_function(s, module, "openSurface")?;
                let arg = v8_helpers::alloc_string(s, name)?;
                let recv = v8::undefined(s);
                func.call(s, recv.into(), &[arg.into()])
                    .ok_or(PendingException)?;
                Ok(())
            })
            .unwrap();
        sh.turn().unwrap();
        let surf = sh.surface(name);
        sh.host
            .surface_event(&mut sh.runtime, &sh.cx, surf, SurfaceEvent::RedrawRequested)
            .unwrap();
        sh.turn().unwrap();
    };
    let capture = |sh: &PureShell| {
        let sessions: Vec<Rc<Session>> = sh.host.sessions().cloned().collect();
        let refs: Vec<&Session> = sessions.iter().map(Rc::as_ref).collect();
        crate::memory_ledger::MemoryLedger::capture(&sh.runtime, &refs, false)
    };

    // 0 windows: live session RawRgbaBlob is still physically tracked in totalTrackedBytes.
    let zero = capture(&sh);
    assert!(zero.surfaces.is_empty());
    assert_eq!(zero.cpu.blob_raw_rgba_bytes, 65_536);
    assert_eq!(zero.cpu.encoded_unique_bytes, 65_536);
    assert_eq!(zero.cpu.encoded_raw_surface_sum_bytes, 0);
    assert_eq!(zero.cpu.shared_dedup_savings_bytes, 0);
    assert_eq!(zero.cpu.total_tracked_bytes, 65_536);

    // 1 window: deduplicated against the session table; decoded aliases RawRgbaBlob.
    invoke_open(&mut sh, "raw-1");
    let one = capture(&sh);
    let pkg_assets = one.cpu.package_assets_bytes;
    assert_eq!(one.surfaces.len(), 1);
    assert_eq!(one.cpu.blob_raw_rgba_bytes, 65_536);
    assert_eq!(one.cpu.encoded_unique_bytes, 65_536 + pkg_assets);
    assert_eq!(one.cpu.encoded_raw_surface_sum_bytes, 65_536 + pkg_assets);
    assert_eq!(one.cpu.shared_dedup_savings_bytes, 0);
    assert_eq!(one.cpu.decoded_images.resident_bytes, 0);
    assert_eq!(one.cpu.decoded_alias_dedup_savings_bytes, 65_536);
    assert_eq!(
        one.cpu.total_tracked_bytes,
        65_536 + pkg_assets + one.cpu.paint_chunks.resident_bytes
    );

    // 2 windows: 1x physical allocation, 1x surface dedup savings, 2x decoded alias dedup.
    invoke_open(&mut sh, "raw-2");
    let two = capture(&sh);
    assert_eq!(two.surfaces.len(), 2);
    assert_eq!(two.cpu.blob_raw_rgba_bytes, 65_536);
    assert_eq!(two.cpu.encoded_unique_bytes, 65_536 + pkg_assets);
    assert_eq!(two.cpu.encoded_raw_surface_sum_bytes, 2 * (65_536 + pkg_assets));
    assert_eq!(two.cpu.shared_dedup_savings_bytes, 65_536 + pkg_assets);
    assert_eq!(two.cpu.decoded_images.resident_bytes, 0);
    assert_eq!(two.cpu.decoded_alias_dedup_savings_bytes, 131_072);
    assert_eq!(
        two.cpu.total_tracked_bytes,
        65_536 + pkg_assets + two.cpu.paint_chunks.resident_bytes
    );

    // After releasing handle and closing surfaces: tracked bytes return to zero.
    sh.session().invoke("releaseAndCloseAll").unwrap();
    sh.turn().unwrap();
    let released = capture(&sh);
    assert!(released.surfaces.is_empty());
    assert_eq!(released.cpu.blob_raw_rgba_bytes, 0);
    assert_eq!(released.cpu.encoded_unique_bytes, 0);
    assert_eq!(released.cpu.decoded_images.resident_bytes, 0);
    assert_eq!(released.cpu.total_tracked_bytes, 0);

    sh.host.stop_shell_surfaces(&mut sh.runtime, &sh.cx);
    assert!(sh.session().retire().failure.is_none());
}

#[test]
fn memory_ledger_capture_dedups_unrestricted_legacy_registry_against_raw_rgba_blob() {
    let legacy = zgui_image::ImageBytes::new(vec![0x80; 4 * 4 * 4]);
    let shared = zgui_image::bytes_for_url(&legacy.url()).expect("legacy bytes present");
    let blobs = zgui::runtime::ImageBlobs::new(9001);
    let raw_src = blobs
        .register_raw_rgba(4, 4, Arc::clone(&shared), true)
        .expect("register raw RGBA blob sharing ImageBytes allocation");

    let mut runtime = capture_app()
        .with_image_policy(ImagePolicy::default().with_blobs(blobs))
        .into_handler(move |cx| {
            Box::new(
                zgui::elements::image()
                    .src(Some(raw_src.clone()))
                    .into_view()
                    .build(cx),
            )
        })
        .unwrap();
    let cx = zgui_platform_headless::Headless::new();
    runtime.surfaces_available(&cx);
    let surface_id = runtime.windows()[0].surface().id();
    runtime.surface_event(&cx, surface_id, SurfaceEvent::RedrawRequested);

    let ledger = crate::memory_ledger::MemoryLedger::capture(&runtime, &[], false);
    assert_eq!(ledger.surfaces.len(), 1);
    assert_eq!(ledger.cpu.blob_raw_rgba_bytes, 64);
    assert_eq!(ledger.cpu.encoded_unique_bytes, 64);
    assert!(ledger.cpu.legacy_registered_bytes >= 64);
    assert_eq!(ledger.cpu.decoded_images.resident_bytes, 0);
    assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 64);
    assert_eq!(
        ledger.cpu.total_tracked_bytes,
        ledger.cpu.legacy_registered_bytes + ledger.cpu.paint_chunks.resident_bytes,
        "shared ImageBytes + RawRgbaBlob allocation must not be double-counted: {ledger:?}"
    );

    drop(shared);
    drop(legacy);
}

#[test]
fn multi_raf_callbacks_settle_in_one_frame_without_spurious_redraws() {
    use zgui::platform::{AppHandler, Clock, Surface};

    fn run_turn(
        runtime: &mut zgui::runtime::Runtime,
        host: &mut SessionHost,
        cx: &zgui_platform_headless::Headless,
        monitors: &[Monitor],
    ) {
        assert!(
            host.turn(runtime, cx, ImageChoice::PackageOnly, monitors, &no_retry())
                .is_ok(),
            "unexpected turn error"
        );
    }

    fn pump_held_clock(
        runtime: &mut zgui::runtime::Runtime,
        host: &mut SessionHost,
        cx: &zgui_platform_headless::Headless,
        monitors: &[Monitor],
        limit: usize,
    ) -> usize {
        let mut redraws = 0;
        for _ in 0..limit {
            let mut progressed = false;
            for surface in cx.offscreens() {
                if surface.take_pending_redraw() {
                    redraws += 1;
                    progressed = true;
                    host.surface_event(runtime, cx, surface.id(), SurfaceEvent::RedrawRequested)
                        .unwrap();
                    run_turn(runtime, host, cx, monitors);
                }
            }
            let wakes = cx.drain_wakes();
            if !wakes.is_empty() {
                progressed = true;
                for reason in wakes {
                    runtime.wake(cx, reason);
                }
                run_turn(runtime, host, cx, monitors);
            }
            if !progressed {
                match runtime.idle(cx) {
                    zgui::platform::IdlePolicy::BlockUntil(at) if at <= cx.virtual_clock().now() => {
                        runtime.deadline_reached(cx);
                        run_turn(runtime, host, cx, monitors);
                        continue;
                    }
                    _ => {}
                }
                if cx.offscreens().iter().any(|s| s.has_pending_redraw()) || cx.has_pending_wakes()
                {
                    continue;
                }
                break;
            }
        }
        redraws
    }

    fn read_stats(session: &Session) -> String {
        session
            .engine
            .borrow_mut()
            .as_mut()
            .unwrap()
            .evaluate_script("globalThis.__stats()")
            .unwrap()
    }

    // 1. Primary window cases: 2 global, 2 primary-bridge, mixed global+bridge, and 3 globals + cb2 microtask.
    let cases = [
        (
            "two-global",
            r#"
            export const hostApiVersion = 1;
            let a = 0, b = 0, ta = -1, tb = -1, idA = 0, idB = 0;
            globalThis.__stats = () => JSON.stringify({ a, b, same: ta === tb, ta });
            export function mount() {
                const tickA = ts => { a++; ta = ts; idA = requestAnimationFrame(tickA); };
                const tickB = ts => { b++; tb = ts; idB = requestAnimationFrame(tickB); };
                idA = requestAnimationFrame(tickA);
                idB = requestAnimationFrame(tickB);
                return () => { cancelAnimationFrame(idA); cancelAnimationFrame(idB); };
            }
            "#,
        ),
        (
            "two-primary-bridge",
            r#"
            export const hostApiVersion = 1;
            let a = 0, b = 0, ta = -1, tb = -1, idA = 0, idB = 0;
            globalThis.__stats = () => JSON.stringify({ a, b, same: ta === tb, ta });
            export function mount() {
                const tickA = ts => { a++; ta = ts; idA = __zgui.requestAnimationFrame(tickA); };
                const tickB = ts => { b++; tb = ts; idB = __zgui.requestAnimationFrame(tickB); };
                idA = __zgui.requestAnimationFrame(tickA);
                idB = __zgui.requestAnimationFrame(tickB);
                return () => { cancelAnimationFrame(idA); cancelAnimationFrame(idB); };
            }
            "#,
        ),
        (
            "mixed-global-and-bridge",
            r#"
            export const hostApiVersion = 1;
            let a = 0, b = 0, ta = -1, tb = -1, idA = 0, idB = 0;
            globalThis.__stats = () => JSON.stringify({ a, b, same: ta === tb, ta });
            export function mount() {
                const tickA = ts => { a++; ta = ts; idA = requestAnimationFrame(tickA); };
                const tickB = ts => { b++; tb = ts; idB = __zgui.requestAnimationFrame(tickB); };
                idA = requestAnimationFrame(tickA);
                idB = __zgui.requestAnimationFrame(tickB);
                return () => { cancelAnimationFrame(idA); cancelAnimationFrame(idB); };
            }
            "#,
        ),
    ];

    for (label, source) in cases {
        let fx = Fixture::new(source, "");
        let mut app = PrimaryApp::new(
            &fx,
            SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()),
        );
        app.cx.offscreens()[0].set_refresh_rate_millihertz(Some(60_000));
        let initial_redraws = pump_held_clock(&mut app.runtime, &mut app.host, &app.cx, &[], 32);
        assert!(
            initial_redraws <= 2,
            "{label}: unexpected spin on initial settle ({initial_redraws} redraws)"
        );
        let first: serde_json::Value = serde_json::from_str(&read_stats(&app.session)).unwrap();
        assert_eq!(
            (first["a"].as_u64(), first["b"].as_u64(), first["same"].as_bool()),
            (Some(1), Some(1), Some(true)),
            "{label}: expected 1 tick each at held clock, got {first}"
        );
        // Must stay idle with zero pending redraws or wakes at dt = 0.
        assert_eq!(
            pump_held_clock(&mut app.runtime, &mut app.host, &app.cx, &[], 16),
            0,
            "{label}: must not spin at dt = 0"
        );
        // Advance one refresh interval (17ms) -> exactly 1 more tick each with advancing timestamp.
        app.cx.virtual_clock().advance(Duration::from_millis(17));
        let next_redraws = pump_held_clock(&mut app.runtime, &mut app.host, &app.cx, &[], 16);
        assert_eq!(next_redraws, 1, "{label}: expected 1 redraw after 17ms");
        let second: serde_json::Value = serde_json::from_str(&read_stats(&app.session)).unwrap();
        assert_eq!(
            (second["a"].as_u64(), second["b"].as_u64(), second["same"].as_bool()),
            (Some(2), Some(2), Some(true)),
            "{label}: expected 2 ticks each after 17ms, got {second}"
        );
        assert!(second["ta"].as_f64().unwrap() > first["ta"].as_f64().unwrap());
        assert!(app.session.retire().failure.is_none());
    }

    // 2. Three concurrent rAF callbacks + microtask DOM mutation in callback #2 must all settle
    //    in the SAME frame (not strand cb3 or cb2's microtask out of frame).
    let three_fx = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        let a = 0, b = 0, c = 0, micro = 0, idA = 0, idB = 0, idC = 0;
        globalThis.__stats = () => JSON.stringify({ a, b, c, micro });
        export function mount(root) {
            const label = __zgui.createTextNode('init');
            __zgui.insertNode(root, label, null);
            const tickA = () => { a++; idA = requestAnimationFrame(tickA); };
            const tickB = () => {
                b++;
                Promise.resolve().then(() => { micro++; __zgui.replaceText(label, 'm' + micro); });
                idB = requestAnimationFrame(tickB);
            };
            const tickC = () => { c++; idC = requestAnimationFrame(tickC); };
            idA = requestAnimationFrame(tickA);
            idB = requestAnimationFrame(tickB);
            idC = requestAnimationFrame(tickC);
            return () => {
                cancelAnimationFrame(idA);
                cancelAnimationFrame(idB);
                cancelAnimationFrame(idC);
                __zgui.clearRoot(root);
            };
        }
        "#,
        "",
    );
    let mut three = PrimaryApp::new(
        &three_fx,
        SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()),
    );
    three.cx.offscreens()[0].set_refresh_rate_millihertz(Some(60_000));
    let redraws = pump_held_clock(&mut three.runtime, &mut three.host, &three.cx, &[], 32);
    assert!(redraws <= 2, "three-raf must not spin ({redraws} redraws)");
    let s1: serde_json::Value = serde_json::from_str(&read_stats(&three.session)).unwrap();
    assert_eq!(
        (s1["a"].as_u64(), s1["b"].as_u64(), s1["c"].as_u64(), s1["micro"].as_u64()),
        (Some(1), Some(1), Some(1), Some(1)),
        "all 3 callbacks and cb2's microtask must complete in frame 1: {s1}"
    );
    assert!(three.session.retire().failure.is_none());

    // 3. Pure-shell LayerSurface with two pinned api.requestAnimationFrame self-rearmers.
    let shell_fx = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        let a = 0, b = 0, ta = -1, tb = -1, idA = 0, idB = 0;
        globalThis.__stats = () => JSON.stringify({ a, b, same: ta === tb, ta });
        export function mount() {
            const layer = __zguiShell.openLayer('panel', { width: 64, height: 32 }, (_root, api) => {
                const tickA = ts => { a++; ta = ts; idA = api.requestAnimationFrame(tickA); };
                const tickB = ts => { b++; tb = ts; idB = api.requestAnimationFrame(tickB); };
                idA = api.requestAnimationFrame(tickA);
                idB = api.requestAnimationFrame(tickB);
                return () => { cancelAnimationFrame(idA); cancelAnimationFrame(idB); };
            });
            return () => __zguiShell.closeLayer(layer);
        }
        "#,
        "",
    )
    .with_capabilities(Capabilities {
        shell_surfaces: true,
        ..Default::default()
    });
    let mut sh = PureShell::new(&shell_fx, false, false);
    sh.cx.offscreens()[0].set_refresh_rate_millihertz(Some(60_000));
    let shell_redraws = pump_held_clock(&mut sh.runtime, &mut sh.host, &sh.cx, &sh.monitors, 32);
    assert!(
        shell_redraws <= 2,
        "pure-shell two-raf must not spin ({shell_redraws} redraws)"
    );
    let sh1: serde_json::Value = serde_json::from_str(&read_stats(&sh.session())).unwrap();
    assert_eq!(
        (sh1["a"].as_u64(), sh1["b"].as_u64(), sh1["same"].as_bool()),
        (Some(1), Some(1), Some(true)),
        "pure-shell layer must deliver 1 tick each at held clock: {sh1}"
    );
    sh.cx.virtual_clock().advance(Duration::from_millis(17));
    assert_eq!(
        pump_held_clock(&mut sh.runtime, &mut sh.host, &sh.cx, &sh.monitors, 16),
        1
    );
    let sh2: serde_json::Value = serde_json::from_str(&read_stats(&sh.session())).unwrap();
    assert_eq!(
        (sh2["a"].as_u64(), sh2["b"].as_u64(), sh2["same"].as_bool()),
        (Some(2), Some(2), Some(true))
    );
    assert!(sh2["ta"].as_f64().unwrap() > sh1["ta"].as_f64().unwrap());
    sh.host.stop_shell_surfaces(&mut sh.runtime, &sh.cx);
    assert!(sh.session().retire().failure.is_none());
}

#[test]
fn in_frame_blob_revocation_requests_redraw_on_sibling_surfaces() {
    use zgui::platform::{AppHandler, Surface};

    let fx = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        let layerA, layerB;
        export function mount() {
            layerA = __zguiShell.openLayer('panel-a', { width: 64, height: 32 }, (_root, api) => {
                api.requestAnimationFrame(() => {});
                return () => {};
            });
            layerB = __zguiShell.openLayer('panel-b', { width: 64, height: 32 }, () => () => {});
            return () => {
                __zguiShell.closeLayer(layerB);
                __zguiShell.closeLayer(layerA);
            };
        }
        "#,
        "",
    )
    .with_capabilities(Capabilities {
        shell_surfaces: true,
        ..Default::default()
    });
    let mut sh = PureShell::new(&fx, false, false);
    // Settle initial mount frames across both surfaces.
    for _ in 0..8 {
        let mut progressed = false;
        for surface in sh.cx.offscreens() {
            if surface.take_pending_redraw() {
                progressed = true;
                sh.host
                    .surface_event(
                        &mut sh.runtime,
                        &sh.cx,
                        surface.id(),
                        SurfaceEvent::RedrawRequested,
                    )
                    .unwrap();
                assert!(
                    sh.host
                        .turn(
                            &mut sh.runtime,
                            &sh.cx,
                            ImageChoice::PackageOnly,
                            &sh.monitors,
                            &no_retry(),
                        )
                        .is_ok(),
                    "unexpected turn error"
                );
            }
        }
        let wakes = sh.cx.drain_wakes();
        if !wakes.is_empty() {
            progressed = true;
            for reason in wakes {
                sh.runtime.wake(&sh.cx, reason);
            }
            assert!(
                sh.host
                    .turn(
                        &mut sh.runtime,
                        &sh.cx,
                        ImageChoice::PackageOnly,
                        &sh.monitors,
                        &no_retry(),
                    )
                    .is_ok(),
                "unexpected turn error"
            );
        }
        if !progressed {
            break;
        }
    }
    let offscreens = sh.cx.offscreens();
    assert_eq!(offscreens.len(), 2, "expected two mounted layer surfaces");
    let surface_a = Arc::clone(&offscreens[0]);
    let surface_b = Arc::clone(&offscreens[1]);
    assert!(!surface_a.has_pending_redraw());
    assert!(!surface_b.has_pending_redraw());

    // Register and revoke a shared blob right before Surface A's in-frame checkpoint runs so
    // `frame_checkpoint()` observes `blobs_revoked` during Surface A's frame.
    let session = sh.session();
    let blob = session
        .image_blobs()
        .register_raw_rgba(1, 1, Arc::new(vec![255, 0, 0, 255]), true)
        .unwrap();
    assert!(session.image_blobs().release(&blob));
    surface_a.request_redraw();
    assert!(surface_a.take_pending_redraw());
    sh.host
        .surface_event(
            &mut sh.runtime,
            &sh.cx,
            surface_a.id(),
            SurfaceEvent::RedrawRequested,
        )
        .unwrap();
    // Drain wakes and run owner turn: Surface B must receive a redraw request even though
    // `frame_checkpoint()` on Surface A already observed the revocation.
    for reason in sh.cx.drain_wakes() {
        sh.runtime.wake(&sh.cx, reason);
    }
    assert!(
        sh.host
            .turn(
                &mut sh.runtime,
                &sh.cx,
                ImageChoice::PackageOnly,
                &sh.monitors,
                &no_retry(),
            )
            .is_ok(),
        "unexpected turn error"
    );
    assert!(
        surface_b.has_pending_redraw(),
        "sibling surface must receive a redraw when an in-frame checkpoint consumes a shared blob revocation"
    );

    sh.host.stop_shell_surfaces(&mut sh.runtime, &sh.cx);
    assert!(sh.session().retire().failure.is_none());
}
