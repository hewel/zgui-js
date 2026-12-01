use super::*;
use js_runtime::{Diagnostic, JsRuntime, RuntimeLimits};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
};
use zgui::view::stub::StubHost;

mod wave41;

const DEADLINE: Duration = Duration::from_secs(5);
static NEXT_PACKAGE: AtomicU64 = AtomicU64::new(0);

struct Assets(PathBuf);

impl Assets {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "zgui-work-tests-{}-{}",
            std::process::id(),
            NEXT_PACKAGE.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        let style_system = serde_json::json!({"name":"lightningcss","profile":"lightningcss-v1",
            "configDigest":format!("sha256:{:x}", Sha256::digest(b"work-tests"))});
        let metadata =
            serde_json::to_vec(&serde_json::json!({"styleSystem":style_system})).unwrap();
        let files = BTreeMap::from([
            (
                "app.mjs",
                b"export const hostApiVersion = 1; export function mount() { return () => {}; }"
                    .as_slice(),
            ),
            (
                "app.mjs.map",
                br#"{"version":3,"sources":[],"names":[],"mappings":""}"#.as_slice(),
            ),
            ("invalid.txt", &[0xff][..]),
            ("text.txt", "owned asset: héllo\n".as_bytes()),
            ("build-info.json", metadata.as_slice()),
        ]);
        let mut digests = BTreeMap::new();
        for (name, bytes) in files {
            fs::write(directory.join(name), bytes).unwrap();
            digests.insert(name, format!("sha256:{:x}", Sha256::digest(bytes)));
        }
        let mut manifest = serde_json::json!({
            "schemaVersion": 2, "id": "work-tests", "hostApiVersion": 1,
            "entry": "app.mjs", "sourceMap": "app.mjs.map", "styles": [],
            "assets": ["text.txt", "invalid.txt"], "fonts": [],
            "artifactDigests": digests, "styleSystem": style_system,
        });
        manifest["buildId"] = serde_json::json!(format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&manifest).unwrap())
        ));
        fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        Self(directory)
    }

    fn package(&self) -> Rc<Package> {
        Rc::new(Package::load(&self.0).unwrap())
    }
}

impl Drop for Assets {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct ChannelWaker(mpsc::Sender<WakeReason>);

impl Waker for ChannelWaker {
    fn wake(&self, reason: WakeReason) {
        let _ = self.0.send(reason);
    }
}

// StubHost only supplies registration IDs. These tests explicitly model native
// firing with Work::fire; they do not establish native timer/frame timing.
struct Session {
    work: Rc<Work>,
    engine: JsRuntime,
    host: Rc<StubHost>,
    wakes: Receiver<WakeReason>,
}

impl Session {
    fn new(package: Rc<Package>, generation: u64) -> Self {
        Self::from_work(WorkSession {
            capabilities: Arc::new(package.manifest.capabilities.clone()),
            package: Some(package),
            generation,
            resolved: Default::default(),
            assets: AssetSource::Live(host_services::Executor::new(1, 8).unwrap()),
            fonts: zgui::app::Fonts::shipped_only(),
            offscreen_capture_supported: false,
            launch: Default::default(),
        })
    }

    fn from_work(session: WorkSession) -> Self {
        let host = Rc::new(StubHost::default());
        let (sender, wakes) = mpsc::channel();
        let work = Work::new(
            session,
            HostHandle::from_rc(host.clone()),
            SurfaceId::new(7),
            Arc::new(ChannelWaker(sender)),
        );
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        engine.with_context(|ctx| work.install(&ctx)).unwrap();
        Self {
            work,
            engine,
            host,
            wakes,
        }
    }

    fn script(&mut self, source: &str) -> String {
        self.engine
            .with_context(|ctx| ctx.eval::<rquickjs::Coerced<String>, _>(source))
            .unwrap()
            .0
    }

    fn id(&mut self, name: &str) -> u64 {
        self.script(name).parse().unwrap()
    }

    fn completion(&self) -> Completion {
        let wake = self
            .wakes
            .recv_timeout(DEADLINE)
            .expect("executor did not publish a completion");
        match wake {
            WakeReason::ReactiveWork { surfaces } => assert_eq!(&*surfaces, &[SurfaceId::new(7)]),
            other => panic!("unexpected executor wake: {other:?}"),
        }
        self.work
            .next_completion()
            .expect("wake must follow completion publication")
    }

