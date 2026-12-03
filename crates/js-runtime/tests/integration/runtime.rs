use js_runtime::{DiagnosticKind, JsRuntime, RejectionPolicy, RuntimeLimits};
use rquickjs::Function;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

fn runtime() -> JsRuntime {
    JsRuntime::new(RuntimeLimits::default()).unwrap()
}

fn defer_js(runtime: &mut JsRuntime, source: &str) {
    runtime
        .with_context(|ctx| ctx.eval::<Function, _>(source)?.defer(()))
        .unwrap();
}

#[test]
fn script_calls_native_function_and_preserves_exceptions() {
    let mut runtime = runtime();
    let text = Rc::new(RefCell::new(String::new()));
    let target = text.clone();
    runtime
        .with_context(|ctx| {
            let callback = Function::new(ctx.clone(), move |value: String| {
                *target.borrow_mut() = value;
            })?;
            ctx.globals().set("setNativeText", callback)
        })
        .unwrap();
    assert_eq!(
        runtime.evaluate_script("setNativeText('native text'); 'updated'").unwrap(),
        "updated"
    );
    assert_eq!(&*text.borrow(), "native text");

    let error = runtime
        .evaluate_script("function broken() { throw new Error('script sentinel'); } broken();")
        .unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Exception);
    assert_eq!(error.message, "script sentinel");
    assert!(error.stack.as_deref().unwrap().contains("broken"));

    let thrown_str = runtime.evaluate_script("throw 'thrown string sentinel'").unwrap_err();
    assert_eq!(thrown_str.message, "thrown string sentinel");

    // Owned diagnostics do not poison subsequent entries or depend on runtime lifetime.
    assert_eq!(runtime.evaluate_script("'recovered'").unwrap(), "recovered");
    drop(runtime);
    assert_eq!(error.message, "script sentinel");
}

#[test]
fn module_lifecycle_handles_jobs_rejections_and_pending_completion() {
    let mut rt = runtime();
    let result = rt
        .run_smoke_module(
            "jobs.mjs",
            "let ready = false; await Promise.resolve().then(() => { ready = true; });
             export function runSmoke() { if (!ready) throw new Error('unsettled'); return 'module:ok'; }",
        )
        .unwrap();
    assert_eq!(result, "module:ok");

    let rejected = runtime()
        .run_smoke_module(
            "rejected.mjs",
            "throw new Error('module rejection sentinel'); export function runSmoke() { return 'bad'; }",
        )
        .unwrap_err();
    assert_eq!(rejected.kind, DiagnosticKind::Exception);
    assert_eq!(rejected.message, "module rejection sentinel");

    let pending = runtime()
        .run_smoke_module(
            "pending.mjs",
            "await new Promise(() => {}); export function runSmoke() { return 'bad'; }",
        )
        .unwrap_err();
    assert_eq!(pending.kind, DiagnosticKind::PendingModule);
}

#[test]
fn job_exception_retained_and_later_jobs_still_execute() {
    let mut runtime = runtime();
    runtime
        .with_context(|ctx| {
            let throwing: Function = ctx.eval("() => { throw new Error('job sentinel'); }")?;
            let succeeding: Function = ctx.eval("() => { globalThis.jobFinished = true; }")?;
            throwing.defer(())?;
            succeeding.defer(())
        })
        .unwrap();
    let turn = runtime.pump_jobs();
    assert_eq!(turn.attempted_jobs, 2);
    assert!(!turn.has_pending_jobs);
    assert_eq!(turn.diagnostics.len(), 1);
    assert_eq!(turn.diagnostics[0].phase, "pending job");
    assert_eq!(turn.diagnostics[0].message, "job sentinel");
    assert_eq!(runtime.evaluate_script("jobFinished ? 'yes' : 'no'").unwrap(), "yes");
}

