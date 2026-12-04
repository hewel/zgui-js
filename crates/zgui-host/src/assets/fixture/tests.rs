use super::*;
use crate::{
    assets::AssetSource,
    test_package::Fixture,
    work::{Work, WorkSession},
};
use js_runtime::{JsRuntime, PendingException, RuntimeLimits, v8, v8_helpers::alloc_string};
use std::{sync::Arc, time::Duration};
use zgui::{
    platform::{SurfaceId, VirtualClock, WakeReason, Waker},
    view::{HostHandle, stub::StubHost},
};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self, _: WakeReason) {}
}

struct Harness {
    work: Rc<Work>,
    engine: JsRuntime,
    runtime: Rc<FixtureRuntime>,
    clock: Arc<VirtualClock>,
    _package: Fixture,
}

fn definition(services: Value, events: Value) -> FixtureDefinition {
    let fixture: FixtureDefinition = serde_json::from_value(
        json!({"schemaVersion": 1, "id": "test", "services": services, "events": events}),
    )
    .unwrap();
    fixture.validate().unwrap();
    fixture
}

fn assets(latency: u32) -> Value {
    json!({"provider":"mock-text-assets-v1","latencyMs":latency,"initialState":{"assets":{"test.txt":{}}}})
}

impl Harness {
    fn new(definition: FixtureDefinition) -> Self {
        let package = Fixture::new(
            "export const hostApiVersion = 1; export function mount() { return () => {}; }",
            "",
        );
        let clock = Arc::new(VirtualClock::new());
        let env = Environment::new(clock.clone(), Some(1000), 7);
        let runtime = FixtureRuntime::new(definition, env.clone());
        let pkg = package.package();
        let capabilities = Arc::new(pkg.manifest.capabilities.clone());
        let work = Work::new(
            WorkSession {
                package: Some(pkg),
                capabilities,
                generation: 7,
                assets: AssetSource::Fixture(runtime.clone()),
                fonts: zgui::app::Fonts::shipped_only(),
                offscreen_capture_supported: false,
                resolved: Default::default(),
                launch: Default::default(),
            },
            HostHandle::from_rc(Rc::new(StubHost::default())),
            SurfaceId::new(7),
            Arc::new(NoWake),
        );
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine
            .with_context(|s| {
                env.install(s)?;
                work.install(s)
            })
            .unwrap();
        engine
            .evaluate_script("globalThis.seen = []; globalThis.errors = []; 'initialized'")
            .unwrap();
        work.mounting();
        work.mounted();
        Self {
            work,
            engine,
            runtime,
            clock,
            _package: package,
        }
    }

    fn script(&mut self, source: &str) -> String {
        self.engine
            .with_context(|s| {
                let source = alloc_string(s, source)?;
                let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
                let value = script.run(s).ok_or(PendingException)?;
                let text = value.to_string(s).ok_or(PendingException)?;
                Ok(text.to_rust_string_lossy(s))
            })
            .unwrap()
    }

    fn deliver(&mut self) {
        for _ in 0..512 {
            if let Some(completion) = self.work.next_completion() {
                self.engine
                    .with_context(|s| self.work.settle(s, completion))
                    .unwrap();
            } else {
                assert!(self.engine.pump_jobs().diagnostics.is_empty());
                return;
            }
            assert!(self.engine.pump_jobs().diagnostics.is_empty());
        }
        panic!("fixture test exceeded bounded delivery count");
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.work.finish_stop();
    }
}

#[test]
fn sticky_contract_failures_and_finalize_enforce_unacknowledged_errors() {
    for (services, source, expected) in [
        (
            json!({}),
            "__zguiServices.readTextAsset('test.txt')",
            "E_FIXTURE_MISSING_SERVICE",
        ),
        (
            json!({"assets": assets(0)}),
            "__zguiServices.readTextAsset('../test.txt')",
            "E_FIXTURE_CONTRACT",
        ),
        (
            json!({"images": {"blobs": {}}}),
            "__zguiServices.registerImageAsset('test.txt')",
            "E_FIXTURE_CONTRACT",
        ),
    ] {
        let mut h = Harness::new(definition(services, json!([])));
        assert_eq!(
            h.script(&format!("try {{ {source}; 'ok' }} catch (e) {{ e.code }}")),
            expected
        );
        assert_eq!(h.work.contract_failure().unwrap().code, expected);
        assert_eq!(h.runtime.finalize().unwrap_err().code, expected);
        assert!(h.work.image_blobs().is_empty());
    }

    // Injected errors fail finalize until explicitly acknowledged with matching error code.
    let mut h = Harness::new(definition(json!({"assets": assets(0)}), json!([])));
    h.runtime
        .emit(
            "assets.state",
            &json!({"assets":{"test.txt":{"error":{"code":"Io","message":"injected"}}}}),
        )
        .unwrap();
    h.script("__zguiServices.readTextAsset('test.txt').promise.catch(e => errors.push(e.code));");
    h.runtime.release_due().unwrap();
    h.deliver();
    assert_eq!(h.script("errors.join(',')"), "Io");
    assert_eq!(
        h.runtime.finalize().unwrap_err().code,
        "E_FIXTURE_UNEXPECTED_ERROR"
    );
    h.runtime
        .assert_calls("assets", "readTextAsset", 1, None)
        .unwrap();
    assert!(
        h.runtime.finalize().is_err(),
        "count-only assertion must not acknowledge error"
    );
    h.runtime
        .assert_calls("assets", "readTextAsset", 1, Some("Io"))
        .unwrap();
    h.runtime.finalize().unwrap();
}

