use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind, panic_any},
    rc::Rc,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use js_runtime::{
    Brand, DiagnosticKind, InterruptReason, JsRuntime, MAX_MEMORY_LIMIT_BYTES,
    MAX_STACK_LIMIT_BYTES, MIN_MEMORY_LIMIT_BYTES, MIN_STACK_LIMIT_BYTES, MemoryFailure,
    PendingException, RejectionPolicy, RuntimeLimits, STANDARD_MEMORY_LIMIT_BYTES,
    VerifiedModulePayload, VerifiedModuleProvider,
    helpers::{alloc_string, get_prop, set_method, set_prop},
    js::{self, Function, Global, Local},
    new_branded, new_closure, read_brand, register_teardown_hook, set_tracked_slot,
};

use super::eval;

const ENTRY: Duration = Duration::from_secs(1);
const SHORT: Duration = Duration::from_millis(25);

pub(super) fn runtime() -> JsRuntime {
    JsRuntime::new(RuntimeLimits::default()).unwrap()
}

#[test]
fn guest_dynamic_code_requires_opt_in_but_host_scripts_do_not() {
    let expressions = [
        ("eval('1+1')", "2"),
        ("(0, eval)('1+1')", "2"),
        ("new Function('return 1')()", "1"),
        ("Function('return 1')()", "1"),
        ("(() => {}).constructor('return 1')()", "1"),
        ("typeof (async () => {}).constructor('return 1')", "function"),
        ("typeof (function*() {}).constructor('return 1')", "function"),
        ("typeof (async function*() {}).constructor('return 1')", "function"),
    ];
    for limits in [RuntimeLimits::default(), RuntimeLimits::extended()] {
        let mut rt = JsRuntime::new(limits).unwrap();
        rt.with_context(|s| s.eval("globalThis.answer = 42", "<host>").map(drop))
            .unwrap();
        assert_eq!(rt.evaluate_script("String(answer)").unwrap(), "42");
        for (expr, _) in expressions {
            let probe = format!("try {{ {expr}; 'allowed' }} catch (e) {{ e.name }}");
            assert_eq!(rt.evaluate_script(&probe).unwrap(), "TypeError", "{expr}");
        }
    }

    let mut rt = JsRuntime::new(RuntimeLimits {
        allow_eval: true,
        ..RuntimeLimits::default()
    })
    .unwrap();
    for (expr, expected) in expressions {
        assert_eq!(rt.evaluate_script(&format!("String({expr})")).unwrap(), expected, "{expr}");
    }
}

#[test]
fn atomics_wait_async_remains_unavailable() {
    let mut rt = runtime();
    assert_eq!(
        rt.evaluate_script("String(Atomics.waitAsync === undefined)")
            .unwrap(),
        "true"
    );
}

#[test]
fn intl_reentrant_locale_and_option_reads_survive_moving_gc() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(10),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let result = rt
        .evaluate_script(
            r#"
            function churn(value) {
                const keep = [];
                for (let i = 0; i < 32; i++) keep.push({i, pair: [i, i + 1]});
                return value;
            }
            const locales = new Proxy({
                get length() { return churn({valueOf() { return churn(2); }}); },
                get 0() { return churn({toString() { return churn('en-us'); }}); },
                get 1() { return churn('fr-fr'); }
            }, {
                has(t, k) { return churn(k in t); },
                get(t, k) { return churn(t[k]); }
            });
            const money = new Proxy({
                get style() { return churn({toString() { return churn('currency'); }}); },
                get currency() { return churn('USD'); },
                get useGrouping() { return churn(false); },
                get minimumFractionDigits() { return {valueOf() { return churn(3); }}; },
                maximumFractionDigits: 3
            }, {get(t, k) { return churn(t[k]); }});
            const dates = {
                get dateStyle() { return churn('long'); },
                get timeStyle() { return churn('short'); },
                get timeZone() { return churn('UTC'); }
            };
            const tags = Intl.getCanonicalLocales(locales);
            const nf = new Intl.NumberFormat(locales, money);
            const dtf = new Intl.DateTimeFormat(locales, dates);
            const n = nf.resolvedOptions(), d = dtf.resolvedOptions();
            const amount = nf.format({valueOf() { return churn(1234); }});
            const date = dtf.format({[Symbol.toPrimitive]() { return churn(0); }});
            [tags.join(','), n.locale, n.style, n.currency, n.useGrouping,
             n.minimumFractionDigits, n.maximumFractionDigits, d.locale, d.dateStyle,
             d.timeStyle, d.timeZone, amount === (1234).toLocaleString(locales, money),
             date === new Date(0).toLocaleString(locales, dates)].join('|')
            "#,
        )
        .unwrap();
    assert_eq!(
        result,
        "en-US,fr-FR|en-US|currency|USD|false|3|3|en-US|long|short|UTC|true|true"
    );
}

#[test]
fn intl_abrupt_completion_preserves_identity_and_stops_reads() {
    let mut rt = runtime();
    let result = rt
        .evaluate_script(
            r#"
            const marker = {};
            let later = 0;
            function fail() { throw marker; }
            function expectThrow(f, expected) {
                try { f(); } catch (e) {
                    if (expected === marker ? e === marker : e instanceof expected) return;
                    throw e;
                }
                throw new Error('missing Intl exception');
            }
            const numbers = [(l,o) => new Intl.NumberFormat(l,o), (l,o) => (1).toLocaleString(l,o)];
            const dates = [(l,o) => new Intl.DateTimeFormat(l,o), (l,o) => new Date(0).toLocaleString(l,o)];
            const array = ['en', 'fr'];
            Object.defineProperty(array, '0', {get: fail});
            Object.defineProperty(array, '1', {get() { later++; }});
            for (const f of [...numbers, ...dates, l => Intl.getCanonicalLocales(l)]) {
                const opts = {get style() { later++; }, get dateStyle() { later++; }};
                expectThrow(() => f({get length() { fail(); }}, opts), marker);
                expectThrow(() => f({length: {valueOf: fail}}, opts), marker);
                expectThrow(() => f(array, opts), marker);
                expectThrow(() => f(new Proxy(['en'], {has: fail}), opts), marker);
                expectThrow(() => f([{toString: fail}], opts), marker);
                expectThrow(() => f([Symbol()], opts), TypeError);
                expectThrow(() => f({length: 1_000_000_000, get 0() { later++; }}, opts), RangeError);
            }
            for (const f of numbers) {
                expectThrow(() => f('en', {get style() { fail(); }, get currency() { later++; }}), marker);
                expectThrow(() => f('en', {style: {[Symbol.toPrimitive]: fail}}), marker);
                expectThrow(() => f('en', {get useGrouping() { fail(); }}), marker);
                expectThrow(() => f('en', {minimumFractionDigits: {valueOf: fail},
                                            get maximumFractionDigits() { later++; }}), marker);
                expectThrow(() => f('en', {style: Symbol()}), TypeError);
            }
            for (const f of dates) {
                expectThrow(() => f('en', {get dateStyle() { fail(); }, get timeZone() { later++; }}), marker);
                expectThrow(() => f('en', {timeZone: {toString: fail}}), marker);
            }
            for (const fmt of [new Intl.NumberFormat(), new Intl.DateTimeFormat()]) {
                expectThrow(() => fmt.format({valueOf: fail}), marker);
                expectThrow(() => fmt.format(Symbol()), TypeError);
            }
            const sparse = new Array(3);
            const proto = Object.create(Array.prototype);
            Object.defineProperty(proto, '1', {get() { return 'de-de'; }});
            Object.setPrototypeOf(sparse, proto);
            const inherited = Intl.getCanonicalLocales(sparse).join(',');
            Object.defineProperty(proto, '2', {get: fail});
            expectThrow(() => Intl.getCanonicalLocales(sparse), marker);
            inherited + ':' + later
            "#,
        )
        .unwrap();
    assert_eq!(result, "de-DE:0");
}

#[test]
fn callback_pressure_reclaims_collected_ids_behind_live_callbacks() {
    let mut rt = JsRuntime::new(RuntimeLimits::extended()).unwrap();
    let initial = rt.callback_metrics();
    assert_eq!(initial.limit, 32_768);
    // Incremental sweeps encounter the rooted prefix before the dead suffix.
    let retained = rt
        .with_context(|s| {
            let mut retained = Vec::with_capacity(10_000);
            for i in initial.active..initial.limit {
                let f = new_closure(s, |_, _, _| {})?;
                if i < initial.active + 10_000 {
                    retained.push(Global::new(s, f));
                }
            }
            Ok(retained)
        })
        .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    rt.with_context(|s| {
        for _ in 0..3_000 {
            new_closure(s, |_, _, _| {})?;
        }
        Ok(())
    })
    .unwrap();
    let metrics = rt.callback_metrics();
    assert_eq!(metrics.active, initial.active + retained.len() + 3_000);
    assert_eq!(metrics.allocated, initial.limit);
    assert_eq!(metrics.high_water, initial.limit);
    assert_eq!(metrics.free, metrics.allocated - metrics.active);
}

#[test]
fn script_calls_native_function_and_preserves_exceptions() {
    let mut runtime = runtime();
    let text = Rc::new(RefCell::new(String::new()));
    let target = Rc::clone(&text);
    runtime
        .with_context(|s| {
            let f = new_closure(s, move |s, args, _| {
                let value = args.get(0).to_rust_string_lossy(s);
                *target.borrow_mut() = value;
            })?;
            let global = s.global();
            set_method(s, global, "setNativeText", f)
        })
        .unwrap();
    assert_eq!(
        runtime
            .evaluate_script("setNativeText('native text'); 'updated'")
            .unwrap(),
        "updated"
    );
    assert_eq!(&*text.borrow(), "native text");
    let stack = runtime
        .evaluate_script(
            "function broken() { return new Error('script sentinel'); } globalThis.failure = broken(); failure.stack;",
        )
        .unwrap();
    let error = runtime.evaluate_script("throw failure;").unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Exception);
    assert_eq!(error.message, "script sentinel");
    assert!(stack.lines().any(|line| line.starts_with("    at broken ")));
    assert_eq!(error.stack.as_deref(), Some(stack.as_str()));
    assert_eq!(
        runtime
            .evaluate_script("throw 'thrown string sentinel'")
            .unwrap_err()
            .message,
        "thrown string sentinel"
    );
    assert_eq!(runtime.evaluate_script("'recovered'").unwrap(), "recovered");
    drop(runtime);
    assert_eq!(error.message, "script sentinel");
}

#[test]
fn script_lexicals_survive_legacy_global_collisions_and_collection() {
    let mut rt = runtime();
    rt.evaluate_script(
        "globalThis.counter = 'ordinary'; let counter = {value: 1}; const step = 2;
         function advance() { counter.value += step; } 'ready'",
    )
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    assert_eq!(
        rt.evaluate_script(
            "'use strict'; counter = {value: counter.value + 1}; advance();
             [counter.value, globalThis.counter, Object.hasOwn(globalThis, 'step')].join(':')",
        )
        .unwrap(),
        "4:ordinary:false"
    );
    let assignment = rt.evaluate_script("step = 9").unwrap_err();
    assert_eq!(assignment.kind, DiagnosticKind::Exception);
    assert!(assignment.message.contains("constant"));
    let redeclaration = rt
        .evaluate_script("globalThis.counter = 'must not run'; let counter;")
        .unwrap_err();
    assert_eq!(redeclaration.kind, DiagnosticKind::Exception);
    assert_eq!(
        rt.evaluate_script("globalThis.counter").unwrap(),
        "ordinary"
    );
    assert_eq!(
        rt.evaluate_script(
            "try { typeof later } catch (e) { globalThis.before = e.name; } let later; before"
        )
        .unwrap(),
        "ReferenceError"
    );
}