#[test]
fn throwing_jobs_consume_count_budget() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        max_jobs_per_pump: 2,
        job_timeout: Duration::from_secs(1),
        ..RuntimeLimits::default()
    })
    .unwrap();
    runtime
        .with_context(|ctx| {
            let throwing: Function = ctx.eval("() => { throw 'count sentinel'; }")?;
            for _ in 0..5 {
                throwing.defer(())?;
            }
            Ok(())
        })
        .unwrap();
    let first = runtime.pump_jobs();
    assert_eq!(first.attempted_jobs, 2);
    assert_eq!(first.diagnostics.len(), 2);
    assert!(first.has_pending_jobs && first.budget_exhausted);
    assert_eq!(runtime.pump_jobs().attempted_jobs, 2);
    let third = runtime.pump_jobs();
    assert_eq!(third.attempted_jobs, 1);
    assert!(!third.has_pending_jobs);
}

#[test]
fn exception_formatting_cannot_run_an_unbounded_getter() {
    let mut runtime = runtime();
    let error = runtime
        .evaluate_script("const evil = new Error(); Object.defineProperty(evil, 'message', { get() { while (true) {} } }); throw evil;")
        .unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Exception);
    assert_eq!(runtime.evaluate_script("'still usable'").unwrap(), "still usable");
}

#[test]
fn engine_memory_limit_is_effective_with_default_allocator() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 4 * 1024 * 1024,
        entry_timeout: Duration::from_secs(2),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let error = runtime
        .evaluate_script("const allocations = []; while (true) { allocations.push(new ArrayBuffer(64 * 1024)); }")
        .unwrap_err();
    assert_ne!(error.kind, DiagnosticKind::Interrupted, "allocator must fail before deadline: {error}");
    assert!(error.message.to_lowercase().contains("memory"), "{error}");
}

#[test]
fn invalid_unbounded_limits_are_rejected() {
    assert!(matches!(
        JsRuntime::new(RuntimeLimits {
            max_jobs_per_pump: 0,
            ..RuntimeLimits::default()
        }),
        Err(error) if error.kind == DiagnosticKind::InvalidLimits
    ));
}

#[test]
fn individual_jobs_report_failure_success_and_empty_without_extra_attempts() {
    let mut runtime = runtime();
    runtime
        .with_context(|ctx| {
            let throwing: Function = ctx.eval("() => { throw new Error('single job'); }")?;
            let succeeding: Function = ctx.eval("() => { globalThis.singleJobDone = true; }")?;
            throwing.defer(())?;
            succeeding.defer(())
        })
        .unwrap();
    assert!(runtime.is_job_pending());
    let error = runtime.execute_job(Duration::from_secs(1)).unwrap_err();
    assert_eq!(error.phase, "pending job");
    assert_eq!(error.message, "single job");
    assert!(runtime.is_job_pending());
    assert!(runtime.execute_job(Duration::from_secs(1)).unwrap());
    assert!(!runtime.is_job_pending());
    assert!(!runtime.execute_job(Duration::from_secs(1)).unwrap());
    assert_eq!(runtime.evaluate_script("String(singleJobDone)").unwrap(), "true");
}

#[test]
fn individual_job_interrupts_at_remaining_budget_or_entry_deadline() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(2),
        ..RuntimeLimits::default()
    })
    .unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<Function, _>("() => { while (true) {} }")?.defer(())?;
            ctx.eval::<Function, _>("() => {}")?.defer(())
        })
        .unwrap();
    let start = Instant::now();
    assert_eq!(runtime.execute_job(Duration::from_millis(5)).unwrap_err().kind, DiagnosticKind::Interrupted);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(runtime.is_job_pending());
    assert!(runtime.execute_job(Duration::from_millis(5)).unwrap());

    let mut short_entry = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_millis(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    defer_js(&mut short_entry, "() => { while (true) {} }");
    let start = Instant::now();
    assert_eq!(short_entry.execute_job(Duration::from_secs(2)).unwrap_err().kind, DiagnosticKind::Interrupted);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn cleanup_interrupts_under_its_own_deadline_and_owner_remains_usable() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(2),
        cleanup_timeout: Duration::from_millis(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let start = Instant::now();
    let error = runtime.with_cleanup_context(|ctx| ctx.eval::<(), _>("while (true) {}")).unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Interrupted);
    assert_eq!(error.phase, "cleanup");
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(runtime.evaluate_script("'after cleanup'").unwrap(), "after cleanup");
}

