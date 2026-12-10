use super::*;
use crate::test_package::{Fixture, SIMPLE_APP as SIMPLE, channel_waker, make_mount_region};
use js_runtime::new_closure;
use std::{sync::mpsc, time::Duration};
use zgui::geom::{DevicePx, Size};
use zgui::view::{ObservedValue, stub::StubHost};
use zgui_view_dom::DocumentDom;

fn script(session: &Session, source: &str) -> String {
    session.engine.borrow_mut().as_mut().unwrap().evaluate_script(source).unwrap()
}

fn set_global(
    session: &Session,
    name: &str,
    value: impl for<'s, 'i> FnOnce(&mut v8::PinScope<'s, 'i>) -> JsResult<v8::Local<'s, v8::Value>>,
) {
    session.engine.borrow_mut().as_mut().unwrap().with_context(|s| {
        let globals = s.get_current_context().global(s);
        let value = value(s)?;
        v8_helpers::set_prop(s, globals, name, value)
    }).unwrap();
}

fn read_export<T>(
    session: &Session,
    name: &str,
    read: impl for<'s, 'i> FnOnce(&mut v8::PinScope<'s, 'i>, v8::Local<'s, v8::Value>) -> T,
) -> T {
    session.engine.borrow_mut().as_mut().unwrap().with_module(|s, module| {
        let value = v8_helpers::get_prop(s, module, name)?;
        Ok(read(s, value))
    }).unwrap()
}

fn string_export(session: &Session, name: &str) -> String {
    read_export(session, name, |s, value| {
        v8::Local::<v8::String>::try_from(value).unwrap().to_rust_string_lossy(s)
    })
}

fn u32_export(session: &Session, name: &str) -> u32 {
    read_export(session, name, |s, value| {
        assert!(value.is_uint32(), "expected uint32 export {name}");
        value.uint32_value(s).unwrap()
    })
}

fn bool_export(session: &Session, name: &str) -> bool {
    read_export(session, name, |_, value| {
        assert!(value.is_boolean(), "expected boolean export {name}");
        value.is_true()
    })
}

struct Native {
    backend: Rc<DocumentDom>,
    host: Rc<StubHost>,
    region: MountRegion,
    waker: Arc<dyn Waker>,
    wakes: mpsc::Receiver<WakeReason>,
    executor: host_services::Executor,
}

impl Native {
    fn new() -> Self {
        let (backend, host, region) = make_mount_region();
        let (waker, wakes) = channel_waker();
        Self { backend, host, region, waker, wakes, executor: host_services::Executor::new(2, 64).unwrap() }
    }
    fn prepare(&self, package: Rc<Package>, generation: u64) -> Result<Rc<Session>> {
        Session::prepare(self.region.clone(), SessionModule::package(package), generation, self.waker.clone(), SurfaceId::new(7), SessionPolicy::live(self.executor.clone()))
    }
    fn preview(&self, package: Rc<Package>, limits: RuntimeLimits, deadline: Rc<Cell<Instant>>) -> Result<Rc<Session>> {
        let environment = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
        let fixtures = crate::assets::fixture::FixtureRuntime::new(Default::default(), environment.clone());
        Session::prepare(self.region.clone(), SessionModule::package(package), 1, self.waker.clone(), SurfaceId::new(7), SessionPolicy::preview(limits, deadline, environment, fixtures))
    }
    fn text(&self) -> String { self.region.dom.text_content(self.region.root) }
    fn completion(&self, session: &Session) -> host_services::Completion {
        self.wakes.recv_timeout(Duration::from_secs(5)).expect("asset completion did not wake owner");
        session.work.next_completion().expect("wake must follow publication")
    }
}

const RESOURCES: &str = r#"
export const hostApiVersion = 1;
export function mount(root) {
    const label = __zgui.createTextNode('pending');
    const control = __zgui.createElement('control');
    __zgui.insertNode(root, label, null);
    __zgui.insertNode(root, control, null);
    __zgui.setProperty(control, 'onClick', () => {});
    const timer = setTimeout(() => {}, 60000);
    const frame = requestAnimationFrame(() => {});
    const request = __zguiServices.readTextAsset('test.txt');
    request.promise.then(value => __zgui.replaceText(label, value));
    return () => {
        clearTimeout(timer); cancelAnimationFrame(frame); request.cancel();
        __zgui.setProperty(control, 'onClick', null); __zgui.clearRoot(root);
        if (globalThis.throwCleanup) throw Error('cleanup failed');
    };
}
"#;

fn accept_service_peer(listener: &std::os::unix::net::UnixListener) -> std::os::unix::net::UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((peer, _)) => return peer,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("socket worker did not connect: {e}"),
        }
    }
}

#[test]
fn locale_service_resolves_civil_gaps_and_folds_without_ambient_defaults() {
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        const api = __zguiServices;
        try { api.getSystemTimeZone(); throw Error('allowed at top level'); } catch (e) { if (!(e instanceof TypeError)) throw e; }
        export function mount() {
            const eq = (a, b) => { if (a !== b) throw Error(`${a} != ${b}`); };
            const range = fn => { try { fn(); } catch (e) { if (e instanceof RangeError) return; throw e; } throw Error('expected RangeError'); };
            const tz = 'America/New_York';
            const from = (m, d, h, dis = 'compatible') => api.fromZonedDateTime({year: 2026, month: m, day: d, hour: h, minute: 30}, tz, {disambiguation: dis});
            eq(api.getSystemTimeZone(), 'UTC'); eq(api.getSystemLocale(), 'en-US');
            eq(api.isValidTimeZone(tz), true); eq(api.isValidTimeZone('../../etc/passwd'), false); eq(api.isValidTimeZone('+01:00'), false);
            eq(from(3, 8, 2), Date.UTC(2026, 2, 8, 7, 30));
            eq(from(3, 8, 2, 'earlier'), Date.UTC(2026, 2, 8, 6, 30));
            eq(from(11, 1, 1, 'earlier'), Date.UTC(2026, 10, 1, 5, 30));
            eq(from(11, 1, 1, 'later'), Date.UTC(2026, 10, 1, 6, 30));
            range(() => from(3, 8, 2, 'reject')); range(() => from(11, 1, 1, 'reject')); range(() => from(2, 30, 0)); range(() => api.toZonedDateTime(NaN));
            const parts = api.toZonedDateTime(from(3, 8, 2) + 42, tz);
            eq(`${parts.hour}:${parts.millisecond}:${parts.dayOfWeek}:${parts.offsetSeconds}:${parts.inDst}:${parts.timeZone}`, `3:42:7:-14400:true:${tz}`);
            const beforeGap = from(3, 7, 2);
            eq(api.addZonedDuration(beforeGap, {days: 1, minutes: 15}, {timeZone: tz, disambiguation: 'earlier'}), Date.UTC(2026, 2, 8, 6, 45));
            eq(api.addZonedDuration(beforeGap, {hours: 24}, {timeZone: tz}), from(3, 8, 2));
            range(() => api.addZonedDuration(beforeGap, {days: 1}, {timeZone: tz, disambiguation: 'reject'}));
            return () => {};
        }
    "#, "");
    let native = Native::new();
    let session = native.preview(fixture.package(), RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)))).unwrap();
    session.mount().unwrap();
}

#[test]
fn rejected_shell_stylesheets_fault_strictly_without_replacing_the_previous_sheet() {
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        export function mount() {
            __zguiShell.installStylesheet('theme', 'text { color: red }');
            const id = __zguiShell.openLayer('panel', {}, () => () => {});
            return () => __zguiShell.closeLayer(id);
        }
        export function invalidCss() { __zguiShell.installStylesheet('theme', 'text { width: invalid }'); }
        export function forbiddenUrl() { try { __zguiShell.installStylesheet('theme', ':root { --i: url("image.png") }'); } catch { return; } throw Error('accepted'); }
    "#, "").with_capabilities(crate::package::Capabilities { shell_surfaces: true, ..Default::default() });
    let native = Native::new();
    let env = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
    let fixtures = crate::assets::fixture::FixtureRuntime::new(Default::default(), env.clone());
    let policy = SessionPolicy::preview(RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5))), env, fixtures);
    let session = Session::prepare_shell(Fonts::shipped_only(), AppTimers::default(), SessionModule::package(fixture.package()), 1, native.waker.clone(), policy).unwrap();
    session.mount().unwrap();
    for (export, code) in [("invalidCss", "STYLESHEET_PARSE_INVALID"), ("forbiddenUrl", "STYLESHEET_IMAGE_URL_FORBIDDEN")] {
        assert!(matches!(&session.invoke(export), Err(SessionError::Style { code: "E_STYLE", details, .. }) if details["code"] == code && details["sheet"] == "shell:1:theme"));
    }
    let id = *session.shell.specs().first_key_value().unwrap().0;
    session.attach_layer(id, "panel".into(), native.region.clone(), SurfaceId::new(7), None, None).unwrap();
    for export in ["invalidCss", "forbiddenUrl"] {
        assert!(matches!(session.invoke(export), Err(SessionError::Style { code: "E_STYLE", .. })));
        assert_eq!(native.host.stylesheet("shell:1:theme").as_deref(), Some("text { color: red }"));
    }
}