#[test]
fn alternating_isolates_can_be_dropped_fifo_or_in_a_hash_map() {
    let mut first = runtime();
    let mut second = runtime();
    first.evaluate_script("globalThis.value = 'first'").unwrap();
    second
        .evaluate_script("globalThis.value = 'second'")
        .unwrap();
    assert_eq!(first.evaluate_script("value").unwrap(), "first");
    drop(first);
    assert_eq!(second.evaluate_script("value").unwrap(), "second");
    let (third, fourth, fifth) = (runtime(), runtime(), runtime());
    drop(HashMap::from([
        (1, second),
        (2, third),
        (3, fourth),
        (4, fifth),
    ]));
    assert_eq!(runtime().evaluate_script("'alive'").unwrap(), "alive");
}

#[test]
fn independent_runtimes_construct_execute_and_drop_on_concurrent_owner_threads() {
    const OWNERS: usize = 6;
    let barrier = Barrier::new(OWNERS);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..OWNERS)
            .map(|owner| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    runtime()
                        .evaluate_script(&format!("String({owner} * 7)"))
                        .unwrap()
                })
            })
            .collect();
        for (owner, thread) in threads.into_iter().enumerate() {
            assert_eq!(thread.join().unwrap(), (owner * 7).to_string());
        }
    });
}

struct DropNote(&'static str, Rc<RefCell<Vec<&'static str>>>);

impl Drop for DropNote {
    fn drop(&mut self) {
        self.1.borrow_mut().push(self.0);
    }
}

#[test]
fn nested_callback_drops_wait_for_outer_exit_and_release_guards_after_teardown() {
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut outer = runtime();
    let mut inner = runtime();
    let mut another = runtime();
    for (runtime, hook, guard) in [
        (&mut inner, "inner hook", "inner guard"),
        (&mut another, "another hook", "another guard"),
    ] {
        let hook = DropNote(hook, Rc::clone(&events));
        runtime
            .with_context(|s| register_teardown_hook(s, move || drop(hook)))
            .unwrap();
        runtime.attach_lifetime_guard(DropNote(guard, Rc::clone(&events)));
    }
    let runtimes = RefCell::new(Some((inner, another)));
    let during = Rc::clone(&events);
    outer
        .with_context(|s| {
            let f = new_closure(s, move |_, _, _| {
                let (mut inner, another) = runtimes.borrow_mut().take().unwrap();
                assert_eq!(
                    inner.evaluate_script("'forbidden'").unwrap_err().message,
                    "nested JsRuntime entry on same thread is forbidden"
                );
                assert_eq!(inner.collect_memory_usage_bytes(), None);
                assert_eq!(
                    inner.pump_platform_tasks().unwrap_err().message,
                    "nested JsRuntime entry on same thread is forbidden"
                );
                assert_eq!(
                    inner.drain_rejections(RejectionPolicy::Strict).unwrap(),
                    Default::default()
                );
                drop(inner);
                drop(another);
                assert!(
                    during.borrow().is_empty(),
                    "teardown ran inside another isolate"
                );
                during.borrow_mut().push("callback");
            })?;
            let global = s.global();
            set_method(s, global, "retire", f)
        })
        .unwrap();
    assert_eq!(
        outer.evaluate_script("retire(); 'finished'").unwrap(),
        "finished"
    );
    assert_eq!(
        &*events.borrow(),
        &[
            "callback",
            "inner hook",
            "inner guard",
            "another hook",
            "another guard"
        ]
    );
}

#[test]
fn thread_local_runtime_runs_teardown_during_thread_exit() {
    struct Notify(&'static str, mpsc::Sender<&'static str>);
    impl Drop for Notify {
        fn drop(&mut self) {
            self.1.send(self.0).unwrap();
        }
    }

    thread_local! {
        static BEFORE: RefCell<Option<Notify>> = const { RefCell::new(None) };
        static RUNTIME: RefCell<Option<JsRuntime>> = const { RefCell::new(None) };
        static AFTER: RefCell<Option<Notify>> = const { RefCell::new(None) };
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        BEFORE.replace(Some(Notify("initialized first", tx.clone())));
        RUNTIME.with(|slot| {
            let mut rt = runtime();
            let mut child = runtime();
            let child_hook = Notify("deferred child teardown", tx.clone());
            child
                .with_context(|s| register_teardown_hook(s, move || drop(child_hook)))
                .unwrap();
            let hook = Notify("teardown", tx.clone());
            rt.with_context(|s| {
                register_teardown_hook(s, move || {
                    drop(child);
                    drop(hook);
                })
            })
            .unwrap();
            slot.replace(Some(rt));
        });
        AFTER.replace(Some(Notify("initialized last", tx)));
    })
    .join()
    .unwrap();
    assert_eq!(
        rx.into_iter().collect::<Vec<_>>(),
        [
            "initialized last",
            "teardown",
            "deferred child teardown",
            "initialized first"
        ]
    );
}

#[test]
fn native_callback_panic_cannot_unwind_through_ibex_and_teardown_continues_after_panic() {
    let mut runtime = runtime();
    let cleaned = Rc::new(Cell::new(false));
    runtime
        .with_context(|s| {
            let f = new_closure(s, |_, _, _| panic!("private callback detail"))?;
            let global = s.global();
            set_method(s, global, "fail", f)?;
            let root = Global::new(s, f);
            let cleaned = Rc::clone(&cleaned);
            register_teardown_hook(s, move || {
                drop(root);
                cleaned.set(true);
            })?;
            register_teardown_hook(s, || panic!("private teardown detail"))
        })
        .unwrap();
    let error = runtime
        .evaluate_script("try { fail() } catch (err) { globalThis.caught = err.message } 'done'")
        .unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Engine);
    assert_eq!(error.message, "internal native callback panic");
    assert_eq!(
        runtime.evaluate_script("caught").unwrap(),
        "internal native callback panic"
    );
    assert!(
        catch_unwind(AssertUnwindSafe(
            || runtime.with_context::<()>(|_| panic!("unwind host entry"))
        ))
        .is_err()
    );
    assert_eq!(
        runtime.evaluate_script("'after unwind'").unwrap(),
        "after unwind"
    );
    drop(runtime);
    assert!(cleaned.get());
}

struct PanickingPayload(u8);

impl Drop for PanickingPayload {
    fn drop(&mut self) {
        if self.0 > 0 {
            panic_any(Self(self.0 - 1));
        }
    }
}

#[test]
fn native_panic_during_diagnostic_formatting_faults_the_current_entry() {
    let mut rt = runtime();
    rt.with_context(|s| {
        let f = new_closure(s, |_, _, _| panic_any(PanickingPayload(2)))?;
        let global = s.global();
        set_method(s, global, "failNative", f)
    })
    .unwrap();
    let error =
        r#"Object.defineProperty(new Error("outer"), "message", {get() { failNative(); }})"#;
    let diag = rt.evaluate_script(&format!("throw {error}")).unwrap_err();
    assert_eq!(diag.kind, DiagnosticKind::Engine);
    assert_eq!(diag.message, "internal native callback panic");
    assert_eq!(rt.evaluate_script("'next entry'").unwrap(), "next entry");

    rt.evaluate_script(&format!("Promise.reject({error}); 'queued'"))
        .unwrap();
    assert_eq!(
        rt.drain_rejections(RejectionPolicy::Log).unwrap_err().kind,
        DiagnosticKind::Engine
    );
    assert_eq!(rt.evaluate_script("'next entry'").unwrap(), "next entry");

    rt.evaluate_script(&format!(
        "queueMicrotask(() => {{ throw {error}; }}); 'queued'"
    ))
    .unwrap();
    let report = rt.pump_jobs();
    assert!(
        report.ran_checkpoint,
        "formatting dirtied an already-run checkpoint"
    );
    assert_eq!(report.diagnostics[0].kind, DiagnosticKind::Engine);
    assert_eq!(rt.evaluate_script("'next entry'").unwrap(), "next entry");
}

#[test]
fn panicking_capture_drops_cannot_skip_slots_or_strand_retired_runtimes() {
    struct PanickingDrop(DropNote);

    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            panic!("drop {}", self.0.0);
        }
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let note = |name| DropNote(name, Rc::clone(&events));
    let mut retired = runtime();
    let mut next = runtime();
    next.with_context(|s| {
        let hook = note("next hook");
        register_teardown_hook(s, move || drop(hook))
    })
    .unwrap();
    retired
        .with_context(|s| {
            let global = s.global();
            let callback = PanickingDrop(note("callback capture"));
            let f = new_closure(s, move |_, _, _| {
                std::hint::black_box(&callback);
            })?;
            set_method(s, global, "callback", f)?;
            let brand = new_branded(s, Brand::Url, PanickingDrop(note("brand payload")))?;
            set_prop(s, global, "brand", brand.into())?;
            let hook = note("same isolate hook");
            register_teardown_hook(s, move || drop(hook))?;
            register_teardown_hook(s, || panic_any(PanickingPayload(2)))
        })
        .unwrap();
    retired.attach_lifetime_guard(PanickingDrop(note("lease")));
    let mut outer = runtime();
    outer
        .with_context(|_| {
            drop(retired);
            drop(next);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        &*events.borrow(),
        &[
            "same isolate hook",
            "callback capture",
            "brand payload",
            "lease",
            "next hook"
        ]
    );
    assert_eq!(runtime().evaluate_script("'fresh'").unwrap(), "fresh");
}