    fn settle(&mut self, completion: Completion) {
        self.engine
            .with_context(|ctx| self.work.settle(&ctx, completion))
            .unwrap();
    }

    fn invoke_next(&mut self) -> Result<(), Diagnostic> {
        let call = self.work.next_call().expect("scheduled callback is ready");
        self.engine.with_context(|ctx| {
            let callback = call.callback.restore(&ctx)?;
            match call.arguments {
                Arguments::Timer => callback.call::<_, ()>(()),
                Arguments::Frame(timestamp) => callback.call::<_, ()>((timestamp,)),
            }
        })
    }

    fn jobs(&mut self) {
        let pump = self.engine.pump_jobs();
        assert!(pump.diagnostics.is_empty(), "{:?}", pump.diagnostics);
        assert!(
            !pump.has_pending_jobs,
            "finite test Promise chain did not drain"
        );
        assert!(!pump.budget_exhausted);
    }

    fn root_token(&mut self) -> Rc<()> {
        let token = Rc::new(());
        let retained = token.clone();
        self.engine
            .with_context(|ctx| {
                ctx.globals().set(
                    "rootToken",
                    Func::from(move || {
                        drop(retained.clone());
                    }),
                )
            })
            .unwrap();
        token
    }

    fn collect(&mut self) {
        self.engine
            .with_context(|ctx| {
                ctx.run_gc();
                Ok(())
            })
            .unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Also release roots before JsRuntime if an assertion unwinds the test.
        self.work.finish_stop();
    }
}

#[test]
fn preflight_rejects_timer_frame_and_request_without_retaining_roots() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 1);
    let token = session.root_token();
    assert_eq!(session.script(r#"
        const rejected = [];
        for (const create of [
            () => setTimeout((token => () => token())(rootToken), 0),
            () => requestAnimationFrame((token => () => token())(rootToken)),
            () => __zguiServices.readTextAsset('text.txt'),
        ]) {
            try { create(); rejected.push('accepted'); }
            catch (error) { rejected.push(error instanceof TypeError ? 'TypeError' : 'wrong error'); }
        }
        delete globalThis.rootToken;
        rejected.join(',');
    "#), "TypeError,TypeError,TypeError");
    session.collect();
    assert_eq!(
        Rc::strong_count(&token),
        1,
        "rejected callbacks retained a JS root"
    );
    assert_eq!(session.work.counts(), (0, 0, 0));
    assert_eq!(session.host.live_timers(), 0);
    assert_eq!(session.host.pending_frames(), 0);
    assert!(session.work.next_completion().is_none());
    assert!(session.wakes.try_recv().is_err());
}

#[test]
fn first_frame_callback_cancels_later_native_fired_callback_in_ready_batch() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 2);
    session.work.mounted();
    session.script(
        r#"
        globalThis.events = [];
        globalThis.first = requestAnimationFrame(timestamp => {
            events.push(`first:${timestamp}`);
            cancelAnimationFrame(second);
            cancelAnimationFrame(second);
        });
        globalThis.second = requestAnimationFrame(() => events.push('cancelled callback ran'));
        globalThis.third = requestAnimationFrame(timestamp => events.push(`third:${timestamp}`));
        'scheduled';
    "#,
    );
    for name in ["first", "second", "third"] {
        let id = session.id(name);
        session.work.fire(id, Arguments::Frame(12.5));
    }
    assert_eq!(session.work.counts(), (0, 3, 0));
    assert_eq!(
        session.script("events.length"),
        "0",
        "native firing must not enter JS"
    );
    session.invoke_next().unwrap();
    assert_eq!(session.work.counts(), (0, 1, 0));
    session.invoke_next().unwrap();
    assert_eq!(session.script("events.join(',')"), "first:12.5,third:12.5");
    assert!(!session.work.has_deliverable_work());
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn successful_and_throwing_one_shots_release_callback_roots() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 3);
    session.work.mounting();
    for (schedule, arguments, throws) in [
        ("setTimeout", Arguments::Timer, false),
        ("setTimeout", Arguments::Timer, true),
        ("requestAnimationFrame", Arguments::Frame(42.25), false),
        ("requestAnimationFrame", Arguments::Frame(42.25), true),
    ] {
        let token = session.root_token();
        session.script(&format!(
            r#"
            globalThis.calls = 0;
            globalThis.oneShot = {schedule}((token => () => {{
                token(); calls++;
                if ({throws}) throw new Error('one-shot failure');
            }})(rootToken));
            delete globalThis.rootToken;
            'scheduled';
        "#
        ));
        session.collect();
        assert_eq!(
            Rc::strong_count(&token),
            2,
            "scheduled callback did not retain its function closure"
        );
        session.work.mounted();
        let id = session.id("oneShot");
        session.work.fire(id, arguments);
        assert_eq!(
            Rc::strong_count(&token),
            2,
            "ready callback lost its function root"
        );
        let result = session.invoke_next();
        if throws {
            assert!(result.unwrap_err().message.contains("one-shot failure"));
        } else {
            result.unwrap();
        }
        session.collect();
        assert_eq!(
            Rc::strong_count(&token),
            1,
            "finished callback retained its JS closure"
        );
        assert_eq!(session.script("calls"), "1");
        assert_eq!(session.work.counts(), (0, 0, 0));
        session.work.fire(id, arguments);
        assert!(session.work.next_call().is_none(), "a one-shot fired twice");
    }
}