#[test]
fn detaching_region_and_dismissing_popup_fence_disposal_work() {
    let detach_fx = Fixture::new(r#"export const hostApiVersion = 1; const msgs = [];
        export function mount() {
            const id = __zguiShell.openLayer('panel', {}, () => () => {
                queueMicrotask(() => {
                    try { __zguiShell.openLayer('bad', {}, () => () => {}); }
                    catch (e) { msgs.push(e.message); }
                });
                for (const fn of [
                    () => __zguiShell.openLayer('f', {}, () => () => {}),
                    () => __zguiShell.openPopup('f', { parent: 'panel', anchorRect: { x: 0, y: 0, width: 1, height: 1 }, width: 20, height: 20 }, () => () => {}, () => {}),
                    () => setTimeout(() => {}, 0),
                ]) { try { fn(); } catch (e) { msgs.push(e.message); } }
            });
            return () => __zguiShell.closeLayer(id);
        }
        export function queueUpdate() {
            queueMicrotask(() => { __zguiShell.openLayer('queued', {}, () => () => {}); });
        }
        export function check() {
            if (msgs.length !== 4 || ![0, 2, 3].every(i => msgs[i].includes('disposal'))) throw Error(JSON.stringify(msgs));
            const next = __zguiShell.openLayer('next', {}, () => () => {}); __zguiShell.closeLayer(next);
        }
    "#, "").with_capabilities(crate::package::Capabilities { shell_surfaces: true, ..Default::default() });
    let native = Native::new();
    let s1 = Session::prepare_shell(Fonts::shipped_only(), AppTimers::default(), SessionModule::package(detach_fx.package()), 1, native.waker.clone(), SessionPolicy::live(native.executor.clone())).unwrap();
    s1.mount().unwrap();
    let id = *s1.shell.specs().first_key_value().unwrap().0;
    s1.attach_layer(id, "panel".into(), native.region.clone(), SurfaceId::new(7), None, None).unwrap();
    s1.invoke("queueUpdate").unwrap();
    s1.detach_layer(id).unwrap();
    assert!(s1.shell.specs().values().any(|spec| spec.name == "queued"));
    s1.invoke("check").unwrap();

    // Popup dismissal isolates deferred disposal microtasks from active queued jobs & owner onDismiss.
    let popup_fx = Fixture::new(r#"export const hostApiVersion = 1;
        const spec = { parent: 'panel', anchorRect: { x: 0, y: 0, width: 1, height: 1 }, width: 20, height: 20, offset: { x: 0, y: 0 }, anchor: 'bottom-left', gravity: 'bottom-right', slide: true, flip: true, resize: false, grab: false, reactive: false };
        let refused = 0;
        export function mount() {
            const panel = __zguiShell.openLayer('panel', {}, () => () => {});
            const popup = __zguiShell.openPopup('menu', spec, () => () => {
                queueMicrotask(() => queueMicrotask(() => {
                    for (const f of [() => __zguiShell.openLayer('bad', {}, () => () => {}), () => __zguiShell.openPopup('bad', spec, () => () => {}, () => {})]) {
                        try { f(); } catch (e) { if (e.message === 'shell work is unavailable during disposal') refused++; else throw e; }
                    }
                }));
            }, () => { __zguiShell.openLayer('replacement', {}, () => () => {}); if (refused !== 2) throw Error('escaped'); });
            return () => { __zguiShell.closePopup(popup); __zguiShell.closeLayer(panel); };
        }
        export function queueUpdate() { queueMicrotask(() => { __zguiShell.openLayer('queued', {}, () => () => {}); }); }
    "#, "").with_capabilities(crate::package::Capabilities { shell_surfaces: true, ..Default::default() });
    let native = Native::new();
    let s2 = Session::prepare_shell(Fonts::shipped_only(), AppTimers::default(), SessionModule::package(popup_fx.package()), 1, native.waker.clone(), SessionPolicy::live(native.executor.clone())).unwrap();
    s2.mount().unwrap();
    let (pid, _) = s2.shell.popup_specs().pop_front().unwrap();
    s2.attach_layer(pid, "menu".into(), native.region.clone(), SurfaceId::new(7), None, None).unwrap();
    s2.invoke("queueUpdate").unwrap();
    s2.dismiss_popup(pid, || s2.detach_layer(pid)).unwrap();
    let specs = s2.shell.specs();
    let names: Vec<_> = specs.values().map(|sp| sp.name.as_str()).collect();
    assert_eq!(names, ["panel", "queued", "replacement"]);
}

#[test]
fn preflight_rejects_side_effects_drains_pure_init_enforces_generation_and_budget() {
    let good = Fixture::new(SIMPLE, "text { color: red }");
    let native = Native::new();
    let active = native.prepare(good.package(), 1).unwrap();
    active.mount().unwrap();
    let counts = active.counts();
    for (idx, prefix) in [
        "throw Error('eval');",
        "__zgui.createTextNode('forbidden');",
        "setTimeout(() => {}, 0);",
        "requestAnimationFrame(() => {});",
        "__zguiServices.readTextAsset('test.txt');",
        "__zgui.observeGeometry(mountRoot, 'borderSize', () => {});",
        "Promise.resolve().then(() => __zgui.createTextNode('forbidden'));",
        "Promise.resolve().then(() => setTimeout(() => {}, 0));",
        "queueMicrotask(function again() { queueMicrotask(again); });",
    ].into_iter().enumerate() {
        let cand = Fixture::new(&format!("{prefix}\n{SIMPLE}"), "text { color: blue }");
        assert!(native.prepare(cand.package(), idx as u64 + 2).is_err());
        assert_eq!((native.text().as_str(), active.counts()), ("active", counts.clone()));
        assert_eq!(native.host.stylesheet("application:0").as_deref(), Some("text { color: red }"));
    }
    active.retire();

    // Pure init microtasks drain + handled rejections pass + safe integer generation enforced.
    let pure = Fixture::new(r#"export const hostApiVersion = 1;
        const g = __zguiShell.getSessionGeneration(); let ok = false;
        Promise.reject(Error('handled')).catch(() => {});
        Promise.resolve().then(() => { ok = true; });
        export function mount(root) { __zgui.insertNode(root, __zgui.createTextNode(`${ok}:${g}`), null); return () => __zgui.clearRoot(root); }
    "#, "");
    for generation in [1_u64, 9_007_199_254_740_991] {
        let s = native.prepare(pure.package(), generation).unwrap();
        s.mount().unwrap();
        assert_eq!(native.text(), format!("true:{generation}"));
        s.retire();
    }
    assert!(matches!(native.prepare(pure.package(), 9_007_199_254_740_992), Err(SessionError::InvalidState(m)) if m.contains("generation")));

    // An unbounded preflight microtask checkpoint is interrupted by the watchdog.
    let loop_fx = Fixture::new(&format!("queueMicrotask(function a() {{ queueMicrotask(a); }});\n{SIMPLE}"), "");
    let limits = RuntimeLimits { job_timeout: Duration::from_millis(50), ..Default::default() };
    let err = native.preview(loop_fx.package(), limits, Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)))).err().unwrap();
    assert!(matches!(err, SessionError::Diagnostic(d) if d.kind == js_runtime::DiagnosticKind::Interrupted && d.phase == "pending job"));
}

#[test]
fn retired_candidates_preserve_successor_styles_and_cleanup_runs_once_even_on_fault() {
    let first = Fixture::new(SIMPLE, "text { color: red }");
    let second = Fixture::new(SIMPLE, "text { color: green }");
    let native = Native::new();
    let retired = native.prepare(first.package(), 1).unwrap();
    retired.mount().unwrap();
    retired.retire();
    let active = native.prepare(second.package(), 2).unwrap();
    active.mount().unwrap();
    assert!(active.mount().is_err());
    drop(native.prepare(first.package(), 3).unwrap());
    retired.retire();
    drop(retired);
    assert_eq!((native.text().as_str(), native.host.stylesheet("application:0").as_deref()), ("active", Some("text { color: green }")));
    active.retire();
    assert_eq!(active.counts(), ResourceCounts::default());

    // Repeated generations release native + JS resources even when cleanup throws.
    let res_fx = Fixture::new(RESOURCES, "text { color: red }");
    let pkg = res_fx.package();
    for generation in 1..=4 {
        let s = native.prepare(pkg.clone(), generation).unwrap();
        s.engine.borrow_mut().as_mut().unwrap().evaluate_script("globalThis.throwCleanup = true; 'ok'").unwrap();
        s.mount().unwrap();
        let nodes = native.backend.children(native.region.root);
        let r1 = s.retire();
        let r2 = s.retire();
        assert_eq!((r1.counts, r2.counts, r1.failure == r2.failure), (ResourceCounts::default(), ResourceCounts::default(), true));
        assert!(matches!(&r1.failure, Some(RetirementFailure::Cleanup(c)) if c.phase == "cleanup" && c.message == "cleanup failed"));
        native.backend.end_frame();
        assert!(native.backend.children(native.region.root).is_empty() && native.backend.handler_count() == 0);
        for node in nodes { assert!(!native.region.dom.is_live(node)); }
    }

    // Faulted tree still runs JS cleanup exactly once.
    let fault_fx = Fixture::new("export const hostApiVersion = 1; export function mount(root) { __zgui.insertNode(root, __zgui.createTextNode('a'), null); return () => { queueMicrotask(cleanupHook); __zgui.clearRoot(root); }; } export function advance() { throw Error('boom'); }", "");
    let s = native.prepare(fault_fx.package(), 10).unwrap();
    let calls = Rc::new(Cell::new(0));
    let c = calls.clone();
    set_global(&s, "cleanupHook", |s| {
        Ok(new_closure(s, move |_, _, _| c.set(c.get() + 1))?.into())
    });
    s.mount().unwrap();
    assert!(s.invoke("advance").is_err() && s.bridge().is_disposed());
    s.retire(); s.retire();
    assert_eq!((calls.get(), s.counts()), (1, ResourceCounts::default()));
}

#[test]
fn image_handles_enforce_budgets_copy_views_wake_once_and_report_leaks() {
    use zgui::runtime::image_policy::BlobEntry;
    let native = Native::new();

    // 1. Host transport bytes register without a package and free on retirement.
    let bytes: Arc<[u8]> = Arc::from(&b"transport"[..]);
    let held = Arc::downgrade(&bytes);
    let inline = Session::prepare(native.region.clone(), SessionModule::inline("t", SIMPLE, vec![]), 1, native.waker.clone(), SurfaceId::new(7), SessionPolicy::live(native.executor.clone())).unwrap();
    assert!(inline.work.register_image_bytes(Arc::clone(&bytes)).is_err());
    inline.mount().unwrap();
    assert!(inline.work.register_image_bytes(bytes).unwrap().starts_with("zgui-blob://"));
    assert_eq!(inline.retire().counts.image_handles, 1);
    assert!(held.upgrade().is_none() && inline.work.register_image_bytes(Arc::from(&b"late"[..])).is_err());

    // 2. Direct encoded + raw pixel registration share 64 MiB / 64-handle cap, copy subarray, reject detached buffers.
    let img_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        const { registerImageBytes: enc, registerImagePixels: raw } = __zguiServices;
        const rejects = (T, fn) => { try { fn(); } catch (e) { if (e instanceof T) return; throw e; } throw Error('expected ' + T.name); };
        const detached = new Uint8Array(1); detached.buffer.transfer();
        rejects(TypeError, () => enc(detached));
        rejects(RangeError, () => enc(new Uint8Array()));
        rejects(RangeError, () => enc(new Uint8Array(8 * 1024 * 1024 + 1)));
        rejects(TypeError, () => { const v = new Uint8Array(4); raw(v, 1, 1, { get premultiplied() { v.buffer.transfer(); return true; } }); });
        rejects(RangeError, () => raw(new Uint8Array(4), 1, 2));

        const full = new Uint8Array(8 * 1024 * 1024);
        const imgs = Array.from({ length: 7 }, () => enc(full));
        const r = raw(full, 2048, 1024);
        rejects(RangeError, () => enc(new Uint8Array(1)));
        rejects(RangeError, () => raw(new Uint8Array(4), 1, 1));
        r.release(); r.release();
        for (const h of imgs) h.release();

        const small = Array.from({ length: 63 }, () => enc(new Uint8Array(1)));
        const backing = new Uint8Array([99, 10, 20, 30, 128, 99]);
        globalThis.rawImg = raw(backing.subarray(1, 5), 1, 1, { premultiplied: true });
        backing.fill(0);
        rejects(RangeError, () => enc(new Uint8Array(1)));
        for (const h of small) h.release();
        return () => rawImg.release();
    }"#, "");
    let s = native.preview(img_fx.package(), RuntimeLimits { entry_timeout: Duration::from_secs(2), ..Default::default() }, Rc::new(Cell::new(Instant::now() + Duration::from_secs(10)))).unwrap();
    s.mount().unwrap();
    let src = s.engine.borrow_mut().as_mut().unwrap().evaluate_script("rawImg.src").unwrap();
    let Some(BlobEntry::RawRgba(img)) = s.image_blobs().lookup_entry(&src) else { panic!("missing raw blob") };
    assert!(img.premultiplied && img.pixels.as_slice() == [10, 20, 30, 128]);
    let rep = s.retire();
    assert_eq!((rep.before.image_handles, rep.counts.image_handles), (1, 0));

    // 3. Asset image handle release wakes owner surface once; unclosed handle reported on retirement.
    let asset_fx = Fixture::new("export const hostApiVersion = 1; export function mount() { const a = __zguiServices.registerImageAsset('test.txt'); __zguiServices.registerImageAsset('test.txt'); globalThis.rel = a.release; return () => {}; }", "");
    let s = native.prepare(asset_fx.package(), 2).unwrap();
    s.mount().unwrap();
    while native.wakes.try_recv().is_ok() {}
    s.engine.borrow_mut().as_mut().unwrap().evaluate_script("rel(); rel(); 'ok'").unwrap();
    assert!(matches!(native.wakes.try_recv().unwrap(), WakeReason::ReactiveWork { surfaces } if surfaces.as_ref() == [s.surface()]));
    assert!(native.wakes.try_recv().is_err());
    assert_eq!(s.retire().counts.image_handles, 1);
    assert_eq!(s.counts(), ResourceCounts::default());
}

