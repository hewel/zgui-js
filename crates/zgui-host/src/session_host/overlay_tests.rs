use super::*;
use crate::{
    package::Capabilities,
    session::SessionModule,
    test_package::{Fixture, StubSessionSurface, capture_app, channel_waker, make_mount_region, no_retry},
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::Duration,
};
use zgui::{
    platform::{SessionLockState, SurfaceId, Waker},
    view::stub::StubHost,
};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct Harness {
    _fixture: Fixture,
    dir: PathBuf,
    host: SessionHost,
    surface: StubSessionSurface,
    stub: Rc<StubHost>,
    region: MountRegion,
    waker: Arc<dyn Waker>,
}

impl Harness {
    fn apply_overlay(&mut self, path: &Path) {
        self.host.apply_overlay_update_primary(&mut self.surface, self.waker.clone(), &no_retry(), self.region.document, path);
    }
    fn status_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.region.dom.text_content(self.region.root_anchor.get())).unwrap()
    }
    fn app_sheets(&self) -> Vec<String> {
        (0..4).filter_map(|i| self.stub.stylesheet(&format!("application:{i}"))).collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host.stop(&mut self.surface);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn setup_harness(base_js: &str) -> Harness {
    let dir = std::env::temp_dir().join(format!("zgui-ovl-host-test-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&dir).unwrap();
    let fixture = Fixture::new(base_js, "").with_capabilities(Capabilities {
        shell_surfaces: true, session_lock: true, ..Capabilities::default()
    });
    let (_, stub, region) = make_mount_region();
    let (waker, _wakes) = channel_waker();
    let mut surface = StubSessionSurface::new(region.document);
    surface.surface_id = SurfaceId::new(9);
    surface.lock_state.set(Some(SessionLockState::Unlocked));
    let mut host = SessionHost::new(
        Rc::new(RefCell::new(vec![region.clone()])),
        SessionModule::package(fixture.package()),
        SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()),
        RecoveryPolicy::Propagate,
        SurfaceOpacity::Transparent,
    );
    // Duration::ZERO promotes deterministically on tick_observation() without sleeps.
    host.set_observation_duration(Duration::ZERO);
    Harness { _fixture: fixture, dir, host, surface, stub, region, waker }
}

fn sha(s: &str) -> String { format!("sha256:{:x}", Sha256::digest(s.as_bytes())) }

fn write_overlay_file(
    base_dir: &Path, filename: &str, overlay_id: &str, rollback_allowed: &[&str],
    client_metadata: serde_json::Value, ext_specs: &[(&str, &str, Option<&str>)], extra_caps: serde_json::Value,
) -> PathBuf {
    let mut extensions = Vec::new();
    for (ext_id, entry_js, css_opt) in ext_specs {
        let ext_dir = base_dir.join(format!("bundle-{overlay_id}-{}", ext_id.replace('/', "_")));
        fs::create_dir_all(ext_dir.join("dist")).unwrap();
        fs::write(ext_dir.join("dist/entry.mjs"), entry_js).unwrap();
        let mut files = serde_json::Map::from_iter([("dist/entry.mjs".into(), serde_json::json!(sha(entry_js)))]);
        let mut styles = Vec::new();
        if let Some(css) = css_opt {
            fs::write(ext_dir.join("dist/style.css"), css).unwrap();
            files.insert("dist/style.css".into(), serde_json::json!(sha(css)));
            styles.push("dist/style.css");
        }
        fs::write(ext_dir.join("dist/manifest.build.json"), serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "shared_runtime_abi": "1.0", "files": files,
        })).unwrap()).unwrap();
        extensions.push(serde_json::json!({
            "id": ext_id, "version": "1.0.0", "shared_runtime_abi": "1.0",
            "content_digest": sha(entry_js), "bundle_root": ext_dir,
            "build_manifest": "dist/manifest.build.json", "styles": styles,
            "entries": [{ "entry_id": format!("{ext_id}:main"), "kind": "panel", "bundle": "dist/entry.mjs" }],
        }));
    }
    let overlay_path = base_dir.join(filename);
    fs::write(&overlay_path, serde_json::to_vec(&serde_json::json!({
        "schema_version": 1, "overlay_id": overlay_id, "rollback_allowed_extensions": rollback_allowed,
        "effective_host_capabilities": extra_caps, "extensions": extensions, "client_metadata": client_metadata,
    })).unwrap()).unwrap();
    overlay_path
}