#[test]
fn rejection_later_handling_keeps_identity_and_original_source_diagnostic() {
    let mut runtime = runtime();
    runtime
        .evaluate_script(
            "function rejectAtSource() { globalThis.reason = new Error('rejection source'); globalThis.rejected = Promise.reject(reason); }
             rejectAtSource(); 'queued'",
        )
        .unwrap();
    let first = runtime.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(first.dropped_rejections, 0);
    assert_eq!(first.updates.len(), 1);
    let first = &first.updates[0];
    assert!(!first.handled);
    assert_eq!(first.diagnostic.phase, "promise rejection");
    assert_eq!(first.diagnostic.message, "rejection source");
    assert!(first.diagnostic.stack.as_deref().unwrap().contains("rejectAtSource"));
    assert!(runtime.drain_rejections(RejectionPolicy::Log).unwrap().updates.is_empty());

    runtime
        .evaluate_script(
            "Object.defineProperty(reason, 'message', { get() { throw new Error('must not reformat'); } });
             rejected.catch(() => {}); 'handled'",
        )
        .unwrap();
    let handled = runtime.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(handled.updates.len(), 1);
    assert!(handled.updates[0].handled);
    assert_eq!(handled.updates[0].id, first.id);
    assert_eq!(handled.updates[0].diagnostic, first.diagnostic);
    drop(runtime);
    assert_eq!(handled.updates[0].diagnostic.message, "rejection source");
}

#[test]
fn same_batch_caught_rejection_cancels_before_formatting_or_eviction() {
    for policy in [RejectionPolicy::Log, RejectionPolicy::Strict] {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            max_tracked_rejections: 1,
            ..RuntimeLimits::default()
        })
        .unwrap();
        runtime
            .evaluate_script(
                "globalThis.getterRuns = 0;
                 for (let i = 0; i < 6; i++) {
                     const reason = new Error('transient');
                     Object.defineProperty(reason, 'message', { get() { getterRuns++; return 'formatted'; } });
                     Promise.reject(reason).catch(() => {});
                 } 'ok'",
            )
            .unwrap();
        let report = runtime.drain_rejections(policy).unwrap();
        assert!(report.updates.is_empty());
        assert_eq!(report.dropped_rejections, 0);
        assert_eq!(runtime.evaluate_script("String(getterRuns)").unwrap(), "0");
    }
}