#[test]
fn zero_capability_packages_deny_external_and_shell_mutations() {
    let ext = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        for (const fn of [
            () => __zguiServices.connectUnixSocket('/tmp/no-such.sock', { framing: 'line', onMessage() {} }),
            () => __zguiServices.spawnCommand('/bin/true', []),
            () => __zguiServices.onControlMessage(() => 'x'),
        ]) { try { fn(); throw Error('allowed'); } catch (e) { if (e.code !== 'PermissionDenied') throw e; } }
        return () => {};
    }"#, "");
    let native = Native::new();
    let s = native.prepare(ext.package(), 1).unwrap();
    s.mount().unwrap();
    assert_eq!(s.retire().counts, ResourceCounts::default());

    for op in [
        "__zguiShell.openLayer('bar', {}, () => () => {})",
        "__zguiShell.updateLayer(1, {})",
        "__zguiShell.closeLayer(1)",
        "__zguiShell.setInputRegion(1, 'empty')",
        "__zguiShell.requestSessionLock(() => {})",
        "__zguiShell.openLock('locker', 'A', () => () => {})",
        "__zguiShell.closeLock(1)",
    ] {
        let fx = Fixture::new(&format!("export const hostApiVersion = 1; export function mount() {{ try {{ {op}; }} catch (e) {{ if (e.code !== 'E_CAPABILITY') throw e; return () => {{}}; }} throw Error('allowed'); }}"), "");
        let live = native.prepare(fx.package(), 1).unwrap();
        live.mount().unwrap();
        assert_eq!(live.retire().counts, ResourceCounts::default());
        let prev = native.preview(fx.package(), RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)))).unwrap();
        assert!(matches!(prev.mount(), Err(SessionError::Contract(ContractFailure { code: "E_CAPABILITY", .. }))));
        assert_eq!(prev.retire().counts, ResourceCounts::default());
    }
}

#[test]
fn template_resolution_rejects_missing_or_insecure_runtime_before_evaluation() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new("throw Error('must not evaluate');", "").with_capabilities(crate::package::Capabilities {
        image_prefixes: vec!["$XDG_RUNTIME_DIR/z-shell/media".into()], ..Default::default()
    });
    let native = Native::new();
    let package = fixture.package();
    let (runtime, insecure, sticky, alias) = (package.directory.join("private"), package.directory.join("public"), package.directory.join("sticky"), package.directory.join("alias"));
    for (dir, mode) in [(&runtime, 0o700), (&insecure, 0o755), (&sticky, 0o1700)] {
        std::fs::create_dir(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    symlink(&runtime, &alias).unwrap();
    for (provided, reason) in [(None, "must be set"), (Some(alias.as_path()), "must be canonical"), (Some(insecure.as_path()), "mode 0700"), (Some(sticky.as_path()), "mode 0700")] {
        let err = ResolvedCapabilities::live(&package.manifest.capabilities, &RuntimeBindings::default(), |k| {
            (k == "XDG_RUNTIME_DIR").then(|| provided.map(|p| p.as_os_str().to_owned())).flatten()
        }).unwrap_err();
        assert!(err.code == "E_CAPABILITY" && err.message.contains("XDG_RUNTIME_DIR") && err.message.contains(reason), "{provided:?}: {err}");
    }
    let err = native.preview(package, RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)))).err().unwrap();
    assert!(matches!(err, SessionError::Contract(f) if f.code == "E_CAPABILITY" && f.message.contains("XDG_RUNTIME_DIR")));
}

#[test]
fn live_resolution_expands_display_templates_and_only_allowlisted_bindings() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(SIMPLE, "");
    let package = fixture.package();
    std::fs::set_permissions(&package.directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = package.directory.to_str().unwrap();
    let decls = crate::package::Capabilities {
        image_prefixes: vec!["$XDG_RUNTIME_DIR/z-shell/media".into(), "$XDG_DATA_HOME/icons".into()],
        unix_sockets: vec!["$XDG_RUNTIME_DIR/z-shell/host-${WAYLAND_DISPLAY}.sock".into(), "$HOME/$WAYLAND_DISPLAY/shell.sock".into()],
        named_sockets: vec!["niri".into(), "status".into()],
        ..Default::default()
    };
    let resolve = |bindings: &RuntimeBindings, display: Option<&str>, data: Option<&str>| {
        ResolvedCapabilities::live(&decls, bindings, |k| match k {
            "XDG_RUNTIME_DIR" | "HOME" => Some(root.into()),
            "XDG_DATA_HOME" => data.map(Into::into),
            "WAYLAND_DISPLAY" => display.map(Into::into),
            "NIRI_SOCKET" => Some("/run/allowlisted.sock".into()),
            k => panic!("unexpected lookup {k}"),
        })
    };
    let mut cli = RuntimeBindings::default();
    let env = resolve(&cli, Some("wayland-2"), None).unwrap();
    assert_eq!(env.image_prefixes(), [format!("{root}/z-shell/media"), format!("{root}/.local/share/icons")]);
    assert_eq!(env.unix_sockets(), [format!("{root}/z-shell/host-wayland-2.sock"), format!("{root}/wayland-2/shell.sock")]);
    assert_eq!((env.named_sockets()["niri"].as_deref(), env.named_sockets()["status"].as_deref()), (Some("/run/allowlisted.sock"), None));

    crate::runtime_capabilities::add_socket_binding(&mut cli.sockets, "niri=/run/explicit.sock").unwrap();
    crate::runtime_capabilities::add_socket_binding(&mut cli.sockets, "other=/run/other.sock").unwrap();
    let explicit = resolve(&cli, Some("wayland-2"), Some(root)).unwrap();
    assert!(explicit.allows_socket("/run/explicit.sock") && !explicit.allows_socket("/run/allowlisted.sock") && !explicit.allows_socket("/run/other.sock"));
    for bad in [None, Some(""), Some("."), Some(".."), Some("a/b"), Some("a\\b")] {
        assert!(resolve(&cli, bad, None).unwrap_err().message.contains("WAYLAND_DISPLAY"));
    }
    for bad in ["relative", &format!("{root}/missing"), ""] {
        assert!(resolve(&cli, Some("wayland-2"), Some(bad)).unwrap_err().message.contains("XDG_DATA_HOME"));
    }
}