#[test]
fn virtual_clock_cancellation_retires_pending_and_selected_requests() {
    // 1. Cancel before deadline removes pending request cleanly.
    let mut h = Harness::new(definition(json!({"assets": assets(20)}), json!([])));
    h.script("globalThis.r1 = __zguiServices.readTextAsset('test.txt'); r1.promise.catch(e => errors.push(e.code)); r1.cancel();");
    assert_eq!(h.runtime.next_deadline_us(), None);
    h.clock.advance(Duration::from_millis(20));
    assert!(!h.runtime.release_due().unwrap());
    h.deliver();
    assert_eq!(h.script("errors.join(',')"), "Cancelled");

    // 2. Cancel after selection (ready completion) still resolves as Cancelled without delivering value.
    h.script("globalThis.r2 = __zguiServices.readTextAsset('test.txt'); r2.promise.then(v => seen.push(v), e => errors.push(e.code));");
    h.clock.advance(Duration::from_millis(20));
    h.runtime.release_due().unwrap();
    let selected = h.work.next_completion().unwrap();
    h.script("r2.cancel(); r2.cancel();");
    h.engine
        .with_context(|s| h.work.settle(s, selected))
        .unwrap();
    h.deliver();
    assert_eq!(
        h.script("seen.length + ':' + errors.join(',')"),
        "0:Cancelled,Cancelled"
    );
    assert_eq!(h.work.counts(), (0, 0, 0));
    h.runtime.finalize().unwrap();
}

#[test]
fn fixture_fs_merges_identical_seeds_accepts_top_level_grants_and_rejects_conflicts() {
    let merged = definition(
        json!({
            "files": {
                "dirs": ["/work"],
                "files": { "/work/shared.txt": "same" },
                "symlinks": { "/work/link": "/work/shared.txt" },
                "bookmarks": [{ "token": "bm-1", "kind": "dir", "path": "/work", "mode": "read" }]
            },
            "systemFiles": {
                "dirs": ["/work", "/sys-only"],
                "files": { "/work/shared.txt": "same" },
                "symlinks": { "/work/link": "/work/shared.txt" }
            },
            "grants": [{ "token": "top-sys-1", "kind": "system-dir", "path": "/sys-only", "mode": "read", "label": "sys-only", "createdMs": 99 }]
        }),
        json!([]),
    );
    let runtime = FixtureRuntime::new(
        merged,
        Environment::new(Arc::new(VirtualClock::new()), Some(0), 0),
    );
    assert!(
        runtime.contract_failure().is_none()
            && runtime.fs().is_dir_no_follow(Path::new("/sys-only"))
    );
    assert_eq!(runtime.fs().list_grants().len(), 2);

    for bad_services in [
        json!({ "files": { "files": { "/work/doc.txt": "alpha" } }, "systemFiles": { "files": { "/work/doc.txt": "beta" } } }),
        json!({ "files": { "files": { "/work/item": "file" } }, "systemFiles": { "dirs": ["/work/item"] } }),
        json!({ "files": { "symlinks": { "/work/link": "/a" } }, "systemFiles": { "symlinks": { "/work/link": "/b" } } }),
        json!({
            "files": { "dirs": ["/work"], "bookmarks": [{ "token": "dup", "kind": "dir", "path": "/work", "mode": "read" }] },
            "grants": [{ "token": "dup", "kind": "system-dir", "path": "/work", "mode": "read", "label": "work", "createdMs": 1 }]
        }),
    ] {
        let def: FixtureDefinition = serde_json::from_value(
            json!({"schemaVersion": 1, "id": "conflict", "events": [], "services": bad_services}),
        )
        .unwrap();
        assert!(
            def.validate().is_err(),
            "conflict should fail validation: {bad_services}"
        );
    }
}