const SHELL_BASE_JS: &str = r#"
export const hostApiVersion = 1;
let labelNode = null;
let state = { taken: null, second: null, committed: null, currentPhase: null };
const writeState = () => { if (labelNode) __zgui.replaceText(labelNode, JSON.stringify(state)); };
export function syncStatus() {
    state.currentPhase = __zguiShellHost.getOverlayStatus().phase;
    writeState();
}
export function mount(root) {
    const status = __zguiShellHost.getOverlayStatus();
    state = { taken: null, second: null, committed: null, currentPhase: status.phase };
    labelNode = __zgui.createTextNode(JSON.stringify(state));
    __zgui.insertNode(root, labelNode, null);
    const entries = __zguiShellHost.listApprovedEntries();
    const unsubCommit = __zguiShellHost.onSessionCommitted(st => {
        state.committed = st;
        state.taken = __zguiShellHost.takeSessionHandoff();
        state.second = __zguiShellHost.takeSessionHandoff();
        state.currentPhase = __zguiShellHost.getOverlayStatus().phase;
        writeState();
        for (const entry of entries) {
            __zguiShellHost.loadApprovedEntry(entry.entryId).then(mod => { if (mod.onMount) mod.onMount(); });
        }
    });
    const unsubHandoff = __zguiShellHost.registerSessionHandoff(() => ({ tab: "status", overlay: status.overlayId }));
    return () => { unsubCommit(); unsubHandoff(); labelNode = null; __zgui.clearRoot(root); };
}
"#;

#[test]
fn primary_shell_turn_applies_only_latest_deferred_overlay_and_keeps_active_on_rejection() {
    use zgui::platform::{AppHandler, PlatformCapabilities, PlatformCx};
    let fixture = Fixture::new(r#"
        export const hostApiVersion = 1;
        export function mount(root) {
            const id = __zguiShellHost.getOverlayStatus().overlayId;
            __zgui.insertNode(root, __zgui.createTextNode(id), null);
            if (id === 'bad-mount') throw Error('deferred candidate mount failed');
            return () => __zgui.clearRoot(root);
        }
    "#, "");
    let package = fixture.package();
    let (build, directory) = (package.manifest.build_id.clone(), package.directory.clone());
    let pending = Rc::new(RefCell::new(Vec::new()));
    let roots = pending.clone();
    let mut runtime = capture_app()
        .into_handler(move |cx| { zgui::reactive::provide_context(zgui::app::Fonts::shipped_only()); Box::new(Root(roots.clone()).build(cx)) }).unwrap();
    let mut caps = PlatformCapabilities::none();
    caps.session_lock = true;
    let cx = zgui_platform_headless::Headless::new().with_capabilities(caps);
    runtime.surfaces_available(&cx);
    let mut host = SessionHost::new(pending, SessionModule::package(package),
        SessionPolicy::live(host_services::Executor::new(2, 64).unwrap()), RecoveryPolicy::Propagate, SurfaceOpacity::Opaque);
    let overlay = |id| write_overlay_file(&directory, &format!("{id}.json"), id, &["acme/a"], serde_json::Value::Null,
        &[("acme/a", "export const v = 1;", None)], serde_json::json!({}));
    let (a, b, rejected, bad_mount) = (overlay("a"), overlay("b"), overlay("rejected"), overlay("bad-mount"));
    let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&rejected).unwrap()).unwrap();
    manifest["extensions"][0]["bundle_root"] = serde_json::json!(directory.join("missing-bundle"));
    fs::write(&rejected, serde_json::to_vec(&manifest).unwrap()).unwrap();
    host.configure_initial_overlay(&a);
    let images = ImageChoice::PackageOnly;
    host.attach(&mut RuntimeSurface::new(&mut runtime, &cx, images), cx.waker(), no_retry()).unwrap();
    let document = host.region_documents().next().unwrap();
    let initial_generation = host.session(document).unwrap().generation;

    for (latest, accepted) in [(&b, true), (&rejected, false), (&bad_mount, false)] {
        let previous = host.session(document).unwrap().clone();
        cx.request_session_lock().unwrap();
        host.queue_overlay_update(a.clone());
        host.queue_overlay_update(latest.clone());
        host.shell_turn(&mut runtime, &cx, images, &[], &no_retry()).unwrap();
        assert!(Rc::ptr_eq(&previous, host.session(document).unwrap()));
        cx.try_unlock_session().unwrap();
        for _ in 0..2 { host.shell_turn(&mut runtime, &cx, images, &[], &no_retry()).unwrap(); }
        assert_eq!((host.active_overlay_id(), host.session(document).unwrap().generation), (Some("b"), initial_generation + 1));
        let region = &host.session(document).unwrap().primary().unwrap().region;
        assert_eq!(region.dom.text_content(region.root), "b");
        assert_eq!(host.acceptance().unwrap()["lastSuccessfulBuildId"], build);
        assert_eq!(Rc::ptr_eq(&previous, host.session(document).unwrap()), !accepted);
        assert!(host.pending_overlay_path().is_none());
    }
    host.stop(&mut RuntimeSurface::new(&mut runtime, &cx, images));
}