#[test]
fn session_queries_named_socket_before_mount_and_connects_to_its_bound_path() {
    use std::{io::Read, os::unix::net::UnixListener};
    let fixture = Fixture::new(r#"export const hostApiVersion = 1;
        const s = __zguiServices;
        const ep = s.getAuthorizedEndpoint('niri');
        if (s.getAuthorizedEndpoint('optional') !== null) throw Error('optional not null');
        const snap = s.getResolvedCapabilities().namedSockets;
        if (snap.niri !== ep || snap.optional !== null || snap.hidden !== undefined) throw Error('bad snapshot');
        for (const name of ['hidden', 'x'.repeat(8192), '\uD800']) {
            try { s.getAuthorizedEndpoint(name); throw Error('allowed'); } catch (e) { if (e.code !== 'E_CAPABILITY') throw e; }
        }
        export function mount(root) {
            __zgui.insertNode(root, __zgui.createTextNode(ep), null);
            const sock = s.connectUnixSocket(ep, { framing: 'line', onMessage() {} });
            sock.send('ready');
            return () => { sock.close(); __zgui.clearRoot(root); };
        }
    "#, "").with_capabilities(crate::package::Capabilities { named_sockets: vec!["niri".into(), "optional".into()], ..Default::default() });
    let package = fixture.package();
    let path = package.directory.join("explicit.sock");
    let mut bindings = RuntimeBindings::default();
    crate::runtime_capabilities::add_socket_binding(&mut bindings.sockets, &format!("niri={}", path.display())).unwrap();
    crate::runtime_capabilities::add_socket_binding(&mut bindings.sockets, "hidden=/tmp/ignored.sock").unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    let native = Native::new();
    let policy = SessionPolicy::live(native.executor.clone()).with_runtime_bindings(bindings);
    let session = Session::prepare(native.region.clone(), SessionModule::package(package), 1, native.waker.clone(), SurfaceId::new(7), policy).unwrap();
    session.mount().unwrap();
    assert_eq!(native.text(), path.to_str().unwrap());
    let mut peer = accept_service_peer(&listener);
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut msg = [0; 6];
    peer.read_exact(&mut msg).unwrap();
    assert_eq!(&msg, b"ready\n");
    assert_eq!(session.retire().counts, ResourceCounts::default());
}

#[test]
fn live_command_socket_framing_leaks_and_control_channel() {
    use std::{io::{Read, Write}, os::unix::net::UnixListener};
    let native = Native::new();

    // 1. Command argv is bounded, snapshotted, and passed literally without shell interpolation.
    let cmd_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const spawn = __zguiServices.spawnCommand;
        const expect = (fn, code) => { try { fn(); } catch (e) { if (e.code === code) return; throw e; } throw Error(code); };
        expect(() => spawn('/usr/bin/printf', []), 'PermissionDenied');
        const tooLong = Array(65); Object.defineProperty(tooLong, 0, { get() { throw Error('read past cap'); } });
        expect(() => spawn('printf', tooLong), 'TooLarge');
        expect(() => spawn('printf', ['\ud800']), 'InvalidUtf8');
        const args = ['%s']; Object.defineProperty(args, 1, { get() { args.length = 65; return '$(printf wrong);*'; } });
        const label = __zgui.createTextNode('pending'); __zgui.insertNode(root, label, null);
        const req = spawn('printf', args);
        req.promise.then(({status, stdout, stderr}) => __zgui.replaceText(label, `${status}:${stdout}:${stderr}`));
        return () => { req.cancel(); __zgui.clearRoot(root); };
    }"#, "").with_capabilities(crate::package::Capabilities { commands: vec!["printf".into()], ..Default::default() });
    let s = native.prepare(cmd_fx.package(), 1).unwrap();
    s.mount().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while native.text() == "pending" {
        native.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        s.checkpoint().unwrap();
    }
    assert_eq!(native.text(), "0:$(printf wrong);*:");
    assert_eq!(s.retire().counts, ResourceCounts::default());

    // 2. Live length framing routes SVG as image handle and closes on malformed UTF-8.
    let sock_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const label = __zgui.createTextNode('pending'); __zgui.insertNode(root, label, null);
        const seen = []; let img;
        const sock = __zguiServices.connectUnixSocket(socketPath, {
            framing: 'length', onMessage(t) { seen.push('m:' + t); }, onBinaryImage(h) { img = h; seen.push(h.src); },
            onClose(e) { __zgui.replaceText(label, [e?.code, ...seen].join('|')); }
        });
        return () => { sock.close(); img?.release(); __zgui.clearRoot(root); };
    }"#, "");
    let path = sock_fx.package().directory.join("service.sock");
    let sp = path.to_str().unwrap().to_owned();
    let sock_fx = sock_fx.with_capabilities(crate::package::Capabilities { unix_sockets: vec![sp.clone()], ..Default::default() });
    let s = native.prepare(sock_fx.package(), 2).unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    set_global(&s, "socketPath", |s| Ok(v8_helpers::alloc_string(s, &sp)?.into()));
    s.mount().unwrap();
    let mut peer = accept_service_peer(&listener);
    peer.write_all(b"\x00\x00\x00\x07\x01<svg/>\x00\x00\x00\x02\x00\xff").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while native.text() == "pending" {
        native.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        s.checkpoint().unwrap();
    }
    let text = native.text();
    let (err, src) = text.split_once('|').unwrap();
    assert!(err == "InvalidUtf8" && src.starts_with("zgui-blob://") && !src.contains('|'));
    assert_eq!(s.retire().counts, ResourceCounts::default());

    // 3. Leaked socket/process/control registrations are sampled then closed on retirement.
    let leak_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        __zguiServices.connectUnixSocket(socketPath, { framing: 'line', onMessage() {} }).send('ready');
        __zguiServices.spawnCommand('sleep', ['60'], { stream: true });
        __zguiServices.onControlMessage(() => 'first')();
        __zguiServices.onControlMessage(() => 'leaked');
        return () => {};
    }"#, "");
    let lpath = leak_fx.package().directory.join("leak.sock");
    let lsp = lpath.to_str().unwrap().to_owned();
    let leak_fx = leak_fx.with_capabilities(crate::package::Capabilities { unix_sockets: vec![lsp.clone()], commands: vec!["sleep".into()], control_channel: true, ..Default::default() });
    let s = native.prepare(leak_fx.package(), 3).unwrap();
    let listener = UnixListener::bind(&lpath).unwrap();
    set_global(&s, "socketPath", |s| Ok(v8_helpers::alloc_string(s, &lsp)?.into()));
    s.mount().unwrap();
    let mut peer = accept_service_peer(&listener);
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0; 6];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ready\n");
    assert_eq!(s.retire().counts, ResourceCounts { unix_sockets: 1, child_processes: 1, control_listeners: 1, ..Default::default() });
    assert_eq!(peer.read(&mut buf).unwrap(), 0);
    assert_eq!(s.counts(), ResourceCounts::default());

    // 4. Control channel updates tree and replies from a Bridge turn.
    let ctl_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const label = __zgui.createTextNode('waiting'); __zgui.insertNode(root, label, null);
        const unsub = __zguiServices.onControlMessage(args => { __zgui.replaceText(label, `${args[0]}:${args[1]}`); return { received: args }; });
        return () => { unsub(); __zgui.clearRoot(root); };
    }"#, "").with_capabilities(crate::package::Capabilities { control_channel: true, ..Default::default() });
    let pkg = ctl_fx.package();
    let cpath = pkg.directory.join("control.sock");
    let s = native.prepare(pkg, 4).unwrap();
    s.mount().unwrap();
    let (wake, queued) = mpsc::channel();
    let listener = host_services::control::Listener::start(
        UnixListener::bind(&cpath).unwrap(),
        |frame| serde_json::from_str(frame).map_err(|e| e.to_string()),
        |resp| Ok(resp.unwrap_or_else(|e| e).as_bytes().to_vec()),
        move || { let _ = wake.send(()); },
    ).unwrap();
    let peer = std::thread::spawn(move || {
        let client = host_services::control::connect(&cpath).unwrap();
        host_services::control::exchange(client, br#"["hello world","--flag"]"#).unwrap()
    });
    queued.recv_timeout(Duration::from_secs(5)).unwrap();
    s.offer_control(listener.try_recv().unwrap());
    assert_eq!((s.checkpoint_queue_depth(), native.text().as_str()), (1, "waiting"));
    s.checkpoint().unwrap();
    assert_eq!(native.text(), "hello world:--flag");
    assert_eq!(peer.join().unwrap(), br#"{"received":["hello world","--flag"]}"#);
    assert_eq!(s.retire().counts, ResourceCounts::default());
}

#[test]
fn completion_retained_across_reload_and_promise_cancellation_isolation() {
    let fx = Fixture::new(RESOURCES, "");
    let native = Native::new();
    let first = native.prepare(fx.package(), 1).unwrap();
    first.mount().unwrap();
    let late = native.completion(&first);
    first.retire();
    let second = native.prepare(fx.package(), 2).unwrap();
    second.mount().unwrap();
    let current = native.completion(&second);
    assert!(late.request_id == current.request_id && late.generation != current.generation);
    second.bridge().run_turn(second.engine.borrow_mut().as_mut().unwrap().turn(), |_, js| js.with_context(|s| second.work.settle(s, late))).unwrap();
    second.checkpoint().unwrap();
    assert_eq!((native.text().as_str(), second.counts().requests), ("pending", 1));
    second.bridge().run_turn(second.engine.borrow_mut().as_mut().unwrap().turn(), |_, js| js.with_context(|s| second.work.settle(s, current))).unwrap();
    second.checkpoint().unwrap();
    assert_eq!((native.text().as_str(), second.counts().requests), ("completed", 0));
    second.retire();

    // Promise cancellation runs between ready service completions.
    let native2 = Native::new();
    let fx2 = Fixture::new(SIMPLE, "");
    let s = native2.prepare(fx2.package(), 3).unwrap();
    s.mount().unwrap();
    while native2.wakes.try_recv().is_ok() {}
    script(&s, r#"
        globalThis.resolved = 0;
        const reqs = Array.from({ length: 4 }, () => __zguiServices.readTextAsset('test.txt'));
        for (const r of reqs) r.promise.then(() => { resolved++; for (const o of reqs) o.cancel(); }, () => {});
        'ok'
    "#);
    for _ in 0..4 { native2.wakes.recv_timeout(Duration::from_secs(5)).unwrap(); }
    for _ in 0..16 {
        s.checkpoint().unwrap();
        if s.counts().requests == 0 && !s.engine.borrow().as_ref().unwrap().checkpoint_due() { break; }
    }
    assert_eq!(script(&s, "String(resolved)"), "1");
    s.retire();
}

#[test]
fn preview_contract_failures_rejections_and_cleanup_deadline_precedence() {
    let native = Native::new();
    let dl = || Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)));

    // 1. Caught & uncaught fixture violations fail preflight/mount/checkpoint and stay sticky; returned disposer still runs.
    let pre = Fixture::new(&format!("try {{ __zguiServices.readTextAsset('test.txt'); }} catch {{}}\n{SIMPLE}"), "");
    assert!(matches!(native.preview(pre.package(), RuntimeLimits::default(), dl()), Err(SessionError::Contract(f)) if f.code == "E_FIXTURE_MISSING_SERVICE"));

    let mnt = Fixture::new("export const hostApiVersion = 1; export function mount() { try { __zguiServices.readTextAsset('test.txt'); } catch {} return () => recordCleanup(); }", "");
    let s = native.preview(mnt.package(), RuntimeLimits::default(), dl()).unwrap();
    let cleanups = Rc::new(Cell::new(0));
    let c = cleanups.clone();
    set_global(&s, "recordCleanup", |s| {
        Ok(new_closure(s, move |_, _, _| c.set(c.get() + 1))?.into())
    });
    assert!(matches!(s.mount(), Err(SessionError::Contract(f)) if f.code == "E_FIXTURE_MISSING_SERVICE"));
    s.retire(); s.retire();
    assert_eq!((cleanups.get(), s.counts()), (1, ResourceCounts::default()));
    while native.wakes.try_recv().is_ok() {}
    s.frame_checkpoint();
    assert!(native.wakes.try_recv().is_err());

    // 2. Unreported contract in cleanup beats cleanup exception; reported contract lets cleanup exception surface.
    let unrep = Fixture::new("export const hostApiVersion = 1; export function mount() { return () => { try { __zguiServices.readTextAsset('test.txt'); } catch {} throw Error('boom'); }; }", "");
    let s1 = native.preview(unrep.package(), RuntimeLimits::default(), dl()).unwrap();
    s1.mount().unwrap();
    assert!(matches!(s1.retire().failure, Some(RetirementFailure::Contract(c)) if c.code == "E_FIXTURE_MISSING_SERVICE"));

    let rep = Fixture::new("export const hostApiVersion = 1; export function mount() { try { __zguiServices.readTextAsset('test.txt'); } catch {} return () => { throw Error('after contract'); }; }", "");
    let s2 = native.preview(rep.package(), RuntimeLimits::default(), dl()).unwrap();
    assert!(matches!(s2.mount(), Err(SessionError::Contract(_))));
    assert!(matches!(s2.retire().failure, Some(RetirementFailure::Cleanup(d)) if d.message == "after contract"));

    // 3. Preview rejections (handled vs unhandled vs eviction), frame_checkpoint diagnostic, and expired cleanup deadline.
    for (src, cap, expected) in [
        ("Promise.reject(Error('h')).catch(() => {});", 256, None),
        ("Promise.reject(Error('unhandled'));", 256, Some("unhandled")),
        ("Promise.reject(Error('a')); Promise.reject(Error('b'));", 1, Some("rejection tracking limit exceeded")),
    ] {
        let fx = Fixture::new(&format!("export const hostApiVersion = 1; export function mount() {{ {src} return () => {{}}; }}"), "");
        let s = native.preview(fx.package(), RuntimeLimits { max_tracked_rejections: cap, ..Default::default() }, dl()).unwrap();
        s.mount().unwrap();
        match expected {
            Some(msg) => assert!(matches!(s.checkpoint().unwrap_err(), SessionError::Diagnostic(d) if d.message == msg)),
            None => { s.checkpoint().unwrap(); }
        }
        s.retire();
    }

    let s = native.preview(Fixture::new(SIMPLE, "").package(), RuntimeLimits::default(), dl()).unwrap();
    s.mount().unwrap();
    script(&s, "queueMicrotask(() => { throw Error('job err'); }); 'ok'");
    s.frame_checkpoint();
    assert!(matches!(s.checkpoint().unwrap_err(), SessionError::Diagnostic(d) if d.message == "job err" && d.phase == "pending job"));
    s.retire();

    let deadline = dl();
    let s = native.preview(Fixture::new(SIMPLE, "").package(), RuntimeLimits::default(), deadline.clone()).unwrap();
    s.mount().unwrap();
    deadline.set(Instant::now() - Duration::from_millis(1));
    assert!(matches!(s.retire().failure, Some(RetirementFailure::Cleanup(d)) if d.kind == js_runtime::DiagnosticKind::BudgetExceeded && d.phase == "cleanup"));
}