#[test]
fn rejection_formatting_quiesces_nested_rejections_and_bounds_hostile_getters() {
    let mut rt = runtime();
    rt.evaluate_script(
        "const outer = new Error();
         Object.defineProperty(outer, 'message', { get() { Promise.reject('nested').catch(() => {}); return 'outer rejection'; } });
         Promise.reject(outer); 'queued'",
    )
    .unwrap();
    let drain = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(drain.updates.len(), 1);
    assert!(!drain.updates[0].handled);
    assert_eq!(drain.updates[0].diagnostic.message, "outer rejection");
    assert!(rt.drain_rejections(RejectionPolicy::Log).unwrap().updates.is_empty());

    let mut bounded = JsRuntime::new(RuntimeLimits {
        max_diagnostic_bytes: 24,
        diagnostic_timeout: Duration::from_millis(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    bounded
        .evaluate_script(
            "const evil = new Error();
             Object.defineProperty(evil, 'message', { get() { while (true) {} } });
             Promise.reject(evil); Promise.reject('é'.repeat(1000)); 'queued'",
        )
        .unwrap();
    let start = Instant::now();
    let report = bounded.drain_rejections(RejectionPolicy::Log).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(report.updates.len(), 2);
    for update in report.updates {
        assert!(update.diagnostic.message.len() <= 24);
        assert!(update.diagnostic.stack.as_ref().is_none_or(|s| s.len() <= 24));
    }
    assert_eq!(bounded.evaluate_script("'usable'").unwrap(), "usable");
}

#[test]
fn rejection_capacity_reports_eviction_and_drop_releases_undrained_roots() {
    for drain in [true, false] {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            max_tracked_rejections: 2,
            ..RuntimeLimits::default()
        })
        .unwrap();
        runtime
            .evaluate_script("for (let i = 0; i < 8; i++) Promise.reject(new Error('rejected ' + i)); 'queued'")
            .unwrap();
        if drain {
            let report = runtime.drain_rejections(RejectionPolicy::Log).unwrap();
            assert_eq!(report.dropped_rejections, 6);
            assert_eq!(report.updates.len(), 2);
            assert_eq!(report.updates[0].diagnostic.message, "rejected 6");
            assert_eq!(report.updates[1].diagnostic.message, "rejected 7");
            assert_eq!(runtime.drain_rejections(RejectionPolicy::Log).unwrap().dropped_rejections, 0);
        }
        drop(runtime);
    }
}

#[test]
fn strict_rejections_fail_on_earliest_unhandled_eviction_or_non_quiescing_getters() {
    let mut rt = runtime();
    rt.evaluate_script("Promise.reject(new Error('earliest')); Promise.reject(new Error('second')); 'queued'")
        .unwrap();
    assert_eq!(rt.drain_rejections(RejectionPolicy::Strict).unwrap_err().message, "earliest");

    let mut non_quiescing = JsRuntime::new(RuntimeLimits {
        max_tracked_rejections: 2,
        diagnostic_timeout: Duration::from_secs(1),
        ..RuntimeLimits::default()
    })
    .unwrap();
    non_quiescing
        .evaluate_script(
            "globalThis.chain = function next() {
                 const err = new Error('step');
                 Object.defineProperty(err, 'message', { get() { Promise.reject(next()); return 'step'; } });
                 return err;
             };
             Promise.reject(chain()); 'armed'",
        )
        .unwrap();
    let err = non_quiescing.drain_rejections(RejectionPolicy::Log).unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::BudgetExceeded);
    assert_eq!(err.phase, "promise rejection");
    assert_eq!(err.message, "rejection diagnostics did not quiesce");

    let mut evicted = JsRuntime::new(RuntimeLimits {
        max_tracked_rejections: 1,
        ..RuntimeLimits::default()
    })
    .unwrap();
    evicted.evaluate_script("Promise.reject(new Error('a')); Promise.reject(new Error('b')); 'overflow'").unwrap();
    let err = evicted.drain_rejections(RejectionPolicy::Strict).unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::BudgetExceeded);
    assert_eq!(err.message, "rejection tracking limit exceeded");
}

#[test]
fn js_turn_forwards_turn_scoped_entries() {
    let mut runtime = runtime();
    runtime.load_module("turn.mjs", "export function ping() { return 'pong'; }").unwrap();
    let mut turn = runtime.turn();
    assert_eq!(turn.evaluate_script("'script'").unwrap(), "script");
    assert_eq!(
        turn.with_module(|_ctx, m| m.get::<_, Function>("ping")?.call::<_, String>(())).unwrap(),
        "pong"
    );
    turn.with_context(|ctx| ctx.eval::<Function, _>("() => { globalThis.ran = true; }")?.defer(()))
        .unwrap();
    assert!(turn.execute_job(Duration::from_millis(50)).unwrap());
    turn.with_cleanup_context(|ctx| ctx.eval::<(), _>("if (!ran) throw Error('missing')")).unwrap();
}

