use super::*;
use std::sync::atomic::{AtomicU64,Ordering};

struct Directory(PathBuf);
impl Directory {
    fn new()->Self {
        static NEXT:AtomicU64=AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!("zgui-preview-recovery-{}-{}",std::process::id(),NEXT.fetch_add(1,Ordering::Relaxed))))
    }
}
impl Drop for Directory { fn drop(&mut self) { let _=std::fs::remove_dir_all(&self.0); } }

#[test]
fn successive_publication_failures_retain_the_application_cause() {
    let cause=json!({"code":"E_JS_EXCEPTION","message":"original mount failure","stage":"mount","exitCode":3});
    let worker=output::publication_failure("run",Error::new("E_OUTPUT_LIMIT",8,"diagnostic budget"),&json!({"firstError":cause}));
    let controller=output::publication_failure("run",Error::new("E_OUTPUT_IO",8,"missing worker inventory"),&worker);
    let final_result=output::publication_failure("run",Error::new("E_OUTPUT_LIMIT",8,"final result budget"),&controller);
    assert_eq!(final_result["originalError"],cause);
    assert_eq!(final_result["exitCode"],8);
}

#[test]
fn sealed_inventory_rejects_modified_worker_bytes() {
    let directory=Directory::new();
    let mut output=Output::create(&directory.0,1024*1024).unwrap();
    output.bytes("capture.bin","capture",b"original").unwrap();
    output.seal_worker().unwrap();
    output.restore_worker().unwrap();
    std::fs::write(directory.0.join("capture.bin"),b"tampered").unwrap();
    assert_eq!(output.restore_worker().unwrap_err().code,"E_OUTPUT_IO");
}

struct Scripted { executed:Vec<String>, failure_step:Option<String> }
impl ledger::StepDriver for Scripted {
    fn begin_step(&mut self,_action:u64,_step:&Step)->Value { json!({"timeUs":0}) }
    fn readiness(&self)->Value { json!({"timeUs":0}) }
    fn execute(&mut self,step:&Step)->Result<Value,Fault> {
        self.executed.push(step.id().to_owned());
        if self.failure_step.as_deref()==Some(step.id()) {
            return Err(Error::new("E_ASSERTION",4,"assertion failed").into());
        }
        Ok(json!({"ok":true}))
    }
}

fn settle_step(id:&str)->Step { Step::Settle{id:id.to_owned(),timeout_ms:None} }
fn capture_step(id:&str)->Step { Step::Capture{id:id.to_owned(),capture_id:id.to_owned(),surface:"main".into(),required_frame_time_us:None,allowed_pending_assets:Vec::new()} }
fn assert_step(id:&str)->Step { Step::Assert{id:id.to_owned(),
    target:scenario::Target{surface:"main".into(),selector:scenario::Selector::TestId("x".into())},
    check:scenario::Check::Exists(true)} }

#[test]
fn ledger_stops_after_the_first_failed_step_and_keeps_monotonic_actions() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    let mut ledger=RunLedger::new(Instant::now());
    ledger.identity(json!({"buildId":"build-one"}),json!("scenario-one"),true);
    let mut driver=Scripted{executed:Vec::new(),failure_step:Some("b".into())};
    let steps=vec![settle_step("a"),assert_step("b"),capture_step("c")];
    let fault=ledger.execute(&steps,&mut driver,&output).unwrap_err();
    assert_eq!(fault.error.code,"E_ASSERTION");
    assert_eq!(driver.executed,vec!["a","b"]);
    assert!(ledger.has_failed());
    // A second dispatch is rejected without attempting another action.
    assert!(ledger.execute(&[settle_step("d")],&mut driver,&output).is_err());
    assert_eq!(driver.executed,vec!["a","b"]);
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["status"],"failed");
    assert_eq!(result["firstError"]["code"],"E_ASSERTION");
    assert_eq!(result["firstError"]["stage"],"assert");
    assert_eq!(result["firstError"]["step"],"b");
    assert_eq!(result["firstError"]["actionSequence"],2);
    assert_eq!(result["assertions"]["failed"],1);
    assert_eq!(result["captureCount"],0);
    assert!(directory.0.join("progress/result-000002.json").is_file());
    assert!(!directory.0.join("progress/result-000003.json").exists());
    assert!(directory.0.join("failure-cause.json").is_file());
}

#[test]
fn ledger_counts_assertions_and_captures_exactly_once() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    let mut ledger=RunLedger::new(Instant::now());
    let mut driver=Scripted{executed:Vec::new(),failure_step:Some("bad-capture".into())};
    let steps=vec![assert_step("one"),capture_step("good"),assert_step("two"),capture_step("bad-capture"),assert_step("three")];
    assert!(ledger.execute(&steps,&mut driver,&output).is_err());
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["assertions"],json!({"passed":2,"failed":0}));
    // The failed capture executed but was never published, so it is not counted.
    assert_eq!(result["captureCount"],1);
    // Artifact paths come from the step's capture ID, not driver payload fields.
    assert_eq!(result["artifacts"]["latestCapture"],"captures/good.png");
    assert_eq!(result["artifacts"]["latestTree"],"captures/good.tree.json");
}