#[test]
fn preview_clock_fixture_settlement_and_sqlite_barrier() {
    let fx = Fixture::new(r#"export const hostApiVersion = 1;
        const evalAt = Date.now() + ':' + performance.now();
        export function mount(root) {
            const l = __zgui.createTextNode(evalAt); __zgui.insertNode(root, l, null);
            const r = __zguiServices.readTextAsset('test.txt');
            r.promise.then(v => __zgui.replaceText(l, v + ':' + Date.now()));
            return () => { r.cancel(); __zgui.clearRoot(root); };
        }
    "#, "");
    let native = Native::new();
    let clock = Arc::new(zgui::platform::VirtualClock::new());
    clock.advance(Duration::from_millis(17));
    let env = Environment::new(clock.clone(), Some(1234), 7);
    let def: crate::assets::fixture::FixtureDefinition = serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "id": "s", "events": [],
        "services": { "assets": { "provider": "mock-text-assets-v1", "latencyMs": 5, "initialState": { "assets": { "test.txt": {} } } } }
    })).unwrap();
    let fixtures = crate::assets::fixture::FixtureRuntime::new(def, env.clone());
    let s = Session::prepare(native.region.clone(), SessionModule::package(fx.package()), 1, native.waker.clone(), SurfaceId::new(7),
        SessionPolicy::preview(RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5))), env, fixtures.clone())).unwrap();
    s.mount().unwrap();
    s.checkpoint().unwrap();
    assert_eq!((native.text().as_str(), fixtures.next_deadline_us(), s.has_deliverable_work()), ("1251:17", Some(22000), false));
    clock.advance(Duration::from_millis(5));
    fixtures.release_due().unwrap();
    assert!(s.has_deliverable_work());
    s.checkpoint().unwrap();
    assert_eq!(native.text(), "completed:1256");
    fixtures.finalize().unwrap();
    s.retire();

    // SQLite holds inflight barrier only while query is pending, not when idle; unclosed db reports leak.
    let sql_fx = Fixture::new(r#"export const hostApiVersion = 1; let db, ok = false;
        export function mount() { db = __zguiServices.openDatabase('main'); return () => {}; }
        export function query() { db.query('SELECT 1').promise.then(() => { ok = true; }); }
        export function verify() { if (!ok) throw Error('missing'); }
    "#, "").with_capabilities(crate::package::Capabilities { sqlite: crate::package::SqliteCapabilities { databases: vec!["main".into()] }, ..Default::default() });
    let s = native.preview(sql_fx.package(), RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)))).unwrap();
    s.mount().unwrap();
    assert!(!s.has_inflight_host_ops());
    s.invoke("query").unwrap();
    assert!(s.has_inflight_host_ops());
    for _ in 0..8 {
        if !s.has_inflight_host_ops() { break; }
        if !s.has_deliverable_work() { native.wakes.recv_timeout(Duration::from_secs(5)).unwrap(); }
        s.checkpoint().unwrap();
    }
    s.checkpoint().unwrap();
    s.invoke("verify").unwrap();
    assert_eq!(s.retire().counts.sqlite_databases, 1);
}

#[test]
fn geometry_delivery_microtasks_cancellation_faults_and_deferred_scale() {
    let fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const label = __zgui.createTextNode('init'); const box = __zgui.createElement('box');
        __zgui.insertNode(root, label, null); __zgui.insertNode(root, box, null);
        globalThis.mode = 'sync';
        globalThis.cancelA = __zgui.observeGeometry(box, 'borderSize', size => {
            __zgui.replaceText(label, `${mode}:${size.width}`);
            if (mode === 'micro') Promise.resolve().then(() => __zgui.replaceText(label, `micro-ran:${size.width}`));
            else if (mode === 'cancel') { cancelA(); cancelB(); }
            else if (mode === 'throw') throw Error('geo boom');
        });
        globalThis.hitsB = 0;
        globalThis.cancelB = __zgui.observeGeometry(box, 'borderSize', () => { hitsB++; });
        return () => { cancelA(); cancelB(); __zgui.clearRoot(root); };
    }"#, "");
    let native = Native::new();
    native.host.set_scale(1.75);
    let s = native.prepare(fx.package(), 1).unwrap();
    s.mount().unwrap();
    while native.wakes.try_recv().is_ok() {}
    let box_node = native.backend.children(native.region.root)[1];

    // V8 conservatively schedules a checkpoint even after synchronous delivery.
    native.backend.deliver(box_node, ObservedValue::BorderSize(Size::new(DevicePx(175.0), DevicePx(70.0))));
    assert!(matches!(native.wakes.try_recv(), Ok(WakeReason::AppWork)));
    s.checkpoint().unwrap();
    assert_eq!(native.text(), "sync:100");

    s.engine.borrow_mut().as_mut().unwrap().evaluate_script("mode = 'micro'; 'ok'").unwrap();
    native.backend.deliver(box_node, ObservedValue::BorderSize(Size::new(DevicePx(192.5), DevicePx(70.0))));
    assert!(native.wakes.try_recv().is_ok());
    s.checkpoint().unwrap();
    assert_eq!(native.text(), "micro-ran:110");

    // Deferred delivery while engine is busy preserves enqueue-time scale (1.75) even after scale changes to 3.5.
    s.engine.borrow_mut().as_mut().unwrap().evaluate_script("mode = 'sync'; 'ok'").unwrap();
    {
        let _guard = s.engine.borrow_mut();
        native.backend.deliver(box_node, ObservedValue::BorderSize(Size::new(DevicePx(175.0), DevicePx(70.0))));
    }
    native.host.set_scale(3.5);
    s.checkpoint().unwrap();
    assert_eq!(native.text(), "sync:100");

    // Self + sibling cancel stops subsequent delivery; fault disposes bridge & retires all observers.
    s.engine.borrow_mut().as_mut().unwrap().evaluate_script("mode = 'cancel'; hitsB = 0; 'ok'").unwrap();
    native.backend.deliver(box_node, ObservedValue::BorderSize(Size::new(DevicePx(35.0), DevicePx(35.0))));
    assert_eq!((native.backend.observation_count(), script(&s, "String(hitsB)").as_str()), (0, "0"));
    s.retire();

    let s2 = native.prepare(fx.package(), 2).unwrap();
    s2.mount().unwrap();
    s2.engine.borrow_mut().as_mut().unwrap().evaluate_script("mode = 'throw'; 'ok'").unwrap();
    native.backend.deliver(native.backend.children(native.region.root)[1], ObservedValue::BorderSize(Size::new(DevicePx(35.0), DevicePx(35.0))));
    assert!(s2.bridge().is_disposed() && native.backend.observation_count() == 0);
    assert!(matches!(s2.checkpoint().unwrap_err(), SessionError::Diagnostic(d) if d.message.contains("geo boom")));
    s2.retire();

    // rAF-queued microtasks drain in the same checkpoint across cursor rotations.
    let raf_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const l = __zgui.createTextNode('0'); __zgui.insertNode(root, l, null);
        let n = 0;
        const arm = () => requestAnimationFrame(() => { const c = ++n; Promise.resolve().then(() => __zgui.replaceText(l, String(c))); if (c < 8) arm(); });
        arm();
        return () => __zgui.clearRoot(root);
    }"#, "");
    let s3 = native.prepare(raf_fx.package(), 3).unwrap();
    s3.mount().unwrap();
    for step in 1..=8u64 {
        native.host.frame(zgui::vocab::Timestamp::from_origin(Duration::from_millis(step * 16)));
        assert!(s3.checkpoint().unwrap() && native.text() == step.to_string() && !s3.has_deliverable_work());
    }
    s3.retire();
}

#[test]
fn lock_rejections_unlock_teardown_and_diagnostic_accessor_isolation() {
    let lock_fx = Fixture::new(r#"export const hostApiVersion = 1;
        export function mount() {
            const lock = __zguiShell.requestSessionLock(st => { if (st === 'locked') globalThis.ret = true; });
            if (globalThis.ret) lock.unlock();
            return () => { lock.unsubscribe(); if (globalThis.rejectDispose) Promise.reject(Error('dispose rej')); };
        }
        export function reject() { Promise.reject(Error('live rej')); }
    "#, "").with_capabilities(crate::package::Capabilities { session_lock: true, ..Default::default() });
    for (state, cmd) in [(SessionLockState::Locked, crate::shell::LockCommand::Unlock), (SessionLockState::Unlocked, crate::shell::LockCommand::Request)] {
        let native = Native::new();
        let policy = SessionPolicy::live(native.executor.clone()).with_session_lock(Some(state));
        let s = Session::prepare(native.region.clone(), SessionModule::package(lock_fx.package()), 1, native.waker.clone(), SurfaceId::new(7), policy).unwrap();
        s.mount().unwrap();
        s.invoke("reject").unwrap();
        if state == SessionLockState::Locked {
            assert!(matches!(s.checkpoint().unwrap_err(), SessionError::Diagnostic(d) if d.phase == "promise rejection" && d.message == "live rej"));
            assert_eq!(s.shell.take_lock_command(), None);
        } else {
            s.checkpoint().unwrap();
            assert_eq!(s.shell.take_lock_command(), Some(cmd));
        }
    }

    // Disposer rejection under retained lock surfaces in retirement report.
    let native = Native::new();
    let s = Session::prepare(native.region.clone(), SessionModule::package(lock_fx.package()), 2, native.waker.clone(), SurfaceId::new(7),
        SessionPolicy::live(native.executor.clone()).with_session_lock(Some(SessionLockState::Locked))).unwrap();
    s.engine.borrow_mut().as_mut().unwrap().evaluate_script("globalThis.rejectDispose = true; 'ok'").unwrap();
    s.mount().unwrap();
    assert!(matches!(s.retire().failure, Some(RetirementFailure::Cleanup(d)) if d.phase == "promise rejection" && d.message == "dispose rej"));

    // Unlock teardown checks rejections without running queued jobs or allowing work/DOM mutation in error getters.
    let getter_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        __zgui.insertNode(root, __zgui.createTextNode('active'), null);
        globalThis.jobRan = false; globalThis.timerDenied = false; globalThis.domDenied = false;
        const err = Error();
        Object.defineProperty(err, 'message', { get() {
            try { setTimeout(() => {}, 0); } catch { globalThis.timerDenied = true; }
            try { __zgui.insertNode(root, __zgui.createTextNode('x'), null); } catch { globalThis.domDenied = true; }
            return 'teardown rej';
        }});
        Promise.resolve().then(() => { globalThis.jobRan = true; });
        Promise.reject(err);
        return () => __zgui.clearRoot(root);
    }"#, "");
    let s = native.prepare(getter_fx.package(), 3).unwrap();
    s.mount().unwrap();
    assert!(matches!(s.check_unlock_teardown_rejections().unwrap_err(), SessionError::Diagnostic(d) if d.message == "teardown rej"));
    assert_eq!(script(&s, "`${jobRan}:${timerDenied}:${domDenied}`"), "false:true:true");
    assert_eq!(native.text(), "active");
    s.retire();
}

