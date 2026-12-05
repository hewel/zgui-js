use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!("zgui-preview-recovery-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))))
    }
}
impl Drop for Directory { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

struct Scripted { executed: Vec<String>, failure_step: Option<String> }
impl ledger::StepDriver for Scripted {
    fn begin_step(&mut self, _action: u64, _step: &Step) -> Value { json!({"timeUs":0}) }
    fn readiness(&self) -> Value { json!({"timeUs":0}) }
    fn execute(&mut self, step: &Step) -> Result<Value, Fault> {
        self.executed.push(step.id().to_owned());
        if self.failure_step.as_deref() == Some(step.id()) {
            return Err(Error::new("E_ASSERTION", 4, "assertion failed").into());
        }
        Ok(json!({"ok":true}))
    }
}

fn settle_step(id: &str) -> Step { Step::Settle { id: id.to_owned(), timeout_ms: None } }
fn capture_step(id: &str) -> Step { Step::Capture { id: id.to_owned(), capture_id: id.to_owned(), surface: "main".into(), required_frame_time_us: None, allowed_pending_assets: Vec::new() } }
fn assert_step(id: &str) -> Step { Step::Assert { id: id.to_owned(), target: scenario::Target { surface: "main".into(), selector: scenario::Selector::TestId("x".into()) }, check: scenario::Check::Exists(true) } }

#[test]
fn publication_failures_and_sealed_inventory_preserve_cause_and_integrity() {
    let cause = json!({"code":"E_JS_EXCEPTION","message":"mount failure","stage":"mount","exitCode":3});
    let w = output::publication_failure("run", Error::new("E_OUTPUT_LIMIT", 8, "budget"), &json!({"firstError":cause}));
    let c = output::publication_failure("run", Error::new("E_OUTPUT_IO", 8, "missing"), &w);
    assert_eq!((c["originalError"].clone(), c["exitCode"].as_u64()), (cause, Some(8)));

    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 1024 * 1024).unwrap();
    out.bytes("capture.bin", "capture", b"original").unwrap();
    out.seal_worker().unwrap();
    out.restore_worker().unwrap();
    std::fs::write(dir.0.join("capture.bin"), b"tampered").unwrap();
    assert_eq!(out.restore_worker().unwrap_err().code, "E_OUTPUT_IO");
}

#[test]
fn ledger_stops_on_first_fault_counts_once_and_preserves_cause_across_collisions_and_teardown() {
    // Stop on first failed step, reject second dispatch, count captures/assertions once, teardown cannot replace app cause.
    let dir = Directory::new();
    let out = Rc::new(RefCell::new(Output::create(&dir.0, 1024 * 1024).unwrap()));
    let mut ledger = RunLedger::new(Instant::now());
    ledger.identity(json!({"buildId":"b1"}), json!("s1"), true);
    let mut driver = Scripted { executed: Vec::new(), failure_step: Some("bad-cap".into()) };
    let steps = vec![assert_step("one"), capture_step("good"), assert_step("two"), capture_step("bad-cap"), assert_step("three")];
    assert_eq!(ledger.execute(&steps, &mut driver, &out).unwrap_err().error.code, "E_ASSERTION");
    assert_eq!(driver.executed, vec!["one", "good", "two", "bad-cap"]);
    assert!(ledger.execute(&[settle_step("late")], &mut driver, &out).is_err());
    ledger.cleanup(json!({"verified":false,"clean":false}), Some(Error::new("E_TEARDOWN", 8, "teardown").into()), Some(&out));
    let res = ledger.finish(Some(&out), None);
    assert_eq!((res["firstError"]["code"].as_str(), res["captureCount"].as_u64(), res["assertions"].clone()),
        (Some("E_ASSERTION"), Some(1), json!({"passed":2,"failed":0})));
    assert_eq!(res["artifacts"]["latestCapture"], "captures/good.png");
    assert!(res["originalError"].is_null());

    // Result publication collision preserves earlier application cause; exhausted output keeps mount sentinel behind exit 8.
    let dir = Directory::new();
    let out = Rc::new(RefCell::new(Output::create(&dir.0, 1024 * 1024).unwrap()));
    out.borrow_mut().json("progress/result-000001.json", "action-result", &json!({"earlier":true})).unwrap();
    let mut ledger = RunLedger::new(Instant::now());
    let mut driver = Scripted { executed: Vec::new(), failure_step: Some("b".into()) };
    assert_eq!(ledger.execute(&[assert_step("b")], &mut driver, &out).unwrap_err().error.code, "E_OUTPUT_IO");
    let res = ledger.finish(Some(&out), None);
    assert_eq!((res["exitCode"].as_u64(), res["firstError"]["code"].as_str(), res["originalError"]["code"].as_str()),
        (Some(8), Some("E_OUTPUT_IO"), Some("E_ASSERTION")));

    let dir = Directory::new();
    let out = Rc::new(RefCell::new(Output::create(&dir.0, 16).unwrap()));
    let mut mount = RunLedger::new(Instant::now());
    mount.fail(Error::new("E_JS_EXCEPTION", 3, "mount sentinel").into(), Some(&out));
    let res = mount.finish(Some(&out), None);
    assert_eq!((res["exitCode"].as_u64(), res["originalError"]["code"].as_str()), (Some(8), Some("E_JS_EXCEPTION")));
}