#[test]
fn cancellation_wins_after_worker_success_but_before_owner_delivery() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 4);
    session.work.mounted();
    session.script(
        r#"
        globalThis.outcome = [];
        globalThis.request = __zguiServices.readTextAsset('text.txt');
        request.promise.then(text => outcome.push(text), error => outcome.push(error.code));
        'requested';
    "#,
    );
    assert_eq!(session.work.counts(), (0, 0, 1));
    let completion = session.completion();
    assert_eq!(completion.result.as_ref().unwrap(), "owned asset: héllo\n");
    session.script("request.cancel(); request.cancel(); 'cancelled'");
    assert_eq!(session.work.counts(), (0, 0, 0));
    session.settle(completion);
    session.jobs();
    assert_eq!(session.script("outcome.join(',')"), "Cancelled");
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn stale_generation_and_duplicate_completions_cannot_settle_a_new_request() {
    let assets = Assets::new();
    let mut retired = Session::new(assets.package(), 5);
    retired.work.mounted();
    retired.script("globalThis.old = __zguiServices.readTextAsset('text.txt'); 'requested'");
    let stale = retired.completion();
    retired.work.begin_stop();

    let mut session = Session::new(assets.package(), 6);
    session.work.mounted();
    session.script(
        r#"
        globalThis.outcome = [];
        globalThis.first = __zguiServices.readTextAsset('text.txt');
        first.promise.then(text => outcome.push(`first:${text}`));
        'requested';
    "#,
    );
    let first = session.completion();
    assert_eq!(
        stale.request_id, first.request_id,
        "exercise ID reuse across generations"
    );
    session.settle(stale);
    session.jobs();
    assert_eq!(session.script("outcome.length"), "0");
    assert_eq!(session.work.counts(), (0, 0, 1));
    let duplicate = Completion {
        generation: first.generation,
        request_id: first.request_id,
        result: Ok("duplicate".into()),
    };
    session.settle(first);
    session.jobs();
    assert_eq!(session.script("outcome.length"), "1");
    assert_eq!(session.work.counts(), (0, 0, 0));

    session.script(
        r#"
        globalThis.second = __zguiServices.readTextAsset('text.txt');
        second.promise.then(text => outcome.push(`second:${text}`));
        'requested';
    "#,
    );
    let second = session.completion();
    assert_ne!(duplicate.request_id, second.request_id);
    session.settle(duplicate);
    session.jobs();
    assert_eq!(session.script("outcome.length"), "1");
    assert_eq!(session.work.counts(), (0, 0, 1));
    session.settle(second);
    session.jobs();
    assert_eq!(
        session.script("JSON.stringify(outcome)"),
        "[\"first:owned asset: héllo\\n\",\"second:owned asset: héllo\\n\"]"
    );
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn real_executor_success_and_error_settle_promises_and_release_resolver_roots() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 7);
    session.work.mounted();
    session.script(r#"
        globalThis.outcome = [];
        globalThis.success = __zguiServices.readTextAsset('text.txt');
        globalThis.failure = __zguiServices.readTextAsset('invalid.txt');
        success.promise.then(text => outcome.push(['success', text]));
        failure.promise.then(() => outcome.push(['unexpected success']), error => outcome.push(['error', error.code, error instanceof Error]));
        'requested';
    "#);
    assert_eq!(session.work.counts(), (0, 0, 2));
    let success = session.completion();
    assert!(success.result.is_ok());
    session.settle(success);
    assert_eq!(session.work.counts(), (0, 0, 1));
    let failure = session.completion();
    assert_eq!(failure.result.as_ref().unwrap_err().code, "InvalidUtf8");
    session.settle(failure);
    assert_eq!(session.work.counts(), (0, 0, 0));
    session.jobs();
    assert_eq!(
        session.script("JSON.stringify(outcome)"),
        "[[\"success\",\"owned asset: héllo\\n\"],[\"error\",\"InvalidUtf8\",true]]"
    );
    session.script("success.cancel(); failure.cancel(); 'already settled'");
    session.jobs();
    assert_eq!(session.script("outcome.length"), "2");
}