#[test]
fn telemetry_staged_queue_depth_and_shell_reduced_motion() {
    let native = Native::new();

    // 1. Telemetry separates live pre-disposal heap from post-disposal heap.
    let heap_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount(root) {
        const bytes = new ArrayBuffer(4 * 1024 * 1024);
        __zgui.insertNode(root, __zgui.createTextNode(String(bytes.byteLength)), null);
        return () => { bytes.transfer(0); __zgui.clearRoot(root); };
    }"#, "");
    let s = native.prepare(heap_fx.package(), 1).unwrap();
    s.mount().unwrap();
    let tel = s.retire().telemetry.unwrap();
    assert!(tel.js_heap_live_bytes >= 4 * 1024 * 1024);
    assert!(tel.js_heap_live_bytes > tel.js_heap_post_dispose_bytes && tel.js_heap_bytes >= tel.js_heap_live_bytes);
    #[cfg(target_os = "linux")]
    assert!(tel.process_memory.unwrap().rss_bytes > 0);

    // 2. Staged mount counts deferred network + worker work without committing it.
    let staged_fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        __zguiServices.httpRequest({ url: 'https://api.example.com/staged' });
        const w = __zguiServices.spawnWorker('bg'); w.postMessage({ id: 1 }); w.postMessage({ id: 2 });
        return () => {};
    }"#, "").with_worker("export {};").with_capabilities(crate::package::Capabilities {
        network: crate::package::NetworkCapabilities { origins: vec!["https://api.example.com".into()], ..Default::default() }, ..Default::default()
    });
    let s = native.prepare(staged_fx.package(), 2).unwrap();
    s.begin_staged_mount();
    s.mount().unwrap();
    s.checkpoint().unwrap(); // A synchronous mount conservatively dirties V8.
    assert_eq!((s.checkpoint_queue_depth(), s.has_deliverable_work(), s.has_inflight_host_ops()), (4, false, false));
    assert_eq!(s.retire().counts, ResourceCounts { http_requests: 1, workers: 1, ..Default::default() });

    // 3. Shell reduced-motion notifies both primary and zero-surface sessions and cleans up callbacks.
    let rm_fx = Fixture::new(r#"export const hostApiVersion = 1; const ev = []; let u;
        export function mount() { ev.push('i:' + __zguiShell.getReducedMotion()); u = __zguiShell.subscribeReducedMotion(v => ev.push(String(v))); return () => {}; }
        export function verify() { if (ev.join(',') !== 'i:true,false') throw Error(ev.join(',')); u(); __zguiShell.subscribeReducedMotion(() => { throw Error('late'); }); }
    "#, "").with_capabilities(crate::package::Capabilities { shell_surfaces: true, ..Default::default() });
    let rt = zgui::runtime::App::new().into_handler(|_| panic!("no surfaces")).unwrap();
    for s in [
        native.prepare(rm_fx.package(), 3).unwrap(),
        Session::prepare_shell(Fonts::shipped_only(), rt.app_timers(), SessionModule::package(rm_fx.package()), 4, native.waker.clone(), SessionPolicy::live(native.executor.clone())).unwrap(),
    ] {
        assert!(!s.update_reduced_motion(Some(true)).unwrap());
        s.mount().unwrap();
        assert!(s.update_reduced_motion(Some(false)).unwrap() && !s.update_reduced_motion(Some(false)).unwrap());
        s.invoke("verify").unwrap();
        assert_eq!(s.retire().counts.callbacks, 0);
        assert_eq!(s.shell.callback_count(), 0);
    }
}

#[test]
fn retirement_collects_released_buffers_without_hiding_peaks_or_global_leaks() {
    const ALLOCATION: u64 = 8 * 1024 * 1024;
    const LOW: u64 = ALLOCATION / 2;
    let fixture = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        export function advance() {
            globalThis.buffer = new Uint8Array(8 * 1024 * 1024);
            if (mode === "transient") queueMicrotask(() => { delete globalThis.buffer; });
        }
        export function mount() {
            return () => {
                if (mode === "cleanup") queueMicrotask(() => { delete globalThis.buffer; });
            };
        }
        "#,
        "",
    );
    let native = Native::new();
    let environment = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
    let fixtures =
        crate::assets::fixture::FixtureRuntime::new(Default::default(), environment.clone());
    let policy = SessionPolicy::preview(
        RuntimeLimits::default(),
        Rc::new(Cell::new(Instant::now() + Duration::from_secs(5))),
        environment,
        fixtures,
    );
    // Post-dispose budgets must work independently of entry peak tracking.
    for (mode, sample_peak, live_range, post_range) in [
        ("transient", true, 0..LOW, 0..LOW),
        ("cleanup", false, ALLOCATION..u64::MAX, 0..LOW),
        ("leak", false, ALLOCATION..u64::MAX, ALLOCATION..u64::MAX),
    ] {
        let retired = Rc::new(Cell::new(None));
        let session = Session::prepare(
            native.region.clone(),
            SessionModule::package(fixture.package()),
            1,
            native.waker.clone(),
            SurfaceId::new(7),
            policy.clone().with_preview_telemetry(retired.clone(), sample_peak),
        )
        .unwrap();
        script(&session, &format!("globalThis.mode = '{mode}';"));
        session.mount().unwrap();
        session.invoke("advance").unwrap();
        session.checkpoint().unwrap();
        let report = session.retire();
        assert!(report.failure.is_none(), "{mode}: {:?}", report.failure);
        let telemetry = retired.get().unwrap();
        assert!(telemetry.js_heap_bytes >= ALLOCATION, "{mode}: {telemetry:?}");
        assert!(live_range.contains(&telemetry.js_heap_live_bytes), "{mode}: {telemetry:?}");
        assert!(
            post_range.contains(&telemetry.js_heap_post_dispose_bytes),
            "{mode}: {telemetry:?}"
        );
    }
}

#[test]
fn http_accepts_16mb_request_bodies_and_bounds_whole_body_materialization_at_16mb() {
    use std::{io::{Read, Write}, net::TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let (mut buf, mut byte) = (Vec::new(), [0u8; 1]);
            while !buf.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() { buf.push(byte[0]); }
            let line = String::from_utf8_lossy(&buf).lines().next().unwrap_or("").to_owned();
            if line.contains("/text") {
                let p = "中文😀".as_bytes();
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", p.len()).as_bytes());
                let _ = stream.write_all(&p[..2]); let _ = stream.flush(); let _ = stream.write_all(&p[2..]);
            } else if line.contains("/bad-json") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{not-json");
            } else if line.contains("/oversized-chunked") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                let blk = vec![b'y'; 256 * 1024];
                let hdr = format!("{:X}\r\n", blk.len());
                for _ in 0..68 { if stream.write_all(hdr.as_bytes()).is_err() || stream.write_all(&blk).is_err() || stream.write_all(b"\r\n").is_err() { break; } }
                let _ = stream.write_all(b"0\r\n\r\n");
            } else if line.contains("/oversized") || line.contains("/stream-20mb") {
                let is_20 = line.contains("/stream-20mb");
                let total = (if is_20 { 20 } else { 17 }) * 1024 * 1024usize;
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n").as_bytes());
                let blk = vec![b'x'; 256 * 1024];
                let mut sent = 0;
                while sent < total {
                    let n = blk.len().min(total - sent);
                    if stream.write_all(&blk[..n]).is_err() { break; }
                    sent += n;
                }
                if is_20 { break; }
            }
        }
    });
    let script = format!(r#"export const hostApiVersion = 1; export let summary = 'PENDING';
        export function mount() {{
            const ok = __zguiServices.httpRequest({{ url: '{origin}/up', method: 'POST', body: new Uint8Array(12 * 1024 * 1024) }});
            ok.headPromise.catch(() => {{}}); ok.cancel();
            let over = 'NONE';
            try {{ __zguiServices.httpRequest({{ url: '{origin}/over', method: 'POST', body: new Uint8Array(16 * 1024 * 1024 + 1) }}); }} catch (e) {{ over = e.code; }}
            (async () => {{
                const t = __zguiServices.httpRequest({{ url: '{origin}/text' }}); await t.headPromise; const dec = await t.drainBody('text');
                const j = __zguiServices.httpRequest({{ url: '{origin}/bad-json' }}); await j.headPromise;
                let bj = 'NONE'; try {{ await j.drainBody('json'); }} catch (e) {{ bj = e.name; }}
                const o = __zguiServices.httpRequest({{ url: '{origin}/oversized', maxResponseBytes: 32 * 1024 * 1024 }}); await o.headPromise;
                let od = 'NONE'; try {{ await o.drainBody('bytes'); }} catch (e) {{ od = `${{e.code}}:${{e.message.includes('readChunk()')}}`; }}
                const c = __zguiServices.httpRequest({{ url: '{origin}/oversized-chunked' }}); await c.headPromise;
                let cd = 'NONE'; try {{ await c.drainBody('bytes'); }} catch (e) {{ cd = `${{e.code}}:${{e.message.includes('readChunk()')}}`; }}
                const s = __zguiServices.httpRequest({{ url: '{origin}/stream-20mb', maxResponseBytes: 32 * 1024 * 1024 }}); await s.headPromise;
                let streamed = 0; for (;;) {{ const ch = await s.readChunk(); if (ch === null) break; streamed += ch.byteLength; }}
                summary = `${{over}}|${{dec}}|${{bj}}|${{od}}|${{cd}}|${{streamed}}`;
            }})();
            return () => {{}};
        }}
    "#);
    let fx = Fixture::new(&script, "").with_capabilities(crate::package::Capabilities {
        network: crate::package::NetworkCapabilities {
            origin_rules: vec![crate::package::NetworkOriginRule { origin, allow_insecure_http: true, allow_private_networks: true }],
            ..Default::default()
        }, ..Default::default()
    });
    let native = Native::new();
    let s = native.prepare(fx.package(), 1).unwrap();
    s.mount().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        let _ = s.checkpoint();
        let cur = string_export(&s, "summary");
        if cur != "PENDING" { break cur; }
        assert!(Instant::now() < deadline, "timed out waiting for HTTP summary");
        let _ = native.wakes.recv_timeout(Duration::from_millis(10));
    };
    assert_eq!(result, format!("E_LIMIT|中文😀|SyntaxError|E_LIMIT:true|E_LIMIT:true|{}", 20 * 1024 * 1024));
    let _ = s.retire();
    let _ = server.join();
}

#[test]
fn resource_profile_tiers_govern_session_heap_stack_worker_caps_reload_and_overrides() {
    use crate::package::ResourceProfile;
    let worker_src = "globalThis.onmessage = m => postMessage({ ok: m });";
    let std_js = r#"export const hostApiVersion = 1; export let out = ""; export function mount() {
        const rng = [16 * 1024 * 1024 - 1, 96 * 1024 * 1024].every(maxHeapBytes => {
            try { __zguiServices.spawnWorker("bg", { maxHeapBytes }); } catch (e) { return e instanceof RangeError; }
            return false;
        });
        const w1 = __zguiServices.spawnWorker("bg", { maxHeapBytes: 64 * 1024 * 1024 });
        const w2 = __zguiServices.spawnWorker("bg"), w3 = __zguiServices.spawnWorker("bg");
        let pool = "NONE"; try { __zguiServices.spawnWorker("bg", { maxHeapBytes: 16 * 1024 * 1024 }); } catch (e) { pool = e.code; }
        w1.terminate(); w2.terminate(); w3.terminate(); out = `${rng}|${pool}`; return () => {};
    }"#;
    let ext_js = r#"export const hostApiVersion = 1; export let out = ""; export function mount() {
        const w1 = __zguiServices.spawnWorker("bg", { maxHeapBytes: 128 * 1024 * 1024 });
        const w2 = __zguiServices.spawnWorker("bg"), w3 = __zguiServices.spawnWorker("bg");
        let pool = "NONE"; try { __zguiServices.spawnWorker("bg", { maxHeapBytes: 16 * 1024 * 1024 }); } catch (e) { pool = e.code; }
        w1.terminate(); w2.terminate(); w3.terminate(); out = `ok|${pool}`; return () => {};
    }"#;
    let std1 = Fixture::new(std_js, ":root { color: #111; }").with_worker(worker_src);
    let std2 = Fixture::new(std_js, ":root { color: #222; }").with_worker(worker_src);
    let ext2 = Fixture::new(std_js, ":root { color: #222; }").with_worker(worker_src).with_resource_profile(ResourceProfile::Extended);
    assert!(std1.package().is_css_only_successor(&std2.package()) && !std1.package().is_css_only_successor(&ext2.package()));

    let native = Native::new();
    let s1 = native.prepare(std1.package(), 1).unwrap();
    s1.mount().unwrap();
    let t1 = s1.live_telemetry().unwrap();
    assert_eq!((t1.js_memory_limit_bytes, t1.js_stack_limit_bytes), (128 * 1024 * 1024, 1024 * 1024));
    assert_eq!(string_export(&s1, "out"), "true|E_RESOURCE_LIMIT");
    let _ = s1.retire();

    let ext_fx = Fixture::new(ext_js, "").with_worker(worker_src).with_resource_profile(ResourceProfile::Extended);
    let s2 = native.prepare(ext_fx.package(), 2).unwrap();
    s2.mount().unwrap();
    let t2 = s2.live_telemetry().unwrap();
    assert_eq!((t2.js_memory_limit_bytes, t2.js_stack_limit_bytes), (256 * 1024 * 1024, 2 * 1024 * 1024));
    assert_eq!(string_export(&s2, "out"), "ok|E_RESOURCE_LIMIT");
    let _ = s2.retire();

    // Symmetric overrides tighten extended or raise standard packages.
    for (pkg, limit) in [(ext_fx.package(), 32 * 1024 * 1024), (std1.package(), 128 * 1024 * 1024)] {
        let s = Session::prepare(native.region.clone(), SessionModule::package(pkg), 3, native.waker.clone(), SurfaceId::new(7),
            SessionPolicy::live(native.executor.clone()).with_memory_limit_bytes(limit)).unwrap();
        assert_eq!(s.live_telemetry().unwrap().js_memory_limit_bytes, limit);
        let _ = s.retire();
    }
}