#[test]
fn heap_gates_and_watchdog_progress() {
    use crate::session::RuntimeTelemetry;
    for (max_peak, max_post, earlier_fault, code, exit, clean) in [
        (512_000, 300_000, false, None, 0, true),
        (511_999, 300_000, false, Some("E_MEMORY_BUDGET"), 5, true),
        (512_000, 299_999, false, Some("E_TEARDOWN"), 8, false),
        (511_999, 299_999, false, Some("E_MEMORY_BUDGET"), 5, false),
        (511_999, 299_999, true, Some("E_ASSERTION"), 4, false),
    ] {
        let dir = Directory::new();
        let out = Rc::new(RefCell::new(Output::create(&dir.0, 1024 * 1024).unwrap()));
        let mut ledger = RunLedger::new(Instant::now());
        ledger.set_heap_budgets(Some(max_peak), Some(max_post));
        if earlier_fault {
            let mut driver = Scripted { executed: Vec::new(), failure_step: Some("b".into()) };
            assert!(ledger.execute(&[assert_step("b")], &mut driver, &out).is_err());
        }
        ledger.observations(1, 0, Some(RuntimeTelemetry {
            js_heap_bytes: 512_000, js_heap_post_dispose_bytes: 300_000, js_memory_limit_bytes: 67_108_864, ..Default::default()
        }), Value::Null);
        ledger.cleanup(json!({"verified":true,"clean":true}), None, Some(&out));
        let res = ledger.finish(Some(&out), None);
        assert_eq!((res["firstError"]["code"].as_str(), res["exitCode"].as_u64(), res["teardown"]["clean"].as_bool()),
            (code, Some(exit), Some(clean)));
    }

    let dir = Directory::new();
    let progress = dir.0.join("progress");
    std::fs::create_dir_all(&progress).unwrap();
    std::fs::write(progress.join("action-000001.json"), br#"{"stage":"capture","step":"initial","actionSequence":1}"#).unwrap();
    std::fs::write(progress.join("result-000001.json"), br#"{"sequence":1,"id":"initial","op":"capture","status":"passed","wallDurationUs":12000}"#).unwrap();
    std::fs::write(progress.join("action-000002.json"), br#"{"stage":"pointer.click","step":"click-btn","actionSequence":2}"#).unwrap();
    let summary = watchdog_progress(&dir.0, 10).unwrap();
    assert_eq!(summary.summary_suffix(), "completed 1/10 steps; in-flight: click-btn");
    assert_eq!(summary.to_details()["avgCompletedStepMs"], 12);
}

#[test]
fn ledger_finish_publishes_work_counts_memory_ledger_and_uss_metrics() {
    use crate::session::{ProcessMemory, RuntimeTelemetry};

    let dir = Directory::new();
    let out = Rc::new(RefCell::new(Output::create(&dir.0, 1024 * 1024).unwrap()));
    let mut ledger = RunLedger::new(Instant::now());
    ledger.identity(json!({"buildId":"b1"}), json!("s-metrics"), true);
    ledger.record_run_telemetry(json!({
        "framePhases": {
            "frames": 2,
            "presentedFrames": 2,
            "imageDemandScans": 3,
            "imageSecondPassScans": 1,
            "imageDemandNodesScanned": 12,
            "imageDecodesKicked": 2,
            "imageProbesKicked": 1
        },
        "previewOverhead": { "totalUs": 100 },
        "checkpoints": { "generation": 1, "outOfFrameCount": 2 },
        "workCounts": {
            "generation": 1,
            "bridgeCalls": 18,
            "nodesCreated": 6,
            "nodesRemoved": 1,
            "bridgesEntered": 3,
            "docsMutated": 2,
            "imageDemandScans": 3,
            "imageSecondPassScans": 1,
            "imageDemandNodesScanned": 12,
            "imageDecodesKicked": 2,
            "imageProbesKicked": 1,
            "monitorTopologyRebuilds": 1,
            "surfacesPresented": { "main": 2 }
        },
        "memoryLedger": {
            "schemaVersion": 1,
            "process": null,
            "js": { "usedHeapBytes": 1024, "sessions": [] },
            "cpu": { "encodedUniqueBytes": 512 },
            "gpu": { "totalDeviceBytes": 4096 },
            "surfaces": []
        }
    }));
    ledger.observations(
        1,
        2,
        Some(RuntimeTelemetry {
            js_heap_bytes: 256_000,
            js_heap_live_bytes: 200_000,
            js_heap_post_dispose_bytes: 64_000,
            js_memory_limit_bytes: 67_108_864,
            process_memory: Some(ProcessMemory {
                rss_bytes: 50_000,
                pss_bytes: 40_000,
                pss_anon_bytes: 30_000,
                pss_file_bytes: 10_000,
                private_clean_bytes: 6_000,
                private_dirty_bytes: 24_000,
                uss_bytes: 30_000,
            }),
            ..Default::default()
        }),
        Value::Null,
    );
    ledger.cleanup(json!({"verified":true,"clean":true}), None, Some(&out));
    let res = ledger.finish(Some(&out), None);
    assert_eq!(res["exitCode"].as_u64(), Some(0));

    let metrics: Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("metrics.json")).unwrap()).unwrap();
    assert_eq!(metrics["privateCleanBytes"].as_u64(), Some(6_000));
    assert_eq!(metrics["privateDirtyBytes"].as_u64(), Some(24_000));
    assert_eq!(metrics["ussBytes"].as_u64(), Some(30_000));
    assert_eq!(metrics["availability"]["workCounts"], json!(true));
    assert_eq!(metrics["availability"]["memoryLedger"], json!(true));
    assert_eq!(metrics["framePhases"]["imageDemandScans"], json!(3));
    assert_eq!(metrics["workCounts"]["bridgeCalls"], json!(18));
    assert_eq!(metrics["workCounts"]["monitorTopologyRebuilds"], json!(1));
    assert_eq!(metrics["workCounts"]["surfacesPresented"]["main"], json!(2));
    assert_eq!(metrics["memoryLedger"]["schemaVersion"], json!(1));

    // When no session mounted (workCounts absent), availability flags stay false cleanly.
    let dir_empty = Directory::new();
    let out_empty = Rc::new(RefCell::new(Output::create(&dir_empty.0, 1024 * 1024).unwrap()));
    let mut empty_ledger = RunLedger::new(Instant::now());
    empty_ledger.record_run_telemetry(json!({
        "framePhases": { "frames": 0 },
        "previewOverhead": { "totalUs": 0 }
    }));
    let res_empty = empty_ledger.finish(Some(&out_empty), None);
    assert_eq!(res_empty["exitCode"].as_u64(), Some(0));
    let metrics_empty: Value =
        serde_json::from_slice(&std::fs::read(dir_empty.0.join("metrics.json")).unwrap()).unwrap();
    assert_eq!(metrics_empty["availability"]["workCounts"], json!(false));
    assert_eq!(metrics_empty["availability"]["memoryLedger"], json!(false));
    assert!(metrics_empty["workCounts"].is_null());
    assert!(metrics_empty["memoryLedger"].is_null());
}