#[test]
fn overlay_three_phase_handoff_bounded_state_and_extension_css_cleanup() {
    let mut h = setup_harness(SHELL_BASE_JS);
    let ovl1 = write_overlay_file(&h.dir, "ovl1.json", "ovl-css-1", &["acme/ext-a"], serde_json::json!({"seq": 1}),
        &[("acme/ext-a", "export const onMount = () => {};", Some(".extA { padding: 8px; }"))], serde_json::json!({}));
    let ovl2 = write_overlay_file(&h.dir, "ovl2.json", "ovl-css-2", &["acme/ext-b"], serde_json::json!({"seq": 2}),
        &[("acme/ext-b", "export const onMount = () => {};", Some(".extB { padding: 12px; }"))], serde_json::json!({}));
    h.host.configure_initial_overlay(&ovl1);
    h.host.attach(&mut h.surface, h.waker.clone(), no_retry()).unwrap();
    assert!(h.app_sheets().iter().any(|css| css.contains(".extA")));

    h.apply_overlay(&ovl2);
    let st = h.status_json();
    assert_eq!(st["taken"], serde_json::json!({"tab": "status", "overlay": "ovl-css-1"}));
    assert!(st["second"].is_null());
    assert_eq!(st["committed"]["phase"], "observing");
    let sheets2 = h.app_sheets();
    assert!(!sheets2.iter().any(|css| css.contains(".extA")) && sheets2.iter().any(|css| css.contains(".extB")));

    h.host.tick_observation();
    assert_eq!(h.host.last_good_overlay_id(), Some("ovl-css-2"));
    h.host.session(h.region.document).unwrap().invoke("syncStatus").unwrap();
    assert_eq!(h.status_json()["currentPhase"], "committed");
}