#[test]
fn stopping_rejects_new_work_but_existing_cancellation_is_idempotent() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 8);
    session.work.mounted();
    session.script(
        r#"
        globalThis.timer = setTimeout(() => { throw Error('stopped timer ran'); }, 0);
        globalThis.frame = requestAnimationFrame(() => { throw Error('stopped frame ran'); });
        globalThis.request = __zguiServices.readTextAsset('text.txt');
        'scheduled';
    "#,
    );
    let completion = session.completion();
    let slot = *session
        .work
        .asset_slots
        .borrow()
        .get(&completion.request_id)
        .unwrap();
    let cancellation = session.work.slots.cancelled_flag(slot).unwrap();
    session.work.begin_stop();
    assert!(cancellation.load(Ordering::Acquire));
    assert_eq!(session.script(r#"
        const rejected = [];
        for (const create of [
            () => setTimeout(() => {}, 0),
            () => requestAnimationFrame(() => {}),
            () => __zguiServices.readTextAsset('text.txt'),
        ]) {
            try { create(); rejected.push('accepted'); }
            catch (error) { rejected.push(error instanceof TypeError ? 'TypeError' : 'wrong error'); }
        }
        clearTimeout(timer); clearTimeout(timer);
        cancelAnimationFrame(frame); cancelAnimationFrame(frame);
        request.cancel(); request.cancel();
        rejected.join(',');
    "#), "TypeError,TypeError,TypeError");
    assert_eq!(session.work.counts(), (0, 0, 0));
    assert_eq!(session.host.live_timers(), 0);
    assert_eq!(session.host.pending_frames(), 0);
    session.settle(completion);
    session.work.finish_stop();
    session.work.finish_stop();
    session.script("clearTimeout(timer); cancelAnimationFrame(frame); request.cancel(); 'disposed cancellations'");
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn console_formatting_never_calls_object_getters_or_coercion_hooks() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 9);
    assert_eq!(session.script(r#"
        let hits = 0;
        const hostile = Object.defineProperties({}, {
            toString: { get() { hits++; throw Error('toString getter invoked'); } },
            valueOf: { get() { hits++; throw Error('valueOf getter invoked'); } },
            [Symbol.toPrimitive]: { get() { hits++; throw Error('coercion getter invoked'); } },
            [Symbol.toStringTag]: { get() { hits++; throw Error('tag getter invoked'); } },
            arbitrary: { get() { hits++; throw Error('arbitrary getter invoked'); } },
        });
        const proxy = new Proxy(hostile, {
            get() { hits++; throw Error('proxy get invoked'); },
            ownKeys() { hits++; throw Error('proxy ownKeys invoked'); },
        });
        const error = new Error('safe');
        Object.defineProperties(error, {
            message: { get() { hits++; throw Error('message getter invoked'); } },
            stack: { get() { hits++; throw Error('stack getter invoked'); } },
        });
        const fn = () => {};
        Object.defineProperty(fn, 'toString', { get() { hits++; throw Error('function getter invoked'); } });
        const revoked = Proxy.revocable({}, {});
        revoked.revoke();
        for (const level of ['log', 'info', 'warn', 'error', 'debug']) {
            console[level](hostile, proxy, error, fn, revoked.proxy, [hostile], Symbol('safe'), 12n, null, undefined, true, 42, 'héllo');
            console[level]('é'.repeat(4096), hostile);
        }
        hits;
    "#), "0");
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn console_formatting_surfaces_own_error_message_and_stack_without_calling_getters() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 9);
    let getter_ref = &session.work;
    let formatted_plain = session
        .engine
        .with_context(|ctx| {
            let err: Value<'_> = ctx.eval("new TypeError('reactive boom')")?;
            let getter = getter_ref.error_stack_getter(&ctx);
            format_console_line(&ctx, &[err], getter.as_ref())
        })
        .unwrap();
    assert!(
        formatted_plain.starts_with("TypeError: reactive boom"),
        "expected TypeError name and message: {formatted_plain}"
    );
    assert!(
        formatted_plain.contains("<eval>") || formatted_plain.contains("eval"),
        "expected stack trace in console error output: {formatted_plain}"
    );
    assert!(
        !formatted_plain.contains("<exception>"),
        "plain Error should not collapse: {formatted_plain}"
    );

    let (formatted_hostile, hits, has_exc) = session
        .engine
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                globalThis.__consoleHits = 0;
                const e = new Error('hidden');
                Object.defineProperties(e, {
                    message: { get() { globalThis.__consoleHits++; throw Error('message getter'); } },
                    stack: { get() { globalThis.__consoleHits++; throw Error('stack getter'); } },
                });
                globalThis.__hostileErr = e;
                "#,
            )?;
            let err: Value<'_> = ctx.globals().get("__hostileErr")?;
            let getter = getter_ref.error_stack_getter(&ctx);
            let line = format_console_line(&ctx, &[err], getter.as_ref())?;
            let hits: i32 = ctx.globals().get("__consoleHits")?;
            let has_exc = ctx.has_exception();
            Ok((line, hits, has_exc))
        })
        .unwrap();
    assert_eq!(formatted_hostile, "<exception>");
    assert_eq!(hits, 0);
    assert!(!has_exc);
    assert_eq!(session.work.counts(), (0, 0, 0));
}