#[test]
fn tiered_live_turn_timeouts_shell_cap_worker_timeout_and_dev_slow_turn_warning() {
    use crate::package::ResourceProfile;

    let native = Native::new();
    let noop = "export const hostApiVersion = 1; export function mount() { return () => {}; }";
    let limits_of = |s: &Session| {
        let engine = s.engine.borrow();
        engine.as_ref().expect("live engine").limits().clone()
    };

    // Desktop Standard vs Extended profiles.
    let std_fx = Fixture::new(noop, "");
    let s_std = native.prepare(std_fx.package(), 1).unwrap();
    let l_std = limits_of(&s_std);
    assert_eq!(
        (l_std.entry_timeout, l_std.job_timeout, l_std.mount_timeout, l_std.cleanup_timeout),
        (
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(500),
        )
    );
    let _ = s_std.retire();

    let ext_fx = Fixture::new(noop, "").with_resource_profile(ResourceProfile::Extended);
    let s_ext = native.prepare(ext_fx.package(), 2).unwrap();
    let l_ext = limits_of(&s_ext);
    assert_eq!(
        (l_ext.entry_timeout, l_ext.job_timeout, l_ext.mount_timeout, l_ext.cleanup_timeout),
        (
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(500),
        )
    );
    let _ = s_ext.retire();

    // Pure-shell and sessionLock cap runtime turns at 1s while keeping mount independent (2s/5s).
    let shell_caps: crate::package::Capabilities =
        serde_json::from_value(serde_json::json!({ "shellSurfaces": true })).unwrap();
    let shell_fx = Fixture::new(noop, "")
        .with_capabilities(shell_caps)
        .with_resource_profile(ResourceProfile::Extended);
    let s_shell = Session::prepare_shell(
        native.region.fonts.clone(),
        AppTimers::default(),
        SessionModule::package(shell_fx.package()),
        3,
        native.waker.clone(),
        SessionPolicy::live(native.executor.clone()),
    )
    .unwrap();
    let l_shell = limits_of(&s_shell);
    assert_eq!(
        (l_shell.entry_timeout, l_shell.job_timeout, l_shell.mount_timeout, l_shell.cleanup_timeout),
        (
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_millis(500),
        )
    );
    let _ = s_shell.retire();

    let lock_caps: crate::package::Capabilities =
        serde_json::from_value(serde_json::json!({ "sessionLock": true })).unwrap();
    let lock_fx = Fixture::new(noop, "").with_capabilities(lock_caps);
    let s_lock = native.prepare(lock_fx.package(), 4).unwrap();
    let l_lock = limits_of(&s_lock);
    assert_eq!(
        (l_lock.entry_timeout, l_lock.job_timeout, l_lock.mount_timeout),
        (Duration::from_secs(1), Duration::from_secs(1), Duration::from_secs(2))
    );
    let _ = s_lock.retire();

    // Explicit --max-js-turn-ms overrides runtime turn timeouts (and expands mount if larger).
    let s_tight = Session::prepare(
        native.region.clone(),
        SessionModule::package(ext_fx.package()),
        5,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::live(native.executor.clone()).with_turn_timeout(Duration::from_millis(120)),
    )
    .unwrap();
    let l_tight = limits_of(&s_tight);
    assert_eq!(
        (l_tight.entry_timeout, l_tight.job_timeout, l_tight.mount_timeout),
        (Duration::from_millis(120), Duration::from_millis(120), Duration::from_secs(5))
    );
    let _ = s_tight.retire();

    let s_wide = Session::prepare(
        native.region.clone(),
        SessionModule::package(std_fx.package()),
        6,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::live(native.executor.clone()).with_turn_timeout(Duration::from_secs(8)),
    )
    .unwrap();
    let l_wide = limits_of(&s_wide);
    assert_eq!(
        (l_wide.entry_timeout, l_wide.job_timeout, l_wide.mount_timeout, l_wide.bootstrap_timeout),
        (
            Duration::from_secs(8),
            Duration::from_secs(8),
            Duration::from_secs(8),
            Duration::from_secs(8),
        )
    );
    let _ = s_wide.retire();

    // spawnWorker turnTimeoutMs bounds check + live enforcement.
    let worker_src = r#"globalThis.onmessage = () => { while (true) {} };"#;
    let worker_js = r#"export const hostApiVersion = 1; export let out = ""; export function mount() {
        const bad = [99, 300001, 150.5, "200"].every(turnTimeoutMs => {
            try { __zguiServices.spawnWorker("bg", { turnTimeoutMs }); } catch (e) { return e instanceof RangeError; }
            return false;
        });
        const w = __zguiServices.spawnWorker("bg", {
            turnTimeoutMs: 100,
            onError: e => { out = `${bad}|${e.code}`; w.terminate(); },
        });
        w.postMessage("spin");
        return () => w.terminate();
    }"#;
    let worker_fx = Fixture::new(worker_js, "").with_worker(worker_src);
    let s_worker = native.prepare(worker_fx.package(), 7).unwrap();
    s_worker.mount().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let _ = s_worker.checkpoint().unwrap();
        if !string_export(&s_worker, "out").is_empty() {
            break;
        }
        let _ = native.wakes.recv_timeout(Duration::from_millis(10));
    }
    assert_eq!(string_export(&s_worker, "out"), "true|E_WORKER_TIMEOUT");
    let _ = s_worker.retire();

    // Dev mode logs non-fatal slow-turn warning above 100ms without terminating the session.
    let slow_mount_js = r#"export const hostApiVersion = 1; export function mount() {
        const start = Date.now();
        while (Date.now() - start < 115) {}
        return () => {};
    }"#;
    let slow_fx = Fixture::new(slow_mount_js, "");
    let s_slow = Session::prepare(
        native.region.clone(),
        SessionModule::package(slow_fx.package()),
        8,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::live(native.executor.clone()).with_dev_state(true),
    )
    .unwrap();
    s_slow.mount().unwrap();
    let (_, warning) = s_slow
        .take_dev_warning()
        .expect("slow mount should emit non-fatal dev-slow-turn warning");
    assert_eq!(warning.title, "Slow JS turn");
    assert!(warning.detail.contains("mount turn took"), "{}", warning.detail);
    let _ = s_slow.retire();
}

#[test]
fn strict_session_retirement_silences_pending_requests_before_disposer_cleanup() {
    let caps: crate::package::Capabilities = serde_json::from_value(serde_json::json!({
        "sqlite": { "databases": ["app"] }, "unixSockets": ["/run/peer"], "commands": ["slow-cmd"], "controlChannel": true,
        "network": { "origins": ["https://api.example.com", "wss://api.example.com"] }
    })).unwrap();
    let fx = Fixture::new(r#"export const hostApiVersion = 1; export function mount() {
        const s = __zguiServices;
        const a = s.readTextAsset('test.txt'), h = s.httpRequest({ url: 'https://api.example.com/slow', method: 'GET' });
        const sse = s.openEventStream({ url: 'https://api.example.com/sse' }, { onMessage() {} });
        const ws = s.connectWebSocket({ url: 'wss://api.example.com/ws' }, { onMessage() {} });
        const sock = s.connectUnixSocket('/run/peer', { framing: 'line', onMessage() {} });
        const cmd = s.spawnCommand('slow-cmd', []), ctl = s.onControlMessage(() => 'ok');
        const db = s.openDatabase('app'), q = db.query('SELECT 1'), img = s.registerImagePixels(new Uint8Array([255, 0, 0, 255]), 1, 1);
        return () => { a.cancel(); h.cancel(); sse.close(); ws.close(1000, 'dispose'); sock.close(); cmd.cancel(); ctl(); q.cancel(); db.close(); img.release(); };
    }"#, "").with_capabilities(caps);
    let def: crate::assets::fixture::FixtureDefinition = serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "id": "strict-retire", "events": [],
        "services": {
            "assets": { "provider": "mock-text-assets-v1", "latencyMs": 5000, "initialState": { "assets": { "test.txt": {} } } },
            "network": {
                "http": [{ "method": "GET", "url": "https://api.example.com/slow", "atMs": 5000, "status": 200, "responseBody": "later" }],
                "sse": [{ "url": "https://api.example.com/sse", "atMs": 5000, "status": 200, "events": [] }],
                "websockets": [{ "url": "wss://api.example.com/ws", "atMs": 5000, "events": [] }]
            },
            "sockets": [{ "path": "/run/peer", "framing": "line", "send": [], "events": [] }], "control": {},
            "commands": [{ "program": "slow-cmd", "args": [], "mode": "buffered", "events": [{ "kind": "output", "atMs": 5000, "status": 0, "stdout": "", "stderr": "" }] }]
        }
    })).unwrap();
    let native = Native::new();
    let env = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
    let fixtures = crate::assets::fixture::FixtureRuntime::new(def, env.clone());
    let s = Session::prepare(native.region.clone(), SessionModule::package(fx.package()), 1, native.waker.clone(), SurfaceId::new(7),
        SessionPolicy::preview(RuntimeLimits::default(), Rc::new(Cell::new(Instant::now() + Duration::from_secs(5))), env, fixtures)).unwrap();
    s.mount().unwrap();
    let report = s.retire();
    assert!(report.failure.is_none() && report.counts == ResourceCounts::default());
}