#[test]
fn throwing_job_and_cleanup_do_not_extend_deadlines_to_format_accessors() {
    for cleanup in [false, true] {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            entry_timeout: Duration::from_secs(2),
            cleanup_timeout: Duration::from_millis(5),
            diagnostic_timeout: Duration::from_secs(1),
            ..RuntimeLimits::default()
        })
        .unwrap();
        runtime
            .evaluate_script("globalThis.evil = new Error(); Object.defineProperty(evil, 'message', { get() { while (true) {} } }); 'ready'")
            .unwrap();
        if !cleanup {
            defer_js(&mut runtime, "() => { throw evil; }");
        }
        let start = Instant::now();
        let error = if cleanup {
            runtime.with_cleanup_context(|ctx| ctx.eval::<(), _>("throw evil")).unwrap_err()
        } else {
            runtime.execute_job(Duration::from_millis(5)).unwrap_err()
        };
        assert_eq!(error.kind, DiagnosticKind::Exception);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(runtime.evaluate_script("'usable'").unwrap(), "usable");
    }
}

#[test]
fn self_replenishing_microtask_chain_yields_and_can_be_cancelled_by_next_entry() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        max_jobs_per_pump: 8,
        job_timeout: Duration::from_secs(1),
        ..RuntimeLimits::default()
    })
    .unwrap();
    runtime
        .evaluate_script("globalThis.running = true; globalThis.turns = 0; function again() { ++turns; if (running) queueMicrotask(again); } queueMicrotask(again); 'armed'")
        .unwrap();
    let pump = runtime.pump_jobs();
    assert_eq!(pump.attempted_jobs, 8);
    assert!(pump.has_pending_jobs && pump.budget_exhausted);
    assert!(pump.diagnostics.is_empty());
    assert_eq!(runtime.evaluate_script("running = false; String(turns)").unwrap(), "8");
    let pump = runtime.pump_jobs();
    assert_eq!(pump.attempted_jobs, 1);
    assert!(!pump.has_pending_jobs);
}

#[test]
fn owner_deadline_clamps_entries_jobs_and_cleanup_and_can_be_renewed() {
    let mut runtime = runtime();
    defer_js(&mut runtime, "() => { globalThis.jobRan = true; }");
    let deadline = Rc::new(Cell::new(Instant::now() - Duration::from_millis(1)));
    runtime.set_enclosing_deadline(deadline.clone());
    assert_eq!(runtime.evaluate_script("globalThis.scriptRan = true; 'ran'").unwrap_err().kind, DiagnosticKind::BudgetExceeded);
    assert_eq!(runtime.execute_job(Duration::from_secs(1)).unwrap_err().kind, DiagnosticKind::BudgetExceeded);
    assert!(runtime.is_job_pending(), "expired deadline must not consume queued job");
    let cleanup_err = runtime.with_cleanup_context(|ctx| ctx.eval::<(), _>("globalThis.cleanupRan = true")).unwrap_err();
    assert_eq!((cleanup_err.phase, cleanup_err.kind), ("cleanup", DiagnosticKind::BudgetExceeded));
    deadline.set(Instant::now() + Duration::from_secs(1));
    assert_eq!(runtime.evaluate_script("String(globalThis.scriptRan) + '/' + String(globalThis.cleanupRan)").unwrap(), "undefined/undefined");
    assert!(runtime.execute_job(Duration::from_secs(1)).unwrap());
    assert_eq!(runtime.evaluate_script("String(jobRan)").unwrap(), "true");
}