#[test]
fn set_interval_rearms_single_in_flight_supports_cross_cancellation_and_abort_timeout() {
    let assets = Assets::new();
    let mut session = Session::new(assets.package(), 10);

    // Preflight rejects setInterval and AbortSignal.timeout with TypeError without retaining roots.
    let token = session.root_token();
    assert_eq!(
        session.script(
            r#"
            const results = [];
            for (const fn of [
                () => setInterval((t => () => t())(rootToken), 10),
                () => AbortSignal.timeout(10),
            ]) {
                try { fn(); results.push('ok'); }
                catch (e) { results.push(e instanceof TypeError ? 'TypeError' : e.name); }
            }
            delete globalThis.rootToken;
            results.join(',');
        "#,
        ),
        "TypeError,TypeError"
    );
    session.collect();
    assert_eq!(Rc::strong_count(&token), 1, "preflight rejection retained closure");
    assert_eq!(session.work.counts(), (0, 0, 0));

    session.work.mounted();

    // Delay validation matches setTimeout (finite nonnegative within u32 range).
    assert_eq!(
        session.script(
            r#"
            const errs = [];
            for (const bad of [-1, NaN, Infinity, -Infinity, 0x1_0000_0000]) {
                try { setInterval(() => {}, bad); errs.push('ok'); }
                catch (e) { errs.push(e.name); }
            }
            try { setInterval('not-a-fn', 10); errs.push('ok'); }
            catch (e) { errs.push(e.name); }
            clearTimeout(undefined);
            clearInterval(undefined);
            clearInterval(null);
            errs.join(',');
        "#,
        ),
        "RangeError,RangeError,RangeError,RangeError,RangeError,TypeError"
    );

    // Single-in-flight re-arming + self-cancellation via cross-alias clearTimeout(intervalId).
    let interval_token = session.root_token();
    session.script(
        r#"
        globalThis.ticks = 0;
        globalThis.iv = setInterval((t => () => {
            t();
            ticks++;
            if (ticks === 2) clearTimeout(iv);
        })(rootToken), 0);
        delete globalThis.rootToken;
        'armed';
    "#,
    );
    let iv_id = session.id("iv");
    assert_eq!(session.work.counts(), (1, 0, 0));
    assert_eq!(session.host.live_timers(), 1);

    // Firing while already InFlight does not enqueue a duplicate burst.
    session.work.fire(iv_id, Arguments::Timer);
    session.work.fire(iv_id, Arguments::Timer);
    assert_eq!(session.work.counts(), (1, 0, 0));
    assert_eq!(session.work.ready.borrow().len(), 1);

    // Tick 1 runs and re-arms next native timer.
    assert!(
        session
            .engine
            .with_context(|ctx| session.work.step_phase(WorkPhase::ScheduledCalls, &ctx))
            .unwrap()
    );
    assert_eq!(session.script("ticks"), "1");
    assert_eq!(session.work.counts(), (1, 0, 0));
    assert_eq!(session.host.live_timers(), 2); // StubHost counts uncancelled schedules (tick 1 wasn't cancelled, it fired)

    // Tick 2 self-cancels via clearTimeout(iv) and must NOT re-arm or retain callback root.
    session.work.fire(iv_id, Arguments::Timer);
    assert!(
        session
            .engine
            .with_context(|ctx| session.work.step_phase(WorkPhase::ScheduledCalls, &ctx))
            .unwrap()
    );
    assert_eq!(session.script("ticks"), "2");
    assert_eq!(session.work.counts(), (0, 0, 0));
    session.collect();
    assert_eq!(
        Rc::strong_count(&interval_token),
        1,
        "self-cancelled interval retained its JS closure"
    );

    // Cancelling an interval while a tick is queued in `ready` cancels BOTH queued tick and future ticks.
    session.script(
        r#"
        globalThis.readyCancelled = 0;
        globalThis.ivReady = setInterval(() => { readyCancelled++; }, 5);
        globalThis.toId = setTimeout(() => { readyCancelled += 100; }, 5);
        if (ivReady === toId) throw Error('timer IDs collided');
        'ok';
    "#,
    );
    let iv_ready_id = session.id("ivReady");
    let to_id = session.id("toId");
    assert_ne!(iv_ready_id, to_id);
    session.work.fire(iv_ready_id, Arguments::Timer);
    session.script("clearInterval(ivReady); clearInterval(toId); 'cleared'");
    assert_eq!(session.work.counts(), (0, 0, 0));
    assert!(
        !session
            .engine
            .with_context(|ctx| session.work.step_phase(WorkPhase::ScheduledCalls, &ctx))
            .unwrap()
    );
    assert_eq!(session.script("readyCancelled"), "0");

    // AbortSignal.timeout(10) uses Work's controlled timer and aborts with TimeoutError.
    session.script(
        r#"
        globalThis.timeoutSeen = null;
        globalThis.tsig = AbortSignal.timeout(10);
        tsig.addEventListener('abort', () => {
            globalThis.timeoutSeen = `${tsig.aborted}:${tsig.reason instanceof DOMException}:${tsig.reason.name}:${tsig.reason.code}`;
        });
        'armed';
    "#,
    );
    assert_eq!(session.work.counts(), (1, 0, 0));
    let timeout_reg_id = *session.work.registrations.borrow().keys().next().unwrap();
    session.work.fire(timeout_reg_id, Arguments::Timer);
    assert!(
        session
            .engine
            .with_context(|ctx| session.work.step_phase(WorkPhase::ScheduledCalls, &ctx))
            .unwrap()
    );
    assert_eq!(session.script("timeoutSeen"), "true:true:TimeoutError:23");
    assert_eq!(session.work.counts(), (0, 0, 0));

    // Nullish clearTimeout / clearInterval are safe no-ops; leaving a keep-alive interval open at retirement cleans up cleanly.
    session.script("clearTimeout(); clearTimeout(undefined); clearInterval(null); globalThis.keepAlive = setInterval(() => {}, 1000); 'alive'");
    assert_eq!(session.work.counts(), (1, 0, 0));
    let leaked = session.work.finish_stop();
    assert_eq!(leaked.timers, 0, "parked keep-alive interval must not cause E_TEARDOWN");
    assert_eq!(session.work.counts(), (0, 0, 0));
}