#[test]
fn soft_checkpoint_admission_tail_strict_rejection_and_timer_raf_order() {
    let native = Native::new();

    // 1. Live soft cutoff admits one entire microtask checkpoint in the tail,
    // leaves other timers for later slices, and tracks frame pacing.
    let slice_fx = Fixture::new(r#"export const hostApiVersion = 1;
        export let timersRun = 0, microRan = 0;
        export function mount(root) {
            setTimeout(() => {
                timersRun++;
                Promise.resolve().then(() => { microRan++; queueMicrotask(() => microRan++); });
            }, 0);
            setTimeout(() => { timersRun++; }, 0);
            setTimeout(() => { timersRun++; }, 0);
            return () => __zgui.clearRoot(root);
        }
    "#, "");
    let s1 = Session::prepare(
        native.region.clone(),
        SessionModule::package(slice_fx.package()),
        1,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::live(native.executor.clone()).with_checkpoint_admission(
            CheckpointAdmission::Live {
                macro_slice: Duration::ZERO,
                microtask_tail: Duration::from_secs(1),
            },
        ),
    ).unwrap();
    s1.mount().unwrap();
    native.host.advance(Duration::from_millis(1));
    assert!(s1.checkpoint().unwrap());
    assert_eq!((u32_export(&s1, "timersRun"), u32_export(&s1, "microRan")), (1, 2));
    assert!(s1.has_deliverable_work());
    let tel = s1.checkpoint_telemetry();
    assert_eq!((tel.out_of_frame_count, tel.in_frame_count, tel.soft_yields, tel.tail_overflows), (1, 0, 1, 0));
    s1.frame_checkpoint();
    assert_eq!(s1.checkpoint_telemetry().in_frame_count, 1);
    while s1.has_deliverable_work() {
        s1.checkpoint().unwrap();
    }
    assert_eq!(u32_export(&s1, "timersRun"), 3);
    let _ = s1.retire();

    // 2. Strict rejection mode does NOT falsely retire a session when a soft yield stops
    // before a later queued Promise job attaches `.catch(...)`, and still catches real leaks.
    let defer_fx = Fixture::new(r#"export const hostApiVersion = 1;
        export let caught = false;
        export function mount() {
            setTimeout(() => {
                const p = Promise.reject(Error('late-catch'));
                Promise.resolve().then(() => { p.catch(() => { caught = true; }); });
            }, 0);
            return () => {};
        }
    "#, "");
    let dl = || Rc::new(Cell::new(Instant::now() + Duration::from_secs(5)));
    let env = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
    let fixtures = crate::assets::fixture::FixtureRuntime::new(
        crate::assets::fixture::FixtureDefinition::package_preflight(),
        env.clone(),
    );
    let s2 = Session::prepare(
        native.region.clone(),
        SessionModule::package(defer_fx.package()),
        2,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::preview(RuntimeLimits::default(), dl(), env.clone(), fixtures.clone())
            .with_checkpoint_admission(CheckpointAdmission::Live {
                macro_slice: Duration::ZERO,
                microtask_tail: Duration::ZERO,
            }),
    ).unwrap();
    s2.mount().unwrap();
    native.host.advance(Duration::from_millis(1));
    // Slice 1 runs the timer (1 macro step) and yields with 0ms tail while the `.catch` job is pending.
    assert!(s2.checkpoint().unwrap());
    assert!(s2.checkpoint_telemetry().tail_overflows >= 1);
    // Subsequent slices drain the queued `.catch` job cleanly with zero false fault.
    for _ in 0..8 {
        if !s2.has_deliverable_work() { break; }
        s2.checkpoint().unwrap();
    }
    assert!(bool_export(&s2, "caught"));
    let _ = s2.retire();

    // 3. Earlier ready timer cancelling a ready rAF in the shared FIFO still cancels before rAF runs.
    let cancel_fx = Fixture::new(r#"export const hostApiVersion = 1;
        export let rafRan = false;
        export function mount() {
            let rafId = 0;
            setTimeout(() => { cancelAnimationFrame(rafId); }, 0);
            rafId = requestAnimationFrame(() => { rafRan = true; });
            return () => {};
        }
    "#, "");
    let s3 = native.prepare(cancel_fx.package(), 3).unwrap();
    s3.mount().unwrap();
    native.host.advance(Duration::from_millis(1));
    native.host.frame(zgui::vocab::Timestamp::from_origin(Duration::from_millis(16)));
    s3.checkpoint().unwrap();
    assert!(!bool_export(&s3, "rafRan"));
    let _ = s3.retire();

    // 4. Deterministic virtual preview slices by fixed macro-step quota rather than wall clock.
    let det_fx = Fixture::new(r#"export const hostApiVersion = 1;
        export let ran = 0;
        export function mount() {
            for (let i = 0; i < 5; i++) setTimeout(() => { ran++; }, 0);
            return () => {};
        }
    "#, "");
    let s4 = Session::prepare(
        native.region.clone(),
        SessionModule::package(det_fx.package()),
        4,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::preview(RuntimeLimits::default(), dl(), env, fixtures)
            .with_checkpoint_admission(CheckpointAdmission::Deterministic { max_macro_steps: 2 }),
    ).unwrap();
    s4.mount().unwrap();
    native.host.advance(Duration::from_millis(1));
    assert!(s4.checkpoint().unwrap());
    assert_eq!(u32_export(&s4, "ran"), 2);
    assert!(s4.has_deliverable_work());
    while s4.has_deliverable_work() {
        s4.checkpoint().unwrap();
    }
    assert_eq!(u32_export(&s4, "ran"), 5);
    let _ = s4.retire();
}

#[test]
fn idle_foreground_callback_finishes_its_bridge_turn_and_wakes_for_microtasks() {
    let fixture = Fixture::new(
        r#"
        export const hostApiVersion = 1;
        export function mount(root) {
            const label = __zgui.createTextNode('mounted');
            __zgui.insertNode(root, label, null);
            const registry = new FinalizationRegistry(() => {
                __zgui.clearRoot(root);
                const replacement = __zgui.createTextNode('finalized');
                __zgui.insertNode(root, replacement, null);
                queueMicrotask(() => __zgui.replaceText(replacement, 'drained'));
            });
            registry.register({}, 0, root);
            return () => { registry.unregister(root); __zgui.clearRoot(root); };
        }
        "#,
        "",
    );
    let native = Native::new();
    let session = native.prepare(fixture.package(), 1).unwrap();
    session.mount().unwrap();
    assert_eq!(native.text(), "mounted");
    native.wakes.try_iter().for_each(drop);
    let mounted = session.bridges.work_counts();

    session
        .engine
        .borrow_mut()
        .as_mut()
        .unwrap()
        .collect_memory_usage_bytes()
        .unwrap();
    assert!(session.checkpoint().unwrap());
    assert_eq!(native.text(), "finalized");
    assert!(session.has_deliverable_work());
    assert!(native.wakes.try_recv().is_ok(), "queued microtask must wake the owner");
    let finalized = session.bridges.work_counts();
    let foreground = finalized.saturating_sub(mounted);
    assert_eq!((foreground.bridges_entered, foreground.docs_mutated), (1, 1));

    assert!(session.checkpoint().unwrap());
    assert_eq!(native.text(), "drained");
    assert!(!session.has_deliverable_work());
    let settled = session.bridges.work_counts();
    let microtask = settled.saturating_sub(finalized);
    assert_eq!((microtask.bridges_entered, microtask.docs_mutated), (1, 1));

    assert!(!session.checkpoint().unwrap(), "expected an idle platform-task pump");
    assert_eq!(session.bridges.work_counts(), settled);
}

#[test]
fn strict_checkpoint_allows_late_catches_during_sustained_timers() {
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        export let caught = 0;
        export function mount() {
            globalThis.schedule = count => {
                for (let i = 0; i < count; i++) setTimeout(() => {
                    const p = Promise.reject(Error('handled next checkpoint'));
                    queueMicrotask(() => { p.catch(() => { caught++; }); });
                }, 0);
            };
            return () => {};
        }
    "#, "");
    let native = Native::new();
    let env = Environment::new(Arc::new(zgui::platform::VirtualClock::new()), Some(0), 1);
    let fixtures = crate::assets::fixture::FixtureRuntime::new(Default::default(), env.clone());
    let session = Session::prepare(
        native.region.clone(),
        SessionModule::package(fixture.package()),
        1,
        native.waker.clone(),
        SurfaceId::new(7),
        SessionPolicy::preview(
            RuntimeLimits::default(),
            Rc::new(Cell::new(Instant::now() + Duration::from_secs(5))),
            env,
            fixtures,
        )
        .with_checkpoint_admission(CheckpointAdmission::Deterministic { max_macro_steps: 2 }),
    )
    .unwrap();
    session.mount().unwrap();
    let slices = u32::from(MAX_DEFERRED_STRICT_REJECTION_SLICES) + 2;
    let timers = 2 * slices + 1;
    script(&session, &format!("schedule({timers}); 'scheduled'"));
    native.host.advance(Duration::from_millis(1));
    for _ in 0..slices {
        assert!(session.checkpoint().unwrap());
        assert!(session.has_deliverable_work());
    }
    for _ in 0..=timers {
        if !session.has_deliverable_work() {
            break;
        }
        session.checkpoint().unwrap();
    }
    assert!(!session.has_deliverable_work());
    assert_eq!(u32_export(&session, "caught"), timers);
    assert!(session.retire().failure.is_none());
}

#[test]
fn compute_worker_binary_channel_and_worker_bound_image_handles() {
    let worker_src = r#"
        export function onMessage(payload) {
            if (payload instanceof Uint8Array) {
                const out = new Uint8Array(payload.byteLength);
                for (let i = 0; i < payload.byteLength; i++) {
                    out[i] = payload[i] ^ 0x5a;
                }
                postMessage(out);
                return;
            }
            if (payload && payload.kind === "raster") {
                const pixels = new Uint8Array(8 * 4 * 4);
                pixels.fill(180);
                postImagePixels(pixels, 8, 4, { premultiplied: false });
            }
        }
    "#;
    let app_src = r#"
        export const hostApiVersion = 1;
        export let status = "PENDING";
        export let handleCount = 0;
        let worker = null;
        export function terminateWorker() {
            if (worker) {
                worker.terminate();
                worker = null;
            }
        }
        export function mount() {
            let oversizedCode = "NONE";
            worker = __zguiServices.spawnWorker("bg", {
                onMessage(msg) {
                    if (msg instanceof Uint8Array) {
                        if (msg.byteLength === 131072 && msg[0] === (7 ^ 0x5a) && msg[131071] === (9 ^ 0x5a)) {
                            worker.postMessage({ kind: "raster" });
                            worker.postMessage({ kind: "raster" });
                        } else {
                            status = "BAD_BINARY";
                        }
                        return;
                    }
                    if (msg && msg.kind === "imageHandle") {
                        handleCount += 1;
                        if (handleCount === 1) {
                            // Explicitly release the first handle; leave the second owned by the worker.
                            msg.release();
                            msg.release(); // idempotent
                        } else if (handleCount === 2) {
                            status = `READY|${oversizedCode}|${msg.width}x${msg.height}|${msg.src.startsWith("zgui-blob://")}`;
                        }
                    }
                },
                onError(err) {
                    status = `ERR:${err.code}:${err.message}`;
                },
            });
            try {
                worker.postMessage(new Uint8Array(4 * 1024 * 1024 + 1));
            } catch (err) {
                oversizedCode = err.code ?? err.name;
            }
            const big = new Uint8Array(131072);
            big[0] = 7;
            big[131071] = 9;
            worker.postMessage(big);
            return () => {
                terminateWorker();
            };
        }
    "#;

    let fx = Fixture::new(app_src, "").with_worker(worker_src);
    let native = Native::new();
    let s = native.prepare(fx.package(), 1).unwrap();
    s.mount().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        let _ = s.checkpoint();
        let cur = string_export(&s, "status");
        if cur != "PENDING" {
            break cur;
        }
        assert!(Instant::now() < deadline, "timed out waiting for worker binary/image flow");
        let _ = native.wakes.recv_timeout(Duration::from_millis(10));
    };
    assert_eq!(status, "READY|E_PAYLOAD_INVALID|8x4|true");
    // Exactly one worker-owned image remains live (the first was released explicitly).
    assert_eq!(s.work.image_blobs().len(), 1);

    // Terminating the worker deterministically revokes all native handles it produced.
    s.invoke("terminateWorker").unwrap();
    assert_eq!(s.work.image_blobs().len(), 0);

    let report = s.retire();
    assert_eq!(report.counts, ResourceCounts::default());
}