#[test]
fn weak_creation_reports_invalid_targets_and_heap_exhaustion() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES,
        ..RuntimeLimits::default()
    })
    .unwrap();
    let error = rt
        .with_context(|s| {
            let invalid = js::undefined(s);
            assert!(js::Weak::try_new(s, invalid).is_err());
            assert!(s.has_caught());
            s.reset();
            let object = js::Object::new(s)?;
            assert!(s.eval("Array(4 * 1024 * 1024).fill(1)", "oom.js").is_err());
            s.reset();
            assert!(js::Weak::try_new(s, object).is_err());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(
        error.memory_failure,
        Some(MemoryFailure::ManagedHeapExhausted)
    );
    assert!(error.is_oom() && error.is_fatal_oom());
}

#[test]
fn catch_locals_escape_and_nested_rethrows_survive_collection() {
    runtime()
        .with_context(|s| {
            let mut outer = s.catch_scope();
            let escaped = {
                let mut inner = outer.catch_scope();
                let value = alloc_string(&mut inner, "escaped exception")?.into();
                inner.child().throw_exception(value);
                inner.low_memory_notification();
                inner.child().rethrow();
                inner.exception().unwrap()
            };
            for _ in 0..1_000 {
                let mut catch = outer.catch_scope();
                assert!(!catch.has_caught());
                catch.throw_exception(escaped);
            }
            outer.low_memory_notification();
            assert_eq!(
                escaped.to_rust_string_lossy(&mut outer),
                "escaped exception"
            );
            assert!(outer.exception().unwrap().strict_equals(&outer, escaped));
            Ok(())
        })
        .unwrap();
}

#[test]
fn tracked_slots_and_superseded_pending_providers_drop_before_lifetime_leases() {
    struct ProviderRoot {
        _root: js::Weak<js::Object>,
        _note: DropNote,
    }
    impl VerifiedModuleProvider for ProviderRoot {
        fn resolve(&self, _: &str, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn load(&self, _: &str) -> Result<VerifiedModulePayload, String> {
            unreachable!()
        }
    }
    let events = Rc::new(RefCell::new(Vec::new()));
    let note = |name| DropNote(name, Rc::clone(&events));
    let mut rt = runtime();
    let (superseded, pending) = rt
        .with_context(|s| {
            let object = js::Object::new(s)?;
            let weak = js::Weak::try_new(s, object)?;
            set_tracked_slot(s, (weak, note("slot")))?;
            Ok((
                Rc::new(ProviderRoot {
                    _root: js::Weak::try_new(s, object)?,
                    _note: note("superseded"),
                }),
                Rc::new(ProviderRoot {
                    _root: js::Weak::try_new(s, object)?,
                    _note: note("pending"),
                }),
            ))
        })
        .unwrap();
    rt.set_module_provider(superseded);
    rt.set_module_provider(pending);
    rt.attach_lifetime_guard(note("lease"));
    assert!(events.borrow().is_empty());
    drop(rt);
    assert_eq!(
        &*events.borrow(),
        &["slot", "superseded", "pending", "lease"]
    );
}

#[test]
fn checkpoint_runs_one_fifo_and_preserves_all_ordinary_microtask_errors() {
    let mut runtime = runtime();
    assert!(!runtime.run_microtasks(ENTRY).unwrap());
    assert_eq!(
        runtime
            .evaluate_script("try { queueMicrotask(1) } catch (e) { e.name }")
            .unwrap(),
        "TypeError"
    );
    runtime
        .evaluate_script(
            r#"
        globalThis.order = [];
        queueMicrotask(() => { order.push('q1'); throw new Error('first job'); });
        Promise.resolve().then(() => order.push('p'));
        queueMicrotask(() => { order.push('q2'); throw 'second job' });
        queueMicrotask(() => order.push('q3'));
        'queued'
    "#,
        )
        .unwrap();
    assert!(runtime.checkpoint_due());
    let report = runtime.pump_jobs();
    assert!(report.ran_checkpoint);
    assert_eq!(
        report
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>(),
        ["first job", "second job"]
    );
    assert_eq!(
        runtime.evaluate_script("order.join(',')").unwrap(),
        "q1,p,q2,q3"
    );
    assert!(runtime.run_microtasks(ENTRY).unwrap());
    assert!(!runtime.run_microtasks(ENTRY).unwrap());
}

#[test]
fn runaway_promise_and_queue_microtask_chains_terminate_discard_and_recover() {
    for schedule in ["Promise.resolve().then(again)", "queueMicrotask(again)"] {
        let mut rt = runtime();
        rt.evaluate_script(&format!(
            "globalThis.count = 0; function again() {{ ++count; {schedule}; }} {schedule}; 'armed'"
        ))
        .unwrap();
        let error = rt.run_microtasks(SHORT).unwrap_err();
        assert_eq!(error.kind, DiagnosticKind::Interrupted);
        assert!(error.message.contains("timeout"));
        assert!(!rt.checkpoint_due());
        let count = rt.evaluate_script("String(count)").unwrap();
        assert_ne!(count, "0");
        rt.evaluate_script("queueMicrotask(() => { globalThis.fresh = true }); 'fresh'")
            .unwrap();
        assert!(rt.run_microtasks(ENTRY).unwrap());
        assert_eq!(
            rt.evaluate_script("String(fresh) + ':' + count").unwrap(),
            format!("true:{count}")
        );
    }
}

#[test]
fn exception_formatting_cannot_run_an_unbounded_getter_or_extend_cleanup() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        cleanup_timeout: SHORT,
        diagnostic_timeout: Duration::from_millis(50),
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script("globalThis.evil = new Error(); Object.defineProperty(evil, 'message', { get() { while (true) {} } }); 'ready'").unwrap();
    let start = Instant::now();
    assert_eq!(
        rt.evaluate_script("throw evil").unwrap_err().kind,
        DiagnosticKind::Exception
    );
    assert_eq!(
        rt.with_cleanup_context(|s| eval(s, "throw evil").map(|_| ()))
            .unwrap_err()
            .kind,
        DiagnosticKind::Exception
    );
    rt.evaluate_script("queueMicrotask(() => { throw evil }); 'queued'")
        .unwrap();
    assert_eq!(
        rt.run_microtasks(SHORT).unwrap_err().kind,
        DiagnosticKind::Exception
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        rt.evaluate_script("'still usable'").unwrap(),
        "still usable"
    );
}

#[test]
fn checkpoints_use_the_explicit_or_job_budget_not_the_entry_budget() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: SHORT,
        job_timeout: Duration::from_millis(500),
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.with_context(|s| {
        let callback = new_closure(s, |_, _, _| std::thread::sleep(SHORT * 4))?;
        let global = s.global();
        set_method(s, global, "slowNative", callback)
    })
    .unwrap();
    let queue = "queueMicrotask(() => { slowNative(); count++; }); 'queued'";
    rt.evaluate_script("globalThis.count = 0; 'ready'").unwrap();
    rt.evaluate_script(queue).unwrap();
    assert!(rt.run_microtasks(ENTRY).unwrap());
    rt.evaluate_script(queue).unwrap();
    let report = rt.pump_jobs();
    assert!(report.ran_checkpoint);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert_eq!(rt.evaluate_script("String(count)").unwrap(), "2");
    rt.evaluate_script(queue).unwrap();
    assert_eq!(
        rt.run_microtasks(SHORT).unwrap_err().kind,
        DiagnosticKind::Interrupted
    );
}

#[test]
fn expired_owner_deadline_preserves_checkpoint_and_clamps_all_entries() {
    let mut rt = runtime();
    rt.evaluate_script("queueMicrotask(() => { globalThis.jobRan = true }); 'queued'")
        .unwrap();
    let deadline = Rc::new(Cell::new(Instant::now() - Duration::from_millis(1)));
    rt.set_enclosing_deadline(Rc::clone(&deadline));
    assert_eq!(
        rt.evaluate_script("globalThis.scriptRan = true; 'ran'")
            .unwrap_err()
            .kind,
        DiagnosticKind::BudgetExceeded
    );
    let report = rt.pump_jobs();
    assert!(!report.ran_checkpoint);
    assert_eq!(report.diagnostics[0].kind, DiagnosticKind::BudgetExceeded);
    assert!(rt.checkpoint_due());
    assert_eq!(
        rt.with_cleanup_context(|s| eval(s, "globalThis.cleanupRan = true").map(|_| ()))
            .unwrap_err()
            .kind,
        DiagnosticKind::BudgetExceeded
    );
    deadline.set(Instant::now() + ENTRY);
    assert!(rt.run_microtasks(ENTRY).unwrap());
    assert_eq!(
        rt.evaluate_script("typeof scriptRan + '/' + typeof cleanupRan + '/' + jobRan")
            .unwrap(),
        "undefined/undefined/true"
    );
    deadline.set(Instant::now());
    rt.clear_enclosing_deadline();
    assert_eq!(rt.evaluate_script("'cleared'").unwrap(), "cleared");
}

#[test]
fn owner_deadline_interrupts_running_script_checkpoint_cleanup_and_module() {
    for phase in ["script", "checkpoint", "cleanup", "module"] {
        let mut rt = JsRuntime::new(RuntimeLimits {
            entry_timeout: ENTRY,
            cleanup_timeout: ENTRY,
            job_timeout: ENTRY,
            ..RuntimeLimits::default()
        })
        .unwrap();
        if phase == "checkpoint" {
            rt.evaluate_script("queueMicrotask(() => { while (true) {} }); 'queued'")
                .unwrap();
        }
        let deadline = Rc::new(Cell::new(Instant::now() + SHORT));
        rt.set_enclosing_deadline(Rc::clone(&deadline));
        let now = Instant::now();
        let error = match phase {
            "script" => rt.evaluate_script("while (true) {}").unwrap_err(),
            "checkpoint" => rt.run_microtasks(ENTRY).unwrap_err(),
            "cleanup" => rt
                .with_cleanup_context(|s| eval(s, "while (true) {}").map(|_| ()))
                .unwrap_err(),
            _ => rt
                .load_module("deadline.mjs", "while (true) {}")
                .unwrap_err(),
        };
        assert!(
            matches!(
                error.kind,
                DiagnosticKind::Interrupted | DiagnosticKind::BudgetExceeded
            ),
            "{phase}: {error}"
        );
        assert!(now.elapsed() < ENTRY);
        deadline.set(Instant::now() + ENTRY);
        assert_eq!(rt.evaluate_script("'renewed'").unwrap(), "renewed");
    }
}

#[test]
fn explicit_termination_is_not_a_timeout() {
    let error = runtime()
        .with_context(|s| {
            s.terminate_execution();
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Interrupted);
    assert_eq!(error.interrupt_reason, Some(InterruptReason::Terminated));
    assert!(!error.is_oom());
}

#[test]
fn entry_and_cleanup_timeouts_recover_without_termination_stacks() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: SHORT,
        mount_timeout: SHORT,
        cleanup_timeout: SHORT,
        ..RuntimeLimits::default()
    })
    .unwrap();
    let failure = rt
        .evaluate_script("function loopForever() { while (true) {} } loopForever()")
        .unwrap_err();
    assert_eq!(failure.kind, DiagnosticKind::Interrupted);
    assert_eq!(failure.interrupt_reason, Some(InterruptReason::Timeout));
    assert!(failure.message.contains("timeout"));
    assert_eq!(
        rt.with_cleanup_context(|s| eval(s, "'cleaned'").map(|v| v.to_rust_string_lossy(s)))
            .unwrap(),
        "cleaned"
    );
    let failure = rt
        .with_cleanup_context(|s| eval(s, "while (true) {}").map(|_| ()))
        .unwrap_err();
    assert_eq!(
        (failure.phase, failure.kind),
        ("cleanup", DiagnosticKind::Interrupted)
    );
    let failure = rt
        .load_module("infinite.mjs", "while (true) {}")
        .unwrap_err();
    assert_eq!(
        (failure.phase, failure.kind),
        ("module evaluation", DiagnosticKind::Interrupted)
    );
    assert_eq!(rt.evaluate_script("'recovered'").unwrap(), "recovered");
}