#[test]
fn owner_deadline_interrupts_running_script_job_cleanup_and_module() {
    for phase in ["script", "job", "cleanup", "module"] {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            entry_timeout: Duration::from_secs(2),
            cleanup_timeout: Duration::from_secs(2),
            job_timeout: Duration::from_secs(2),
            ..RuntimeLimits::default()
        })
        .unwrap();
        if phase == "job" {
            defer_js(&mut runtime, "() => { while (true) {} }");
        }
        let deadline = Rc::new(Cell::new(Instant::now() + Duration::from_millis(5)));
        runtime.set_enclosing_deadline(deadline.clone());
        let start = Instant::now();
        let error = match phase {
            "script" => runtime.evaluate_script("while (true) {}").unwrap_err(),
            "job" => runtime.execute_job(Duration::from_secs(2)).unwrap_err(),
            "cleanup" => runtime.with_cleanup_context(|ctx| ctx.eval::<(), _>("while (true) {}")).unwrap_err(),
            _ => runtime.load_module("deadline.mjs", "while (true) {}").unwrap_err(),
        };
        assert!(matches!(error.kind, DiagnosticKind::Interrupted | DiagnosticKind::BudgetExceeded), "{phase}: {error}");
        if phase == "script" && error.kind == DiagnosticKind::Interrupted {
            assert!(error.message.contains("interrupted") && error.message.contains("timeout"), "{error}");
        }
        assert!(start.elapsed() < Duration::from_millis(500), "{phase} exceeded enclosing deadline");
        deadline.set(Instant::now() + Duration::from_secs(1));
        assert_eq!(runtime.evaluate_script("'renewed'").unwrap(), "renewed");
    }
}

#[test]
fn rejection_accessors_cannot_extend_an_expired_owner_deadline() {
    let mut runtime = runtime();
    runtime
        .evaluate_script("globalThis.readMessage = false; const reason = new Error(); Object.defineProperty(reason, 'message', { get() { readMessage = true; while (true) {} } }); Promise.reject(reason); 'queued'")
        .unwrap();
    let deadline = Rc::new(Cell::new(Instant::now() - Duration::from_millis(1)));
    runtime.set_enclosing_deadline(deadline.clone());
    assert_eq!(runtime.drain_rejections(RejectionPolicy::Log).unwrap().updates.len(), 1);
    deadline.set(Instant::now() + Duration::from_secs(1));
    assert_eq!(runtime.evaluate_script("String(readMessage)").unwrap(), "false");
}

#[inline(never)]
fn at_deep_rust_stack<R>(depth: usize, f: impl FnOnce() -> R) -> R {
    let mut frame = std::hint::black_box([0u8; 8192]);
    std::hint::black_box(frame.as_mut_ptr());
    if depth == 0 {
        f()
    } else {
        let result = at_deep_rust_stack(depth - 1, f);
        std::hint::black_box(frame[0]);
        result
    }
}

#[test]
fn stack_limit_measures_from_entry_not_creation_depth_and_still_bounds_js_recursion() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(2),
        cleanup_timeout: Duration::from_secs(2),
        job_timeout: Duration::from_secs(2),
        stack_limit_bytes: 256 * 1024,
        ..RuntimeLimits::default()
    })
    .unwrap();
    // 40 * 8 KiB = 320 KiB > 256 KiB stack_limit_bytes relative to creation depth.
    at_deep_rust_stack(40, || {
        assert_eq!(runtime.evaluate_script("'ok'").unwrap(), "ok");
        defer_js(&mut runtime, "() => { Promise.reject(new Error('deep')); }");
        assert!(runtime.execute_job(Duration::from_secs(1)).unwrap());
        assert_eq!(runtime.drain_rejections(RejectionPolicy::Log).unwrap().updates.len(), 1);
        runtime.with_cleanup_context(|ctx| ctx.eval::<(), _>("'cleaned'")).unwrap();

        let err = runtime.evaluate_script("(function f() { return 1 + f(); })()").unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Exception);
        assert!(err.message.to_lowercase().contains("stack"), "expected JS stack overflow, got: {err}");
    });
}