#[test]
fn ledger_result_publication_collision_preserves_application_cause() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    // A row already occupying the result path collides with this action's write.
    output.borrow_mut().json("progress/result-000001.json","action-result",&json!({"earlier":true})).unwrap();
    let mut ledger=RunLedger::new(Instant::now());
    ledger.identity(json!({"buildId":"build-one"}),json!("scenario-one"),true);
    let mut driver=Scripted{executed:Vec::new(),failure_step:Some("b".into())};
    let fault=ledger.execute(&[assert_step("b")],&mut driver,&output).unwrap_err();
    assert_eq!(fault.error.code,"E_OUTPUT_IO");
    let cause=std::fs::read(directory.0.join("failure-cause.json")).unwrap();
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["exitCode"],8);
    assert_eq!(result["firstError"]["code"],"E_OUTPUT_IO");
    assert_eq!(result["originalError"]["code"],"E_ASSERTION");
    // The publication failure did not replace the persisted application cause.
    assert_eq!(std::fs::read(directory.0.join("failure-cause.json")).unwrap(),cause);
}

#[test]
fn ledger_successful_step_publication_collision_persists_cause_before_cleanup() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    output.borrow_mut().json("progress/result-000001.json","action-result",&json!({"earlier":true})).unwrap();
    let mut ledger=RunLedger::new(Instant::now());
    let mut driver=Scripted{executed:Vec::new(),failure_step:None};
    // The step succeeded, but its result row cannot be published.
    let fault=ledger.execute(&[settle_step("a"),settle_step("b")],&mut driver,&output).unwrap_err();
    assert_eq!(fault.error.code,"E_OUTPUT_IO");
    // The first publication cause is on disk before any cleanup can run.
    assert_eq!(driver.executed,vec!["a"]);
    let cause:Value=serde_json::from_slice(&std::fs::read(directory.0.join("failure-cause.json")).unwrap()).unwrap();
    assert_eq!(cause["summary"]["code"],"E_OUTPUT_IO");
    let before=std::fs::read(directory.0.join("failure-cause.json")).unwrap();
    ledger.cleanup(json!({"verified":false,"clean":false}),Some(Error::new("E_TEARDOWN",8,"teardown also failed").into()),Some(&output));
    assert_eq!(std::fs::read(directory.0.join("failure-cause.json")).unwrap(),before);
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["exitCode"],8);
    assert_eq!(result["firstError"]["code"],"E_OUTPUT_IO");
}

#[test]
fn ledger_teardown_cause_survives_later_evidence_publication_failure() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    let mut ledger=RunLedger::new(Instant::now());
    let mut driver=Scripted{executed:Vec::new(),failure_step:None};
    assert!(ledger.execute(&[assert_step("a")],&mut driver,&output).is_ok());
    ledger.enter("fixture-finalize");
    ledger.cleanup(json!({"verified":false,"clean":false}),Some(Error::new("E_TEARDOWN",8,"teardown failed").into()),Some(&output));
    assert!(directory.0.join("failure-cause.json").is_file());
    ledger.publication_failed("failure-evidence",Error::new("E_OUTPUT_IO",8,"cannot read evidence"),Some(&output));
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["exitCode"],8);
    assert_eq!(result["firstError"]["code"],"E_OUTPUT_IO");
    assert_eq!(result["originalError"]["code"],"E_TEARDOWN");
    assert_eq!(result["originalError"]["stage"],"teardown");
    assert!(result["originalError"]["step"].is_null());
}

#[test]
fn ledger_teardown_fault_cannot_replace_an_application_cause() {
    let directory=Directory::new();
    let output=Rc::new(RefCell::new(Output::create(&directory.0,1024*1024).unwrap()));
    let mut ledger=RunLedger::new(Instant::now());
    let mut driver=Scripted{executed:Vec::new(),failure_step:Some("b".into())};
    assert!(ledger.execute(&[assert_step("b")],&mut driver,&output).is_err());
    ledger.cleanup(json!({"verified":false,"clean":false}),Some(Error::new("E_TEARDOWN",8,"teardown also failed").into()),Some(&output));
    let result=ledger.finish(Some(&output),None);
    assert_eq!(result["firstError"]["code"],"E_ASSERTION");
    assert!(result["originalError"].is_null());
}