#[test]
fn mount_timeout_is_independent_from_entry_timeout() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_millis(15),
        mount_timeout: Duration::from_millis(250),
        bootstrap_timeout: Duration::from_millis(500),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let spin_module = r#"
        const start = Date.now();
        while (Date.now() - start < 40) {}
        export function mount() {
            const s = Date.now();
            while (Date.now() - s < 40) {}
            return "mounted";
        }
    "#;
    rt.load_module("slow_mount.mjs", spin_module).unwrap();
    let mounted = rt
        .with_mount_module(|s, root| {
            let key = js::String::new(s, "mount").unwrap();
            let func = Local::<Function>::try_from(root.get(s, key.into()).unwrap()).unwrap();
            let undef = js::undefined(s).into();
            let val = func.call(s, undef, &[]).unwrap();
            Ok(val.to_rust_string_lossy(s))
        })
        .unwrap();
    assert_eq!(mounted, "mounted");
    let err = rt
        .evaluate_script("const s = Date.now(); while (Date.now() - s < 80) {} 'done'")
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::Interrupted);
}

#[test]
fn external_cancellation_interrupts_active_js_and_never_leaks_into_next_turn() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let cancel = rt.cancel_handle();
    let (tx, rx) = mpsc::sync_channel(1);
    rt.with_context(|s| {
        let start = new_closure(s, move |_, _, _| {
            tx.send(()).unwrap();
        })?;
        let global = s.global();
        set_method(s, global, "start", start)
    })
    .unwrap();
    std::thread::scope(|threads| {
        let flag = &cancel;
        threads.spawn(move || {
            rx.recv_timeout(ENTRY).unwrap();
            flag.store(true, Ordering::Release);
        });
        let now = Instant::now();
        let error = rt.evaluate_script("start(); while (true) {}").unwrap_err();
        assert_eq!(error.kind, DiagnosticKind::Interrupted);
        assert_eq!(error.interrupt_reason, Some(InterruptReason::Cancelled));
        assert!(error.message.contains("cancelled"));
        assert!(now.elapsed() < ENTRY);
    });
    assert!(rt.is_cancelled());
    assert_eq!(
        rt.evaluate_script("'no admission'").unwrap_err().kind,
        DiagnosticKind::Interrupted
    );
    cancel.store(false, Ordering::Release);
    assert_eq!(rt.evaluate_script("'recovered'").unwrap(), "recovered");

    for _ in 0..16 {
        let cancel_in_turn = Arc::clone(&cancel);
        let result = rt.with_context(|_| {
            cancel_in_turn.store(true, Ordering::Release);
            Ok(42)
        });
        assert!(
            result == Ok(42)
                || result
                    .as_ref()
                    .is_err_and(|err| err.kind == DiagnosticKind::Interrupted)
        );
        cancel.store(false, Ordering::Release);
        assert_eq!(rt.evaluate_script("'next'").unwrap(), "next");
    }
}

#[test]
fn watchdog_handles_bursts_of_turns_timeouts_and_cross_thread_cancels() {
    const ROUNDS: usize = 32;
    const SPIN: &str = "(() => { const end = Date.now() + 250; while (Date.now() < end) {} })()";
    let cancel = Arc::new(AtomicBool::new(false));
    let mut rt = JsRuntime::with_cancel_handle(
        RuntimeLimits {
            entry_timeout: Duration::from_secs(5),
            cleanup_timeout: Duration::from_millis(5),
            ..RuntimeLimits::default()
        },
        Arc::clone(&cancel),
    )
    .unwrap();
    let (tx, rx) = mpsc::sync_channel(0);
    rt.with_context(|s| {
        let start = new_closure(s, move |_, _, _| tx.send(()).unwrap())?;
        let global = s.global();
        set_method(s, global, "start", start)
    })
    .unwrap();
    std::thread::scope(|threads| {
        let flag = &cancel;
        threads.spawn(move || {
            for _ in 0..ROUNDS {
                rx.recv_timeout(ENTRY).unwrap();
                flag.store(true, Ordering::Release);
            }
        });
        let cancel_script = format!("start(); {SPIN}; 'missed cancel'");
        for _ in 0..ROUNDS {
            for _ in 0..64 {
                assert_eq!(rt.evaluate_script("'fast'").unwrap(), "fast");
            }
            let timed_out = rt
                .with_cleanup_context(|s| eval(s, SPIN).map(drop))
                .unwrap_err();
            assert_eq!(timed_out.kind, DiagnosticKind::Interrupted);
            assert!(timed_out.message.contains("timeout"));

            let cancelled = rt.evaluate_script(&cancel_script).unwrap_err();
            assert_eq!(cancelled.kind, DiagnosticKind::Interrupted);
            assert!(cancelled.message.contains("cancelled"));
            cancel.store(false, Ordering::Release);
            assert_eq!(rt.evaluate_script("'recovered'").unwrap(), "recovered");
        }
    });
}

#[test]
fn clean_rejection_drain_reports_cancellation() {
    let mut rt = runtime();
    rt.cancel_handle().store(true, Ordering::Release);
    let error = rt.drain_rejections(RejectionPolicy::Log).unwrap_err();
    assert_eq!(
        (error.kind, error.phase, error.message.as_str()),
        (
            DiagnosticKind::Interrupted,
            "promise rejection",
            "execution interrupted: cancelled",
        )
    );
}

#[test]
fn rejection_later_handling_keeps_identity_and_original_source_diagnostic() {
    let mut rt = runtime();
    rt.evaluate_script("function rejectAtSource() { globalThis.reason = new Error('rejection source'); globalThis.rejected = Promise.reject(reason); } rejectAtSource(); 'queued'").unwrap();
    let first = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    let first = &first.updates[0];
    assert!(!first.handled);
    assert_eq!(first.diagnostic.message, "rejection source");
    assert!(
        first
            .diagnostic
            .stack
            .as_deref()
            .unwrap()
            .contains("rejectAtSource")
    );
    assert!(
        rt.drain_rejections(RejectionPolicy::Log)
            .unwrap()
            .updates
            .is_empty()
    );
    rt.evaluate_script("Object.defineProperty(reason, 'message', { get() { throw new Error('must not reformat'); } }); rejected.catch(() => {}); 'handled'").unwrap();
    let handled = rt.drain_rejections(RejectionPolicy::Strict).unwrap();
    assert_eq!(handled.updates.len(), 1);
    assert!(handled.updates[0].handled);
    assert_eq!(handled.updates[0].id, first.id);
    assert_eq!(handled.updates[0].diagnostic, first.diagnostic);
}

#[test]
fn same_batch_caught_rejection_cancels_before_formatting_or_eviction() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        max_tracked_rejections: 1,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(r#"
        globalThis.getterRuns = 0;
        Promise.reject('keep');
        for (let i = 0; i < 6; i++) {
            const reason = new Error('transient');
            Object.defineProperty(reason, 'message', { get() { getterRuns++; return 'formatted'; } });
            Promise.reject(reason).catch(() => {});
        } 'ok'
    "#).unwrap();
    let report = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(report.dropped_rejections, 0);
    assert_eq!(report.updates.len(), 1);
    assert_eq!(report.updates[0].diagnostic.message, "keep");
    assert_eq!(rt.evaluate_script("String(getterRuns)").unwrap(), "0");
}

#[test]
fn rejection_ingress_bounds_roots_and_cancels_exact_pending_identities() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        max_tracked_rejections: 1,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(
        r#"
        const pending = Array.from({length: 48}, (_, i) => Promise.reject(`reason ${i}`));
        for (let i = 0; i < pending.length; i++) if (i !== 5) pending[i].catch(() => {});
        'queued'
    "#,
    )
    .unwrap();
    let report = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(report.dropped_rejections, 32);
    assert_eq!(report.updates.len(), 1);
    assert_eq!(report.updates[0].diagnostic.message, "reason 5");
}

#[test]
fn rejection_drain_reports_overflow_even_if_getter_handles_every_rejection() {
    for policy in [RejectionPolicy::Log, RejectionPolicy::Strict] {
        let mut rt = JsRuntime::new(RuntimeLimits {
            max_tracked_rejections: 1,
            diagnostic_timeout: ENTRY,
            ..RuntimeLimits::default()
        })
        .unwrap();
        rt.evaluate_script(
            r#"
            const reason = new Error();
            delete reason.stack;
            Object.defineProperty(reason, 'message', { get() {
                const nested = Array.from({length: 17}, () => Promise.reject('nested'));
                for (const promise of nested) promise.catch(() => {});
                outer.catch(() => {});
                return 'outer';
            } });
            const outer = Promise.reject(reason);
            'queued'
            "#,
        )
        .unwrap();
        let drain = rt.drain_rejections(policy);
        match policy {
            RejectionPolicy::Log => {
                let report = drain.unwrap();
                assert_eq!(report.dropped_rejections, 1);
                assert!(report.updates.is_empty(), "{:?}", report.updates);
            }
            RejectionPolicy::Strict => {
                let error = drain.unwrap_err();
                assert_eq!(error.kind, DiagnosticKind::BudgetExceeded);
                assert_eq!(error.message, "rejection tracking limit exceeded");
            }
        }
        assert_eq!(rt.drain_rejections(policy).unwrap(), Default::default());
    }
}

#[test]
fn rejection_formatting_quiesces_nested_rejections_and_bounds_hostile_getters() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        max_diagnostic_bytes: 24,
        diagnostic_timeout: SHORT,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(r#"
        const outer = new Error();
        Object.defineProperty(outer, 'message', { get() { Promise.reject('nested').catch(() => {}); return 'outer rejection'; } });
        Promise.reject(outer);
        const evil = new Error();
        Object.defineProperty(evil, 'message', { get() { while (true) {} } });
        Promise.reject(evil); Promise.reject('é'.repeat(1000)); 'queued'
    "#).unwrap();
    let report = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    assert_eq!(report.updates.len(), 3);
    assert_eq!(report.updates[0].diagnostic.message, "outer rejection");
    for update in report.updates {
        assert!(update.diagnostic.message.len() <= 24);
        assert!(
            update
                .diagnostic
                .stack
                .as_ref()
                .is_none_or(|s| s.len() <= 24)
        );
    }
    assert_eq!(rt.evaluate_script("'usable'").unwrap(), "usable");
}

#[test]
fn rejection_accessors_cannot_extend_an_expired_owner_deadline() {
    let mut rt = runtime();
    rt.evaluate_script("globalThis.readMessage = false; const reason = new Error(); Object.defineProperty(reason, 'message', { get() { readMessage = true; while (true) {} } }); Promise.reject(reason); 'queued'").unwrap();
    rt.set_enclosing_deadline(Rc::new(Cell::new(Instant::now() - SHORT)));
    assert_eq!(
        rt.drain_rejections(RejectionPolicy::Log)
            .unwrap()
            .updates
            .len(),
        1
    );
    rt.clear_enclosing_deadline();
    assert_eq!(rt.evaluate_script("String(readMessage)").unwrap(), "false");
}