#[test]
fn runtime_reports_heap_usage_stack_limit_and_max_entry_duration() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        stack_limit_bytes: 192 * 1024,
        ..RuntimeLimits::default()
    })
    .unwrap();
    assert_eq!(runtime.stack_limit_bytes(), 192 * 1024);
    assert_eq!(runtime.max_entry_duration(), Duration::ZERO);
    assert_eq!(runtime.evaluate_script("String(Array.from({ length: 128 }, (_, i) => ({ i })).length)").unwrap(), "128");
    assert!(runtime.memory_usage_bytes() > 0);
    assert!(runtime.max_entry_duration() > Duration::ZERO);
    defer_js(&mut runtime, "() => 42");
    assert!(runtime.execute_job(Duration::from_millis(50)).unwrap());
    assert!(runtime.max_entry_duration() > Duration::ZERO);
}

#[test]
fn tracked_heap_keeps_a_job_peak_without_sampling_empty_queue_checks() {
    const ALLOCATION: u64 = 4 * 1024 * 1024;
    let mut runtime = runtime();
    runtime.evaluate_script("globalThis.before = new Uint8Array(8 * 1024 * 1024); 'ready'").unwrap();
    runtime.set_track_peak_memory(true);
    let budget = Duration::from_millis(100);
    assert!(!runtime.execute_job(budget).unwrap());
    assert_eq!(runtime.peak_memory_usage_bytes(), 0);

    runtime
        .evaluate_script(
            "before = null;
             queueMicrotask(() => {
                 globalThis.retained = new Uint8Array(4 * 1024 * 1024);
                 queueMicrotask(() => { retained = null; });
             }); 'scheduled'",
        )
        .unwrap();
    assert!(runtime.peak_memory_usage_bytes() < ALLOCATION);
    assert!(runtime.execute_job(budget).unwrap());
    assert!(runtime.execute_job(budget).unwrap());
    assert!(runtime.memory_usage_bytes() < ALLOCATION);
    assert!(runtime.peak_memory_usage_bytes() >= ALLOCATION);
}

#[test]
fn interrupted_entries_modules_and_jobs_surface_timeout_message_stack_and_recover() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_millis(5),
        job_timeout: Duration::from_millis(5),
        bootstrap_timeout: Duration::from_secs(1),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let script_err = runtime.evaluate_script("function spinScript() { while (true) {} } spinScript();").unwrap_err();
    assert_eq!(script_err.kind, DiagnosticKind::Interrupted);
    assert!(script_err.message.contains("interrupted") && script_err.message.contains("timeout"), "{script_err}");
    assert!(script_err.stack.as_deref().is_some_and(|s| s.contains("spinScript")), "{script_err:?}");
    assert_eq!(runtime.evaluate_script("'after interrupt'").unwrap(), "after interrupt");

    let mod_err = runtime.load_module("infinite.mjs", "while (true) {}").unwrap_err();
    assert_eq!((mod_err.kind, mod_err.phase), (DiagnosticKind::Interrupted, "module evaluation"));

    let mut job_runtime = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(1),
        job_timeout: Duration::from_millis(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    defer_js(&mut job_runtime, "function spinJob() { while (true) {} } spinJob");
    let pump = job_runtime.pump_jobs();
    assert_eq!(pump.attempted_jobs, 1);
    assert_eq!(pump.diagnostics.len(), 1);
    let job_err = &pump.diagnostics[0];
    assert_eq!(job_err.kind, DiagnosticKind::Interrupted);
    assert!(job_err.message.contains("interrupted") && job_err.message.contains("timeout"), "{job_err}");
    assert!(job_err.stack.as_deref().is_some_and(|s| s.contains("spinJob")), "{job_err:?}");
}