#[test]
fn heap_gates_report_peak_and_teardown_failures_without_replacing_a_step_fault() {
    use crate::session::RuntimeTelemetry;

    for (max_peak, max_post, earlier_fault, code, exit, clean) in [
        (512_000, 300_000, false, None, 0, true),
        (511_999, 300_000, false, Some("E_MEMORY_BUDGET"), 5, true),
        (512_000, 299_999, false, Some("E_TEARDOWN"), 8, false),
        (511_999, 299_999, false, Some("E_MEMORY_BUDGET"), 5, false),
        (511_999, 299_999, true, Some("E_ASSERTION"), 4, false),
    ] {
        let directory = Directory::new();
        let output = Rc::new(RefCell::new(Output::create(&directory.0, 1024 * 1024).unwrap()));
        let mut ledger = RunLedger::new(Instant::now());
        ledger.set_heap_budgets(Some(max_peak), Some(max_post));
        if earlier_fault {
            let mut driver = Scripted { executed: Vec::new(), failure_step: Some("broken".into()) };
            assert!(ledger.execute(&[assert_step("broken")], &mut driver, &output).is_err());
        }
        ledger.observations(1, 0, Some(RuntimeTelemetry {
            js_heap_bytes: 512_000,
            js_heap_post_dispose_bytes: 300_000,
            js_memory_limit_bytes: 67_108_864,
            ..RuntimeTelemetry::default()
        }), Value::Null);
        ledger.cleanup(json!({"verified":true,"clean":true}), None, Some(&output));
        let result = ledger.finish(Some(&output), None);
        assert_eq!(result["firstError"]["code"].as_str(), code);
        assert_eq!(result["exitCode"], exit);
        assert_eq!(result["teardown"]["clean"], clean);
        if code == Some("E_MEMORY_BUDGET") {
            assert_eq!(result["firstError"]["details"], json!({
                "jsHeapBytes":512_000,"maxJsHeapUsedBytes":511_999,"jsMemoryLimitBytes":67_108_864
            }));
        }
        if !clean {
            let diagnostics = std::fs::read_to_string(directory.0.join("diagnostics.jsonl")).unwrap();
            assert!(diagnostics.lines().any(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["stage"] == "teardown" && row["error"]["code"] == "E_TEARDOWN"
                    && row["error"]["details"] == json!({
                        "jsHeapPostDisposeBytes":300_000,"maxJsHeapPostDisposeBytes":299_999
                    })
            }), "{diagnostics}");
        }
    }
}

#[test]
fn ledger_exhausted_output_keeps_the_earliest_cause_and_exit_8() {
    let directory=Directory::new();
    // The budget admits the ownership claim but fails every later publication.
    let output=Rc::new(RefCell::new(Output::create(&directory.0,16).unwrap()));
    let mut ledger=RunLedger::new(Instant::now());
    ledger.identity(json!({"buildId":"build-one"}),json!("scenario-one"),true);
    let mut driver=Scripted{executed:Vec::new(),failure_step:Some("b".into())};
    assert!(ledger.execute(&[settle_step("a"),assert_step("b")],&mut driver,&output).is_err());
    // The first progress publication already failed; no step executed.
    assert!(driver.executed.is_empty());
    assert!(ledger.has_failed());
    // A mount sentinel arriving while output is exhausted still survives as
    // the original cause behind the exit-8 publication failure.
    let mut mount=RunLedger::new(Instant::now());
    mount.fail(Error::new("E_JS_EXCEPTION",3,"mount sentinel").into(),Some(&output));
    let result=mount.finish(Some(&output),None);
    assert_eq!(result["status"],"failed");
    assert_eq!(result["exitCode"],8);
    assert_eq!(result["originalError"]["code"],"E_JS_EXCEPTION");
}

#[test]
fn watchdog_progress_summarizes_last_completed_and_in_flight_steps() {
    let directory = Directory::new();
    let progress = directory.0.join("progress");
    std::fs::create_dir_all(&progress).unwrap();
    std::fs::write(
        progress.join("action-000001.json"),
        serde_json::to_vec(&json!({"stage":"capture","step":"initial","actionSequence":1})).unwrap(),
    )
    .unwrap();
    std::fs::write(
        progress.join("result-000001.json"),
        serde_json::to_vec(&json!({"sequence":1,"id":"initial","op":"capture","status":"passed","wallDurationUs":12000})).unwrap(),
    )
    .unwrap();
    std::fs::write(
        progress.join("action-000002.json"),
        serde_json::to_vec(&json!({"stage":"pointer.click","step":"click-btn","actionSequence":2})).unwrap(),
    )
    .unwrap();

    let progress = watchdog_progress(&directory.0, 10).expect("progress summary");
    let summary = progress.to_details();
    assert_eq!(progress.summary_suffix(), "completed 1/10 steps; in-flight: click-btn");
    assert_eq!(summary["totalSteps"], 10);
    assert_eq!(summary["completedSteps"], 1);
    assert_eq!(summary["lastCompletedStep"]["id"], "initial");
    assert_eq!(summary["lastCompletedStep"]["sequence"], 1);
    assert_eq!(summary["inFlightStep"]["step"], "click-btn");
    assert_eq!(summary["inFlightStep"]["sequence"], 2);
    assert_eq!(summary["avgCompletedStepMs"], 12);
}