#[test]
fn rejection_capacity_reports_eviction_and_strict_policy_fails_closed() {
    for policy in [RejectionPolicy::Log, RejectionPolicy::Strict] {
        let mut rt = JsRuntime::new(RuntimeLimits {
            max_tracked_rejections: 2,
            ..RuntimeLimits::default()
        })
        .unwrap();
        rt.evaluate_script(
            "for (let i = 0; i < 8; i++) Promise.reject(new Error('rejected ' + i)); 'queued'",
        )
        .unwrap();
        match policy {
            RejectionPolicy::Log => {
                let report = rt.drain_rejections(policy).unwrap();
                assert_eq!(report.dropped_rejections, 6);
                assert_eq!(
                    report
                        .updates
                        .iter()
                        .map(|r| &*r.diagnostic.message)
                        .collect::<Vec<_>>(),
                    ["rejected 6", "rejected 7"]
                );
            }
            RejectionPolicy::Strict => assert_eq!(
                rt.drain_rejections(policy).unwrap_err().message,
                "rejection tracking limit exceeded"
            ),
        }
    }
    let mut rt = runtime();
    rt.evaluate_script("Promise.reject('earliest'); Promise.reject('second'); 'queued'")
        .unwrap();
    assert_eq!(
        rt.drain_rejections(RejectionPolicy::Strict)
            .unwrap_err()
            .message,
        "earliest"
    );
}

#[test]
fn rejection_diagnostics_bound_non_quiescing_getters() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        max_tracked_rejections: 2,
        diagnostic_timeout: ENTRY,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script("function next() { const e = new Error(); Object.defineProperty(e, 'message', { get() { Promise.reject(next()); return 'step'; } }); return e; } Promise.reject(next()); 'armed'").unwrap();
    let err = rt.drain_rejections(RejectionPolicy::Log).unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::BudgetExceeded);
    assert_eq!(err.message, "rejection diagnostics did not quiesce");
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
fn lightweight_recursion_obeys_the_profile_frame_limit() {
    // The shared register stack can run out before the frame table does.
    for (limits, min_depth, frames) in [
        (RuntimeLimits::standard(), 4_000, 4_096),
        (RuntimeLimits::extended(), 5_000, 8_192),
    ] {
        let mut rt = JsRuntime::new(limits).unwrap();
        let metrics = rt.stack_metrics();
        assert_eq!(metrics.stack_limit_bytes, rt.stack_limit_bytes());
        assert_eq!(metrics.max_frames, frames);
        assert_eq!(metrics.register_stack_slots, 65_536);
        let result = rt
            .evaluate_script(
                r#"
                let depth = 0;
                function dive() { ++depth; dive(); }
                let overflow;
                try { dive(); } catch (error) { overflow = String(error); }
                overflow;
                "#,
            )
            .unwrap();
        assert_eq!(result, "RangeError: Maximum call stack size exceeded");
        let depth = rt
            .evaluate_script("String(depth)")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!((min_depth..frames).contains(&depth), "{depth} of {frames}");
    }
}

#[test]
fn stack_limit_measures_from_entry_not_creation_depth_and_still_bounds_js_recursion() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        stack_limit_bytes: 256 * 1024,
        ..RuntimeLimits::default()
    })
    .unwrap();
    at_deep_rust_stack(40, || {
        assert_eq!(rt.evaluate_script("'ok'").unwrap(), "ok");
        rt.evaluate_script("queueMicrotask(() => Promise.reject(new Error('deep'))); 'queued'")
            .unwrap();
        assert!(rt.run_microtasks(ENTRY).unwrap());
        assert_eq!(
            rt.drain_rejections(RejectionPolicy::Log)
                .unwrap()
                .updates
                .len(),
            1
        );
        rt.with_cleanup_context(|s| eval(s, "'cleaned'").map(|_| ()))
            .unwrap();
        let err = rt
            .evaluate_script("(function recurse() { return 1 + recurse(); })()")
            .unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Exception);
        assert!(err.message.to_lowercase().contains("stack"), "{err}");
    });
}

#[test]
fn weak_collections_retain_live_entries_across_compaction() {
    let mut rt = runtime();
    rt.with_context(|s| {
        eval(
            s,
            "globalThis.keys = Array.from({length: 32}, () => ({}));
             globalThis.map = new WeakMap();
             globalThis.set = new WeakSet();",
        )?;
        s.low_memory_notification();
        eval(
            s,
            "for (let i = 0; i < keys.length; ++i) {
                 map.set(keys[i], {index: i});
                 set.add(keys[i]);
                 if (i % 3 === 0) { map.delete(keys[i]); set.delete(keys[i]); }
             }",
        )?;
        s.low_memory_notification();
        assert!(
            eval(
                s,
                "keys.every((k, i) => i % 3 === 0
                    ? !map.has(k) && !set.has(k)
                    : map.get(k)?.index === i && set.has(k))",
            )?
            .is_true()
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn weak_ref_keeps_created_and_dereferenced_targets_until_entry_exit() {
    let mut rt = runtime();
    rt.with_context(|s| {
        // Explicit major collection requires idle dispatch, but these evaluations
        // share one host entry and therefore the same kept-object set.
        eval(
            s,
            "globalThis.ref = new WeakRef({tag: 'alive'});
             globalThis.strong = {tag: 'later'};
             globalThis.later = new WeakRef(strong);
             void 0",
        )?;
        s.low_memory_notification();
        assert!(eval(s, "ref.deref()?.tag === 'alive'")?.is_true());
        Ok(())
    })
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    rt.with_context(|s| {
        assert!(eval(s, "ref.deref() === undefined")?.is_true());
        assert!(eval(s, "later.deref()?.tag === 'later'")?.is_true());
        eval(s, "strong = null")?;
        s.low_memory_notification();
        assert!(eval(s, "later.deref()?.tag === 'later'")?.is_true());
        Ok(())
    })
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    assert_eq!(
        rt.evaluate_script("String(later.deref())").unwrap(),
        "undefined"
    );
}

#[test]
fn finalization_resumes_across_bounded_slices_with_captured_intrinsics() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: Duration::from_secs(60),
        job_timeout: Duration::from_secs(60),
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(
        "globalThis.live = [];
         globalThis.cleaned = [];
         globalThis.registry = new FinalizationRegistry(value => cleaned.push(value));
         for (let i = 0; i < 1000; i++) {
             live.push({});
             registry.register(live[i], -1);
         }
         for (let i = 0; i < 20; i++) registry.register({}, i);
         const fail = () => { throw Error('tampered'); };
         Object.getPrototypeOf(new Set().values()).next = fail;
         Set.prototype.values = WeakRef.prototype.deref = fail;
         'ready'",
    )
    .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    assert!(!rt.pump_platform_tasks_until(Instant::now()).unwrap());
    assert!(rt.pump_platform_tasks().unwrap());
    let count: usize = rt
        .evaluate_script("String(cleaned.length)")
        .unwrap()
        .parse()
        .unwrap();
    // The live prefix consumes scan steps before the callback limit is reached.
    assert!((1..16).contains(&count));
    assert!(rt.pump_platform_tasks().unwrap());
    assert!(!rt.pump_platform_tasks().unwrap());
    assert_eq!(
        rt.evaluate_script("cleaned.join(',')").unwrap(),
        "0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19"
    );
}

#[test]
fn foreground_finalization_callback_is_interrupted_by_watchdog() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        entry_timeout: ENTRY,
        job_timeout: SHORT,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(
        "globalThis.cleanup = 'pending';
         globalThis.registry = new FinalizationRegistry(() => {
            cleanup = 'started';
            const stop = Date.now() + 500;
            while (Date.now() < stop) {}
            cleanup = 'finished';
         });
         registry.register({}, 0);
         'ready'",
    )
    .unwrap();
    assert!(rt.run_microtasks(ENTRY).unwrap());
    rt.collect_memory_usage_bytes().unwrap();

    let error = rt.pump_platform_tasks().unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::Interrupted);
    assert_eq!(error.message, "execution interrupted: timeout");
    assert_eq!(rt.evaluate_script("cleanup").unwrap(), "started");
}

const MIB: usize = 1024 * 1024;

#[test]
fn standard_heap_and_array_buffers_share_one_memory_budget() {
    let limits = RuntimeLimits {
        entry_timeout: Duration::from_secs(5),
        ..RuntimeLimits::standard()
    };
    let mut rt = JsRuntime::new(limits.clone()).unwrap();
    assert_eq!(rt.memory_limit_bytes(), STANDARD_MEMORY_LIMIT_BYTES);
    let grow = "globalThis.kept = []; globalThis.grow = count => {
        for (let i = 0; i < count; ++i) kept.push(Array(262144).fill(42));
        return String(kept.length);
    };";
    rt.evaluate_script(&format!("{grow} 'ready'")).unwrap();
    for _ in 0..9 {
        rt.evaluate_script("grow(8)").unwrap();
    }
    assert_eq!(
        rt.evaluate_script(
            "try { new ArrayBuffer(72 * 1024 * 1024); throw Error('missing denial'); }
             catch (e) { if (!(e instanceof RangeError)) throw e; }
             String(kept.length)"
        )
        .unwrap(),
        "72"
    );
    assert!(rt.collect_memory_usage_bytes().unwrap() >= 72 * MIB as u64);
    assert!(rt.array_buffer_limit_bytes() <= 56 * MIB);
    rt.evaluate_script("grow(8)").unwrap();
    rt.evaluate_script("grow(8)").unwrap();
    assert_eq!(rt.evaluate_script("grow(8)").unwrap(), "96");
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    assert!(rt.collect_memory_usage_bytes().unwrap() >= 96 * MIB as u64);
    drop(rt);

    for constructor in [
        "new ArrayBuffer(96 * 1024 * 1024)",
        "new ArrayBuffer(96 * 1024 * 1024, {maxByteLength: 96 * 1024 * 1024})",
    ] {
        let mut rt = JsRuntime::new(limits.clone()).unwrap();
        assert_eq!(
            rt.evaluate_script(&format!(
                "globalThis.backing = {constructor}; String(backing.byteLength)"
            ))
            .unwrap(),
            (96 * MIB).to_string()
        );
        assert_eq!(rt.array_buffer_live_bytes(), 96 * MIB as u64);
        assert!(rt.array_buffer_limit_bytes() <= 32 * MIB);
        rt.evaluate_script(&format!("backing = null; {grow} 'released'"))
            .unwrap();
        for _ in 0..9 {
            rt.evaluate_script("grow(8)").unwrap();
        }
        assert_eq!(rt.evaluate_script("String(kept.length)").unwrap(), "72");
        assert_eq!(rt.array_buffer_live_bytes(), 0);
    }

    let mut rt = JsRuntime::new(limits).unwrap();
    rt.evaluate_script(&format!(
        "{grow} globalThis.backing = new ArrayBuffer(80 * 1024 * 1024); 'ready'"
    ))
    .unwrap();
    let error = (0..12)
        .find_map(|_| rt.evaluate_script("grow(8)").err())
        .expect("retaining both allocations must exhaust their shared budget");
    assert_eq!(
        (error.kind, error.message.as_str()),
        (DiagnosticKind::Engine, "out of memory")
    );
    assert_eq!(rt.array_buffer_live_bytes(), 80 * MIB as u64);
    assert_eq!(
        rt.evaluate_script("'poisoned'").unwrap_err().message,
        "out of memory"
    );
}

#[test]
fn managed_only_large_object_cannot_exceed_the_shared_budget() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES,
        ..RuntimeLimits::default()
    })
    .unwrap();
    // The first young large object can bypass new-space capacity. With pointer
    // compression these elements alone occupy 16 MiB, before the rest of the heap.
    let error = rt
        .evaluate_script("globalThis.large = Array(4 * 1024 * 1024).fill(1); 'allocated'")
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (DiagnosticKind::Engine, "out of memory")
    );
    assert_eq!(
        rt.evaluate_script("'poisoned'").unwrap_err().message,
        "out of memory"
    );
}