#[test]
fn overlay_anti_resurrection_degrades_to_safe_base_shell_on_mount_and_observation_failures() {
    let mut h = setup_harness(SHELL_BASE_JS);
    let ovl_good = write_overlay_file(&h.dir, "good.json", "ovl-revoked-good", &["acme/revoked"], serde_json::json!({"tag": "good"}),
        &[("acme/revoked", "export const ok = 1;", Some(".extRevoked { padding: 4px; }"))], serde_json::json!({"commands": ["echo"]}));
    h.host.configure_initial_overlay(&ovl_good);
    h.host.attach(&mut h.surface, h.waker.clone(), no_retry()).unwrap();
    assert!(h.host.session(h.region.document).unwrap().effective_capabilities().commands.contains(&"echo".to_owned()));
    h.host.tick_observation();
    assert_eq!(h.host.last_good_overlay_id(), Some("ovl-revoked-good"));

    // 1. Fault during observation when new overlay revokes "acme/revoked" -> Safe Base Shell (strips caps/CSS/handoff).
    let ovl_obs_fault = write_overlay_file(&h.dir, "obs_fault.json", "ovl-obs-fault", &[], serde_json::json!({"release": 99}),
        &[("acme/faulty", "export const onMount = () => {};", None)], serde_json::json!({}));
    h.apply_overlay(&ovl_obs_fault);
    h.host.session(h.region.document).unwrap().record_fault(SessionError::InvalidState("simulated observation fault".into()));
    h.host.checkpoint(&mut h.surface, no_retry()).unwrap();
    assert!(h.host.is_safe_base_shell() && h.host.last_good_overlay_id().is_none() && h.host.active_overlay_id().is_none());
    assert!(h.host.session(h.region.document).unwrap().effective_capabilities().commands.is_empty());
    assert!(!h.app_sheets().iter().any(|css| css.contains(".extRevoked")));
    let st = h.status_json();
    assert_eq!((st["committed"]["safeBaseShell"].as_bool(), st["committed"]["lastFailure"]["rollbackBlockedByPolicy"].as_bool(),
        st["committed"]["lastFailure"]["clientMetadata"]["release"].as_i64(), st["taken"].is_null()),
        (Some(true), Some(true), Some(99), true));

    // 2. Allowed rollback keeps last_good on preflight failure; revoking active on preflight degrades to Safe Base Shell.
    let ovl_keep = write_overlay_file(&h.dir, "keep.json", "ovl-keep", &["acme/keep"], serde_json::json!({"ok": true}),
        &[("acme/keep", "export const ok = 1;", None)], serde_json::json!({}));
    h.apply_overlay(&ovl_keep);
    h.host.tick_observation();
    assert_eq!(h.host.last_good_overlay_id(), Some("ovl-keep"));

    let write_bad = |dir: &Path, name: &str, allowed: &[&str]| {
        let p = dir.join(name);
        fs::write(&p, serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "overlay_id": name, "rollback_allowed_extensions": allowed,
            "extensions": [{ "id": "acme/missing", "version": "1.0.0", "shared_runtime_abi": "1.0",
                "content_digest": format!("sha256:{}", "0".repeat(64)), "bundle_root": dir.join("missing"),
                "build_manifest": "dist/manifest.build.json", "entries": [] }]
        })).unwrap()).unwrap();
        p
    };
    let allow_bad = write_bad(&h.dir, "allow_bad.json", &["acme/keep"]);
    h.apply_overlay(&allow_bad);
    assert!(!h.host.is_safe_base_shell() && h.host.active_overlay_id() == Some("ovl-keep"));
    let revoke_bad = write_bad(&h.dir, "revoke_bad.json", &[]);
    h.apply_overlay(&revoke_bad);
    assert!(h.host.is_safe_base_shell() && h.host.active_overlay_id().is_none() && h.host.last_good_overlay_id().is_none());
}

#[test]
fn retained_lock_safe_base_and_retired_observation_guards() {
    // 1. Retained-lock Safe Base drops active/last_good while keeping deferred pending_overlay.
    let mut h = setup_harness(SHELL_BASE_JS);
    let ovl = write_overlay_file(&h.dir, "good.json", "ovl-good", &["acme/good"], serde_json::json!({"ok": true}),
        &[("acme/good", "export const ok = 1;", None)], serde_json::json!({}));
    h.host.configure_initial_overlay(&ovl);
    h.host.attach(&mut h.surface, h.waker.clone(), no_retry()).unwrap();
    h.host.tick_observation();
    assert_eq!((h.host.active_overlay_id(), h.host.last_good_overlay_id()), (Some("ovl-good"), Some("ovl-good")));
    let pending = h.dir.join("pending.json");
    h.host.queue_overlay_update(pending.clone());
    h.host.prepare_retained_lock_safe_base("runtime lock UI fault");
    assert!(h.host.is_safe_base_shell() && h.host.active_overlay_id().is_none() && h.host.last_good_overlay_id().is_none());
    assert_eq!(h.host.pending_overlay_path(), Some(pending.as_path()));

    // 2. tick_observation() never promotes a retired session's overlay to last_good.
    let mut h2 = setup_harness(SHELL_BASE_JS);
    let ovl2 = write_overlay_file(&h2.dir, "retiring.json", "ovl-retiring", &["acme/retiring"], serde_json::json!({"ok": true}),
        &[("acme/retiring", "export const ok = 1;", None)], serde_json::json!({}));
    h2.host.configure_initial_overlay(&ovl2);
    h2.host.attach(&mut h2.surface, h2.waker.clone(), no_retry()).unwrap();
    let _ = h2.host.session(h2.region.document).unwrap().clone().retire();
    h2.host.tick_observation();
    assert!(h2.host.last_good_overlay_id().is_none());
}