#[test]
fn high_water_cyclic_garbage_is_collected_before_reaching_memory_limit() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 8 * 1024 * 1024,
        entry_timeout: Duration::from_secs(2),
        ..RuntimeLimits::default()
    })
    .unwrap();
    runtime
        .evaluate_script(
            "globalThis.pinned = new Uint8Array(5600 * 1024); globalThis.pinned.fill(1);
             for (let i = 0; i < 4096; i++) { const a = {}; const b = { a }; a.b = b; } 'pinned'",
        )
        .expect("pin live baseline above two-thirds of heap limit");

    for turn in 0..8 {
        let out = runtime
            .evaluate_script(
                "for (let i = 0; i < 96; i++) { const a = { buf: new Uint8Array(16 * 1024) }; const b = { peer: a }; a.peer = b; } 'ok'",
            )
            .unwrap_or_else(|err| panic!("turn {turn} prematurely failed with OOM: {err}"));
        assert_eq!(out, "ok");
    }
}

#[test]
fn host_bulk_allocations_reclaim_same_turn_cyclic_garbage_before_failing() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 8 * 1024 * 1024,
        entry_timeout: Duration::from_secs(2),
        ..RuntimeLimits::standard()
    })
    .unwrap();
    assert_eq!(runtime.memory_limit_bytes(), 8 * 1024 * 1024);

    let churn = "for (let i = 0; i < 80; i++) { const a = { buf: new Uint8Array(64 * 1024) }; const b = { peer: a }; a.peer = b; }";
    let summary = runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(churn)?;
            let bytes = js_runtime::alloc_bytes(&ctx, &vec![0xAB; 4 * 1024 * 1024])?;
            let len = bytes.len();
            drop(bytes);

            ctx.eval::<(), _>(churn)?;
            let js_str = js_runtime::alloc_string(&ctx, &"x".repeat(4 * 1024 * 1024))?;
            let str_len = js_str.to_string()?.len();
            drop(js_str);

            let parsed = js_runtime::parse_json_bytes(&ctx, br#"{"ok":true,"count":42}"#)?;
            let count: i32 = parsed.into_object().expect("json object").get("count")?;
            assert!(js_runtime::parse_json_bytes(&ctx, b"{\"bad\":\"\0\"}").is_err());
            if ctx.has_exception() {
                let exc = ctx.catch().into_exception().expect("SyntaxError exception");
                assert_eq!(exc.as_object().get::<_, String>("name")?, "SyntaxError");
            }
            Ok(format!("{len}:{str_len}:{count}"))
        })
        .expect("bulk host allocations must run GC retry before failing");
    assert_eq!(summary, format!("{}:{}:42", 4 * 1024 * 1024, 4 * 1024 * 1024));
}

#[test]
fn gc_threshold_stays_stable_above_live_occupancy_across_non_gc_turns() {
    let limit = 8 * 1024 * 1024;
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: limit,
        entry_timeout: Duration::from_millis(500),
        bootstrap_timeout: Duration::from_secs(1),
        ..RuntimeLimits::default()
    })
    .expect("create runtime");

    runtime
        .load_module(
            "high-occupancy.js",
            "export const retained = new Uint8Array(Math.floor(7.1 * 1024 * 1024));
             for (let i = 0; i < 16; i++) { const tmp = new Uint8Array(64 * 1024); tmp[0] = i; }
             export function tinyTurn(n) { return retained.byteLength + n; }",
        )
        .expect("load high-occupancy module");

    let live = runtime.memory_usage_bytes() as usize;
    let clamped = runtime.gc_threshold_bytes();
    assert!(live > (limit / 20) * 17, "live occupancy ({live}) should exceed 85%");
    assert!(clamped > live && clamped < limit, "clamped ({clamped}) must sit between live ({live}) and limit ({limit})");

    for step in 0..5 {
        runtime
            .with_module(|_ctx, m| {
                let _: i32 = m.get::<_, Function<'_>>("tinyTurn")?.call((step,))?;
                Ok(())
            })
            .expect("tinyTurn succeeds");
        assert_eq!(runtime.gc_threshold_bytes(), clamped);
    }
}