#[test]
fn shared_budget_refunds_buffers_and_tracks_retained_memory_peak() {
    let memory_limit_bytes = MIN_MEMORY_LIMIT_BYTES;
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes,
        ..RuntimeLimits::default()
    })
    .unwrap();
    assert_eq!(rt.memory_limit_bytes(), memory_limit_bytes);
    let baseline = rt.memory_usage_bytes();
    assert_eq!(
        rt.array_buffer_limit_bytes() as u64 + baseline,
        memory_limit_bytes as u64
    );
    let buffer_bytes = memory_limit_bytes - 2 * MIB;
    rt.set_track_peak_memory(true);
    rt.evaluate_script(&format!(
        "globalThis.buffer = new ArrayBuffer({buffer_bytes}); 'retained'"
    ))
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), buffer_bytes as u64);
    assert_eq!(rt.array_buffer_peak_bytes(), buffer_bytes as u64);
    assert!(rt.peak_memory_usage_bytes() > baseline);
    let retained = rt.collect_memory_usage_bytes().unwrap();
    assert!(retained >= buffer_bytes as u64);
    assert_eq!(
        rt.array_buffer_limit_bytes() as u64 + retained,
        memory_limit_bytes as u64
    );
    rt.evaluate_script("buffer = null; queueMicrotask(() => { buffer = 'job ran'; }); 'released'")
        .unwrap();
    let peak = rt.peak_memory_usage_bytes();
    assert!(rt.collect_memory_usage_bytes().unwrap() < buffer_bytes as u64);
    assert_eq!(rt.peak_memory_usage_bytes(), peak);
    rt.pump_platform_tasks().unwrap();
    assert_eq!(
        rt.evaluate_script("String(buffer)").unwrap(),
        "null",
        "memory collection must not run pending jobs"
    );
    assert!(rt.run_microtasks(ENTRY).unwrap());
    assert_eq!(rt.evaluate_script("buffer").unwrap(), "job ran");
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    assert_eq!(
        rt.evaluate_script(&format!(
            "buffer = new ArrayBuffer({buffer_bytes}); String(buffer.byteLength)"
        ))
        .unwrap(),
        buffer_bytes.to_string()
    );
    assert!(rt.max_entry_duration() > Duration::ZERO);
    rt.reset_max_entry_duration();
    assert_eq!(rt.max_entry_duration(), Duration::ZERO);
    assert_eq!(
        rt.stack_limit_bytes(),
        RuntimeLimits::standard().stack_limit_bytes
    );
    // Backing-store quota failures do not poison the runtime.
    let err = rt
        .evaluate_script("new ArrayBuffer(2 * 1024 * 1024)")
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::Engine);
    assert_eq!(
        err.message,
        "out of memory: ArrayBuffer allocation limit exceeded"
    );
    assert_eq!(err.memory_failure, Some(MemoryFailure::BufferQuotaExceeded));
    assert!(err.is_oom() && !err.is_fatal_oom());
    assert_eq!(rt.array_buffer_live_bytes(), buffer_bytes as u64);
    assert_eq!(
        rt.evaluate_script("'normal entry'").unwrap(),
        "normal entry"
    );
    assert_eq!(
        rt.with_cleanup_context(|s| Ok(eval(s, "'cleanup entry'")?.to_rust_string_lossy(s)))
            .unwrap(),
        "cleanup entry"
    );
}

#[test]
fn quota_diagnostics_follow_exception_identity() {
    const QUOTA: &str = "out of memory: ArrayBuffer allocation limit exceeded";
    const SPOOF: &str = "Array buffer allocation failed";
    let mut rt = runtime();
    let too_big = rt.memory_limit_bytes();
    let denial = format!(
        "try {{ new Uint8Array({too_big}); throw Error('missing denial'); }} catch (e) {{ if (!(e instanceof RangeError)) throw e; }}"
    );
    assert_eq!(
        rt.evaluate_script(&format!("{denial} 'caught'")).unwrap(),
        "caught"
    );
    assert_eq!(
        rt.evaluate_script("'normal entry'").unwrap(),
        "normal entry"
    );
    for script in [
        format!("{denial} throw new RangeError('{SPOOF}');"),
        format!(
            "new ArrayBuffer({{ valueOf() {{ {denial} throw new RangeError('{SPOOF}'); }} }});"
        ),
        format!(
            "new Uint8Array({{ length: {{ valueOf() {{ {denial} throw new RangeError('{SPOOF}'); }} }} }});"
        ),
    ] {
        let diag = rt.evaluate_script(&script).unwrap_err();
        assert_eq!(
            (diag.kind, diag.message.as_str()),
            (DiagnosticKind::Exception, SPOOF)
        );
    }
    let renamed = rt
        .evaluate_script(&format!(
            "try {{ new Uint8Array({too_big}); }} catch (err) {{ err.message = 'renamed'; throw err; }}"
        ))
        .unwrap_err();
    assert_eq!(
        (renamed.kind, renamed.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );

    rt.evaluate_script(&format!(
        "queueMicrotask(() => {{ new Uint8Array({too_big}); }}); 'queued'"
    ))
    .unwrap();
    let checkpoint = rt.pump_jobs();
    assert!(checkpoint.ran_checkpoint);
    let [diag] = checkpoint.diagnostics.as_slice() else {
        panic!(
            "expected one checkpoint error: {:?}",
            checkpoint.diagnostics
        );
    };
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );

    rt.evaluate_script(&format!(
        "Promise.resolve().then(() => {{ new Uint8Array({too_big}); }}); 'queued'"
    ))
    .unwrap();
    assert!(rt.pump_jobs().diagnostics.is_empty());
    let report = rt.drain_rejections(RejectionPolicy::Log).unwrap();
    let [update] = report.updates.as_slice() else {
        panic!("expected one rejection: {:?}", report.updates);
    };
    assert!(!update.handled);
    assert_eq!(
        (update.diagnostic.kind, update.diagnostic.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );
}

#[test]
fn throwing_array_buffer_new_target_prototype_is_not_a_quota_error() {
    let mut rt = runtime();
    let cap = rt.memory_limit_bytes() - 2 * MIB;
    rt.evaluate_script(&format!(
        r#"
        const cap = {cap};
        let retained = new ArrayBuffer(cap);
        const newTarget = new Proxy(class extends ArrayBuffer {{}}, {{
            get(target, key, receiver) {{
                if (key === 'prototype') throw new RangeError('prototype getter failed');
                return Reflect.get(target, key, receiver);
            }},
        }});
        'retained'
        "#
    ))
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), cap as u64);
    let diag = rt
        .evaluate_script("retained = null; Reflect.construct(ArrayBuffer, [cap], newTarget)")
        .unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (DiagnosticKind::Exception, "prototype getter failed")
    );
}

#[test]
fn quota_diagnostics_cover_buffer_and_typed_array_allocation_operations() {
    const QUOTA: &str = "out of memory: ArrayBuffer allocation limit exceeded";
    const REQUEST: usize = 64 * 1024;
    let mut rt = runtime();
    rt.collect_memory_usage_bytes().unwrap();
    let retained = rt.array_buffer_limit_bytes() - REQUEST / 2;
    rt.evaluate_script(&format!(
        "const shared = new SharedArrayBuffer({REQUEST}); \
         const fixed = new ArrayBuffer({retained} - {REQUEST}); \
         const view = new Uint8Array(fixed, 0, {REQUEST}); 'retained'"
    ))
    .unwrap();
    for script in [
        "new ArrayBuffer(view.length)",
        "new SharedArrayBuffer(view.length)",
        "new ArrayBuffer(view.length, { maxByteLength: view.length })",
        "new SharedArrayBuffer(view.length, { maxByteLength: view.length })",
        "fixed.slice(0, view.length)",
        "shared.slice()",
        "view.slice()",
        "Uint8Array.from(view)",
        "fixed.transfer(view.length)",
        "fixed.transferToFixedLength(view.length)",
    ] {
        let diag = rt.evaluate_script(script).unwrap_err();
        assert_eq!(
            (diag.kind, diag.message.as_str()),
            (DiagnosticKind::Engine, QUOTA),
            "{script}"
        );
    }
    let diag = rt
        .with_context(|s| js_runtime::helpers::alloc_bytes(s, &[0; REQUEST]).map(|_| ()))
        .unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );
    let diag = rt
        .with_context(|s| {
            js_runtime::helpers::alloc_float32_array(s, &[0.0; REQUEST / 4]).map(|_| ())
        })
        .unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );
    assert_eq!(rt.array_buffer_live_bytes(), retained as u64);
    drop(rt);

    // Leave room for the argument list, but not for it and a Float64 backing
    // store at once. The spread itself must not trigger managed OOM.
    let mut rt = runtime();
    rt.evaluate_script("const args = Array(32768).fill(0); 'ready'")
        .unwrap();
    rt.collect_memory_usage_bytes().unwrap();
    let retained = rt.array_buffer_limit_bytes() - 336 * 1024;
    rt.evaluate_script(&format!(
        "const fixed = new ArrayBuffer({retained}); 'retained'"
    ))
    .unwrap();
    let diag = rt.evaluate_script("Float64Array.of(...args)").unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (DiagnosticKind::Engine, QUOTA)
    );
}

#[test]
fn array_buffer_denial_recovers_above_eighty_percent_managed_heap_occupancy() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 192 * 1024 * 1024,
        entry_timeout: Duration::from_secs(5),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let too_big = rt.memory_limit_bytes();
    rt.evaluate_script("globalThis.kept = []; 'initialized'")
        .unwrap();
    let target = (rt.memory_limit_bytes() * 81 / 100) as u64;
    let mut occupied = false;
    for _ in 0..32 {
        rt.evaluate_script(
            "for (let i = 0; i < 8; ++i) kept.push(Array(262_144).fill(42)); 'retained'",
        )
        .unwrap();
        if rt.memory_usage_bytes() > target && rt.collect_memory_usage_bytes().unwrap() > target {
            occupied = true;
            break;
        }
    }
    assert!(
        occupied,
        "failed to retain more than 80% of the memory budget"
    );
    let diag = rt
        .evaluate_script(&format!("new ArrayBuffer({too_big})"))
        .unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (
            DiagnosticKind::Engine,
            "out of memory: ArrayBuffer allocation limit exceeded"
        )
    );
    assert_eq!(
        rt.evaluate_script("kept = null; 'recovered'").unwrap(),
        "recovered"
    );
}

#[test]
fn page_backed_buffers_share_the_budget_and_release_committed_bytes() {
    // SAFETY: sysconf with _SC_PAGESIZE takes no further arguments.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|&size| size != 0)
        .unwrap_or(4096);
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 96 * MIB,
        ..RuntimeLimits::default()
    })
    .unwrap();
    let page_cap = rt.memory_limit_bytes() / page * page;
    let retained = rt.memory_limit_bytes() - 2 * MIB;
    assert_eq!(
        rt.evaluate_script("typeof WebAssembly").unwrap(),
        "undefined"
    );
    assert_eq!(
        rt.evaluate_script(
            r#"
            let exposed = false;
            try {
                Object.prototype.apply = () => { exposed = true; };
                for (const Buffer of [ArrayBuffer, SharedArrayBuffer]) {
                    try { Buffer(1); } catch (e) { if (!(e instanceof TypeError)) throw e; }
                }
            } finally { delete Object.prototype.apply; }
            String(exposed)
        "#
        )
        .unwrap(),
        "false"
    );
    rt.evaluate_script(
        r#"
        const target = new Proxy(function () {}, {
            get: function prototypeGetter() {
                // Engines may omit Annex B caller introspection entirely; when
                // available, native construction must not expose an adapter.
                let caller = null;
                try { caller = prototypeGetter.caller; }
                catch (error) { if (!(error instanceof TypeError)) throw error; }
                if (caller !== null) throw Error('private adapter exposed');
                throw Error('prototype getter');
            }
        });
        try {
            Reflect.construct(ArrayBuffer, [16, {maxByteLength: 32}], target);
            throw Error('missing constructor failure');
        } catch (e) { if (e.message !== 'prototype getter') throw e; }
        'refunded'
    "#,
    )
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    let baseline = rt.memory_usage_bytes();
    rt.evaluate_script(&format!(
        r#"
        const Buffer = ArrayBuffer.prototype.constructor;
        if (Buffer !== ArrayBuffer) throw Error('raw constructor escaped');
        class Resizable extends Buffer {{}}
        globalThis.rab = new Resizable(0, {{maxByteLength: {page_cap}}});
        if (!(rab instanceof Resizable) || !rab.resizable) throw Error('newTarget or options lost');
        'created'
    "#
    ))
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    rt.evaluate_script(&format!("rab.resize({MIB}); 'committed'"))
        .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), MIB as u64);
    assert!(rt.memory_usage_bytes() >= baseline + MIB as u64);
    rt.evaluate_script(&format!("rab.resize({}); 'grown'", 2 * MIB))
        .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 2 * MIB as u64);
    rt.evaluate_script(&format!(
        r#"
        globalThis.fixed = new ArrayBuffer({});
        try {{ rab.resize({page_cap}); throw Error('missing denial'); }}
        catch (e) {{ if (!(e instanceof RangeError) || rab.byteLength !== {}) throw e; }}
        'unchanged'
    "#,
        retained - 2 * MIB,
        2 * MIB
    ))
    .unwrap();
    let diag = rt
        .evaluate_script("rab.resize(rab.byteLength + 2 * 1024 * 1024)")
        .unwrap_err();
    assert_eq!(
        (diag.kind, diag.message.as_str()),
        (
            DiagnosticKind::Engine,
            "out of memory: ArrayBuffer allocation limit exceeded"
        )
    );
    rt.evaluate_script("fixed = null; rab.resize(0); 'shrunk'")
        .unwrap();
    rt.with_context(|s| {
        s.low_memory_notification();
        Ok(())
    })
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    for (len, bytes) in [
        (8, page),
        (16, page),
        (page + 1, 2 * page),
        (page, page),
        (0, 0),
        (8, page),
    ] {
        rt.evaluate_script(&format!("rab.resize({len}); 'resized'"))
            .unwrap();
        assert_eq!(rt.array_buffer_live_bytes(), bytes as u64, "resize({len})");
    }
    assert_eq!(rt.evaluate_script("const old = rab; new Uint8Array(old)[0] = 42; rab = old.transfer(16); [old.detached, rab.resizable, new Uint8Array(rab)[0]].join(':')").unwrap(), "true:true:42");
    assert_eq!(rt.array_buffer_live_bytes(), page as u64);
    rt.evaluate_script("globalThis.copy = rab.transferToFixedLength(4); 'fixed'")
        .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 4);
    rt.evaluate_script(
        "copy = null; rab = new ArrayBuffer(7, {maxByteLength: 8}); rab = null; 'released'",
    )
    .unwrap();
    rt.with_context(|s| {
        s.low_memory_notification();
        Ok(())
    })
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);

    rt.evaluate_script(&format!(r#"
        if (SharedArrayBuffer.prototype.constructor !== SharedArrayBuffer) throw Error('raw constructor escaped');
        for (const C of [ArrayBuffer, SharedArrayBuffer]) {{
            try {{ new C(1, {{maxByteLength: {}}}); throw Error('missing reservation denial'); }}
            catch (e) {{ if (!(e instanceof RangeError) || e.message !== 'Array buffer allocation failed') throw e; }}
        }}
        globalThis.gsab = new SharedArrayBuffer(0, {{maxByteLength: {page_cap}}});
        'created'
    "#, page_cap + 1)).unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);
    for (len, bytes) in [(8, page), (16, page), (page + 1, 2 * page)] {
        rt.evaluate_script(&format!("gsab.grow({len}); 'grown'"))
            .unwrap();
        assert_eq!(rt.array_buffer_live_bytes(), bytes as u64, "grow({len})");
    }
    rt.evaluate_script(&format!(
        r#"
        globalThis.fixed = new SharedArrayBuffer({});
        try {{ gsab.grow({}); throw Error('missing denial'); }}
        catch (e) {{ if (!(e instanceof RangeError) || gsab.byteLength !== {}) throw e; }}
        'unchanged'
    "#,
        retained - 2 * page,
        2 * page + 2 * MIB,
        page + 1,
    ))
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), retained as u64);
    rt.evaluate_script("fixed = null; gsab = null; 'released'")
        .unwrap();
    rt.with_context(|s| {
        s.low_memory_notification();
        Ok(())
    })
    .unwrap();
    assert_eq!(rt.array_buffer_live_bytes(), 0);
}

#[test]
fn page_backed_allocation_and_growth_retry_after_collecting_a_dead_rab() {
    for (setup, allocate) in [
        (
            "",
            "String(new ArrayBuffer(size, {maxByteLength: size}).byteLength)",
        ),
        (
            "const target = new ArrayBuffer(0, {maxByteLength: size});",
            "target.resize(size); String(target.byteLength)",
        ),
        (
            "const target = new SharedArrayBuffer(0, {maxByteLength: size});",
            "target.grow(size); String(target.byteLength)",
        ),
    ] {
        let mut rt = JsRuntime::new(RuntimeLimits {
            memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES,
            ..RuntimeLimits::default()
        })
        .unwrap();
        let size = 9 * MIB;
        rt.evaluate_script(&format!(
            "const size = {size}; let dead = new ArrayBuffer(size, {{maxByteLength: size}}); {setup} 'ready'"
        )).unwrap();
        assert_eq!(rt.array_buffer_live_bytes(), size as u64);
        assert_eq!(
            rt.evaluate_script(&format!("dead = null; {allocate}"))
                .unwrap(),
            size.to_string(),
            "{allocate}",
        );
        assert_eq!(rt.evaluate_script("'healthy'").unwrap(), "healthy");
    }
}

#[test]
fn resizing_preserves_view_identity_and_clears_truncated_bytes() {
    let mut rt = runtime();
    assert_eq!(
        rt.evaluate_script(
            r#"
            const buffer = new ArrayBuffer(8, {maxByteLength: 65536});
            const auto = new Uint8Array(buffer);
            const fixed = new Uint8Array(buffer, 0, 8);
            auto[0] = 42;
            auto[7] = 99;
            buffer.resize(65536);
            if (auto.length !== 65536 || fixed[0] !== 42 || fixed[7] !== 99)
                throw new Error('growth detached a live view');
            buffer.resize(1);
            if (fixed.length !== 0) throw new Error('fixed view remained in bounds');
            buffer.resize(8);
            [auto.buffer === buffer, auto.length, fixed[0], fixed[7]].join(':')
            "#,
        )
        .unwrap(),
        "true:8:42:0"
    );
}

#[test]
fn transfer_refunds_committed_pages_before_the_next_fixed_allocation() {
    const FIXED_BYTES: usize = 512 * 64;
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 32 * MIB,
        ..RuntimeLimits::default()
    })
    .unwrap();
    rt.evaluate_script(&format!(
        r#"
        const retained = Array.from({{length: 600}}, () => new ArrayBuffer(0, {{maxByteLength: 8}}));
        const fixed = Array.from({{length: 512}}, () => new ArrayBuffer(64));
        const source = new ArrayBuffer({MIB}, {{maxByteLength: {MIB}}});
        globalThis.stale = new ArrayBuffer({MIB}, {{maxByteLength: {MIB}}});
        const growth = new ArrayBuffer(0, {{maxByteLength: {MIB}}});
        'ready'
        "#
    ))
    .unwrap();
    let fill = rt.array_buffer_limit_bytes() + MIB - MIB / 2;
    assert_eq!(
        rt.evaluate_script(&format!(
            r#"
            const moved = source.transfer(0);
            if (!source.detached || !moved.resizable || moved.byteLength !== 0) {{
                throw Error("unexpected transfer result");
            }}
            // No checkpoint or telemetry sweep between the transfer and admission.
            const fill = new ArrayBuffer({fill});
            String(fill.byteLength)
            "#
        ))
        .unwrap(),
        fill.to_string()
    );
    assert_eq!(
        rt.evaluate_script(&format!("new ArrayBuffer({MIB})"))
            .unwrap_err()
            .message,
        "out of memory: ArrayBuffer allocation limit exceeded"
    );

    // Native detachment leaves a stale charge until a scan. Growth at the cap
    // must reconcile and retry without a preceding telemetry sweep.
    rt.with_context(|s| {
        let global = s.global();
        let stale = Local::<js::ArrayBuffer>::try_from(get_prop(s, global, "stale")?).unwrap();
        assert_eq!(stale.detach(s), Some(true));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        rt.evaluate_script(&format!("growth.resize({MIB}); String(growth.byteLength)"))
            .unwrap(),
        MIB.to_string()
    );
    assert_eq!(
        rt.array_buffer_live_bytes(),
        (FIXED_BYTES + MIB + fill) as u64
    );

    rt.with_context(|s| {
        let global = s.global();
        let detach = new_closure(s, |s, args, _| {
            let buffer = Local::<js::ArrayBuffer>::try_from(args.get(0)).unwrap();
            assert_eq!(buffer.detach(s), Some(true));
        })?;
        set_method(s, global, "detach", detach)
    })
    .unwrap();
    assert_eq!(
        rt.evaluate_script(&format!(
            r#"
            try {{
                growth.resize({{ valueOf() {{ detach(growth); return 1; }} }});
                throw Error("resize accepted a detached receiver");
            }} catch (error) {{
                if (!(error instanceof TypeError)) throw error;
            }}
            String(new ArrayBuffer({MIB}).byteLength)
            "#
        ))
        .unwrap(),
        MIB.to_string()
    );
}

#[test]
fn limits_reject_out_of_range_reservations_and_invalid_deadlines() {
    for limits in [
        RuntimeLimits {
            memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES - 1,
            ..RuntimeLimits::default()
        },
        RuntimeLimits {
            memory_limit_bytes: MAX_MEMORY_LIMIT_BYTES + 1,
            ..RuntimeLimits::default()
        },
        RuntimeLimits {
            stack_limit_bytes: MIN_STACK_LIMIT_BYTES - 1,
            ..RuntimeLimits::default()
        },
        RuntimeLimits {
            stack_limit_bytes: MAX_STACK_LIMIT_BYTES + 1,
            ..RuntimeLimits::default()
        },
        RuntimeLimits {
            entry_timeout: Duration::ZERO,
            ..RuntimeLimits::default()
        },
        RuntimeLimits {
            diagnostic_timeout: Duration::MAX,
            ..RuntimeLimits::default()
        },
    ] {
        assert_eq!(
            JsRuntime::new(limits).unwrap_err().kind,
            DiagnosticKind::InvalidLimits
        );
    }
    for stack_limit_bytes in [MIN_STACK_LIMIT_BYTES, MAX_STACK_LIMIT_BYTES] {
        let mut rt = JsRuntime::with_cancel_handle(
            RuntimeLimits {
                stack_limit_bytes,
                ..RuntimeLimits::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(rt.evaluate_script("String(6 * 7)").unwrap(), "42");
        if stack_limit_bytes == MAX_STACK_LIMIT_BYTES {
            assert_eq!(rt.stack_metrics().max_frames, 16_384);
        }
    }
}

#[test]
fn managed_heap_oom_is_sticky_and_native_teardown_still_runs_in_child() {
    const CHILD: &str = "ZGUI_RUNTIME_OOM_CHILD";
    let Some(case) = std::env::var_os(CHILD) else {
        for case in ["heap", "buffer-then-heap"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::managed_heap_oom_is_sticky_and_native_teardown_still_runs_in_child",
                    "--nocapture",
                ])
                .env(CHILD, case)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("heap guard verified"));
        }
        return;
    };
    let mut rt = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES,
        entry_timeout: Duration::from_secs(2),
        ..RuntimeLimits::default()
    })
    .unwrap();
    let cleaned = Rc::new(Cell::new(false));
    rt.with_context(|s| {
        let cleaned = Rc::clone(&cleaned);
        register_teardown_hook(s, move || cleaned.set(true))?;
        Ok(())
    })
    .unwrap();
    if case == "buffer-then-heap" {
        rt.evaluate_script(&format!(
            "for (let i = 0; i < 10; ++i) {{ try {{ new ArrayBuffer({}); throw Error('missing denial'); }} catch (e) {{ if (!(e instanceof RangeError)) throw e; }} }} 'recovered'",
            rt.memory_limit_bytes(),
        )).unwrap();
        assert!(rt.collect_memory_usage_bytes().unwrap() < rt.memory_limit_bytes() as u64 / 2);
    }
    let script = "const kept = []; while (true) kept.push(Array(128).fill(42));";
    let err = rt.evaluate_script(script).unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (DiagnosticKind::Engine, "out of memory")
    );
    assert_eq!(
        rt.evaluate_script("'must not run'").unwrap_err().message,
        "out of memory"
    );
    assert_eq!(
        rt.with_cleanup_context::<()>(|_| panic!("poisoned runtime ran cleanup"))
            .unwrap_err()
            .message,
        "out of memory"
    );
    let drain_error = rt.drain_rejections(RejectionPolicy::Log).unwrap_err();
    assert_eq!(
        (
            drain_error.kind,
            drain_error.phase,
            drain_error.message.as_str()
        ),
        (DiagnosticKind::Engine, "promise rejection", "out of memory")
    );
    drop(rt);
    assert!(cleaned.get());
    println!("heap guard verified");
}

#[test]
fn js_turn_exposes_entries_and_rejects_forged_and_wrong_brand_receivers() {
    let mut rt = runtime();
    let mut turn = rt.turn();
    assert_eq!(
        turn.with_module(|_, _| Ok(())).unwrap_err().message,
        "no application module loaded"
    );
    turn.with_context(|s| {
        let wrapper = new_branded(s, Brand::CanvasLease, 7u64)?;
        let verify = new_closure(s, |s, args, mut rv| {
            let brand = if args.get(1).is_true() {
                Brand::NativeNode
            } else {
                Brand::CanvasLease
            };
            if let Ok(value) = read_brand::<u64>(s, args.get(0), brand) {
                rv.set(js::Number::new(s, *value as f64).into());
            }
        })?;
        let global = s.global();
        set_prop(s, global, "wrapper", wrapper.into())?;
        set_method(s, global, "verify", verify)
    })
    .unwrap();
    assert_eq!(
        turn.evaluate_script("String(verify(wrapper))").unwrap(),
        "7"
    );
    for source in [
        "verify({})",
        "verify(Object.create(wrapper))",
        "verify(wrapper, true)",
    ] {
        assert_eq!(
            turn.evaluate_script(source).unwrap_err().message,
            "invalid native object receiver"
        );
    }
    assert!(turn.checkpoint_due());
    assert!(turn.run_microtasks(ENTRY).unwrap());
    turn.with_cleanup_context(|s| eval(s, "delete globalThis.wrapper").map(|_| ()))
        .unwrap();
    rt.load_module("turn.mjs", "export function ping() {return 'pong'}")
        .unwrap();
    assert_eq!(
        rt.turn()
            .with_module(|s, root| {
                let f = Local::<Function>::try_from(get_prop(s, root, "ping")?).unwrap();
                let receiver = js::undefined(s);
                let result = f.call(s, receiver.into(), &[]).ok_or(PendingException)?;
                Ok(result.to_rust_string_lossy(s))
            })
            .unwrap(),
        "pong"
    );
}

#[test]
fn diagnostics_preserve_utf8_boundaries_and_embedded_nul() {
    let mut rt = JsRuntime::new(RuntimeLimits {
        max_diagnostic_bytes: 6,
        ..RuntimeLimits::default()
    })
    .unwrap();
    let err = rt.evaluate_script(r"throw '\uD800\x00€xy'").unwrap_err();
    assert_eq!(err.message, "�\0");
    let err = rt
        .evaluate_script("throw Object.assign(new Error(), { stack: '1234€tail' })")
        .unwrap_err();
    assert_eq!(err.stack.as_deref(), Some("1234"));
    rt.with_context(|s| {
        let value = alloc_string(s, "plain\0text")?;
        assert_eq!(value.to_rust_string_lossy(s), "plain\0text");
        Ok(())
    })
    .unwrap();
}

#[test]
fn native_binary_helpers_honor_subview_offsets_lengths_and_detachment() {
    use js_runtime::helpers::{
        alloc_float32_array, read_float32_array, read_uint8_array, with_uint8_array,
    };

    let mut rt = runtime();
    rt.with_context(|s| {
        let view =
            Local::<js::Uint8Array>::try_from(eval(s, "Uint8Array.of(1, 2, 3, 4).subarray(1, 3)")?)
                .unwrap();
        assert_eq!(
            with_uint8_array(s, view, 2, "pixels", |data| Ok(u16::from_be_bytes(
                data.try_into().unwrap()
            )))?,
            0x0203
        );
        assert_eq!(read_uint8_array(s, view, 2, "pixels")?, [2, 3]);
        for len in [4096, 4097] {
            let buffer = js::ArrayBuffer::new(s, len)?;
            let view = js::Uint8Array::new(s, buffer, 0, len).unwrap();
            let snapshot = read_uint8_array(s, view, len, "snapshot")?;
            buffer
                .with_buffer_bytes_mut(s, 0, 1, |bytes| bytes[0] = 7)
                .unwrap();
            assert_eq!(
                snapshot[0], 0,
                "snapshot aliases backing store at {len} bytes"
            );
            assert_eq!(read_uint8_array(s, view, len, "snapshot")?[0], 7);
        }
        let floats = alloc_float32_array(s, &[3.25, -0.5])?;
        assert_eq!(
            read_float32_array::<2>(s, floats, "coordinates")?,
            [3.25, -0.5]
        );
        Ok(())
    })
    .unwrap();
    for text in [
        "new Uint8Array(3)",
        "(() => { const a = new Uint8Array(2); a.buffer.transfer(); return a; })()",
        "new Uint8Array(new SharedArrayBuffer(2))",
        "new Uint8Array(new ArrayBuffer(2, {maxByteLength: 4}))",
    ] {
        let error = rt
            .with_context::<()>(|s| {
                let view = Local::<js::Uint8Array>::try_from(eval(s, text)?).unwrap();
                with_uint8_array(s, view, 2, "pixels", |_| {
                    unreachable!("invalid view reached consumer")
                })
            })
            .unwrap_err();
        assert_eq!(error.kind, DiagnosticKind::Exception, "{text}: {error}");
        assert!(error.message.contains("pixels"), "{text}: {error}");
    }
}

#[test]
fn array_from_preserves_exotic_lookup_and_handles_large_array_likes() {
    let mut rt = runtime();
    let out = rt
        .evaluate_script(
            r#"
            const big = Array.from({ length: 50_000 }, (_, i) => i);
            const ownProxy = Array.from(
                new Proxy({ length: 3 }, {
                    get: (_, k) => typeof k === "symbol" ? undefined : k === "length" ? 3 : "p:" + String(k),
                }),
            );
            const protoProxy = Array.from(
                Object.assign(
                    Object.create(new Proxy({}, {
                        get: (_, k) => typeof k === "symbol" ? undefined : "pp:" + String(k),
                    })),
                    { length: 2 },
                ),
            );
            const protoArray = Array.from(
                Object.create([10, 20, 30], {
                    length: { value: 3 },
                    [Symbol.iterator]: { value: undefined },
                }),
            );
            const protoTyped = Array.from(
                Object.create(new Uint16Array([7, 8]), {
                    length: { value: 3 },
                    [Symbol.iterator]: { value: undefined },
                }),
            );
            const boxed = Array.from(
                Object.create(new String("ab"), {
                    length: { value: 3 },
                    [Symbol.iterator]: { value: undefined },
                }),
            );
            const iter = Array.from((function* () { yield 3; yield 4; })(), (v, i) => v + i);
            JSON.stringify({
                big: [big.length, big[0], big[49_999]],
                ownProxy,
                protoProxy,
                protoArray,
                protoTyped,
                boxed,
                iter,
            });
            "#,
        )
        .unwrap();
    assert_eq!(
        out,
        r#"{"big":[50000,0,49999],"ownProxy":["p:0","p:1","p:2"],"protoProxy":["pp:0","pp:1"],"protoArray":[10,20,30],"protoTyped":[7,8,null],"boxed":["a","b",null],"iter":[3,5]}"#
    );
}

#[test]
fn max_entry_duration_excludes_native_compile_and_measures_module_eval() {
    let mut rt = runtime();
    rt.reset_max_entry_duration();
    let bytes = js_runtime::compile_module_bytecode(
        "entry.mjs",
        "export const value = 1;",
    )
    .unwrap();
    assert!(!bytes.is_empty());
    rt.preflight_module("preflight.mjs", "export const pre = 2;")
        .unwrap();
    assert_eq!(
        rt.max_entry_duration(),
        Duration::ZERO,
        "native preflight must not pollute max_entry_duration"
    );
    rt.load_module(
        "eval.mjs",
        "let total = 0; for (let i = 0; i < 2000; i++) total += i; export const sum = total;",
    )
    .unwrap();
    assert!(
        rt.max_entry_duration() > Duration::ZERO,
        "module evaluation must still record JS execution duration"
    );
}
