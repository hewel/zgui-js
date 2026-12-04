use js_runtime::{
    JsRuntime, RuntimeLimits,
    v8_helpers::{alloc_bytes, set_prop},
};

use super::eval;

const JS_HELPERS: &str = r#"
const check = (actual, expected) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected))
        throw Error(`${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
};
const throws = (fn, predicate, label = 'throw') => {
    try { fn(); } catch (e) { if (predicate(e)) return; throw e; }
    throw Error(`Expected ${label}`);
};
"#;

fn run_web_js(limits: RuntimeLimits, body: &str) -> JsRuntime {
    let mut runtime = JsRuntime::new(limits).unwrap();
    runtime
        .with_context(|s| eval(s, &format!("{JS_HELPERS}\n{body}")).map(|_| ()))
        .unwrap();
    runtime
}

#[test]
fn url_and_search_params_follow_whatwg_mutation_and_bound_rules() {
    run_web_js(
        RuntimeLimits::default(),
        r#"
        const url = new URL('../a?z=1&n=two%20words&z=2#', 'HTTPS://u:p@bücher.example:443/dir/x');
        const params = url.searchParams;
        check(url.href, 'https://u:p@xn--bcher-kva.example/a?z=1&n=two%20words&z=2#');
        check([url.origin, url.port, url.pathname], ['https://xn--bcher-kva.example', '', '/a']);
        params.delete('z', '1');
        params.append('n', '✓');
        params.sort();
        check([...params], [['n', 'two words'], ['n', '✓'], ['z', '2']]);
        check(url.search, '?n=two+words&n=%E2%9C%93&z=2');
        url.search = '?a=1&a=2';
        check(url.searchParams === params, true);
        params.set('a', '3');
        url.href = 'data:text/plain,hello';
        check([url.origin, params.size], ['null', 0]);
        check([URL.canParse('bad'), URL.canParse('bad', 'https://example.com'), URL.parse('x')], [false, true, null]);
        check(String(new URLSearchParams({ x: 'a + b', y: '\ud800' })), 'x=a+%2B+b&y=%EF%BF%BD');

        const live = new URL('https://example.com/?a=1&b=2');
        const cursor = live.searchParams.entries();
        for (const entry of cursor) { check(entry, ['a', '1']); break; }
        live.search = '?c=3&d=4';
        check(cursor.next().value, ['d', '4']);
        check(cursor.next().done, true);
        live.searchParams.append('e', '5');
        check(cursor.next().value, ['e', '5']);

        throws(() => new URLSearchParams('a=b&'.repeat(65_537)).toString(), e => e instanceof RangeError, 'oversized params');
        "#,
    );
}

#[test]
fn url_search_params_caps_all_inputs_and_keeps_bound_append_atomic() {
    run_web_js(
        RuntimeLimits {
            entry_timeout: std::time::Duration::from_secs(2),
            ..RuntimeLimits::extended()
        },
        r#"
        const max = 65_536;
        const range = e => e instanceof RangeError;
        const items = Array(max).fill(['x', '1']);
        check(new URLSearchParams(items).size, max);
        items.push(['x', '2']);
        throws(() => new URLSearchParams(items), range);

        const record = Object.create(null);
        for (let i = 0; i < max; i++) record[`key${i}`] = '1';
        check(new URLSearchParams(record).size, max);
        record.extra = '2';
        throws(() => new URLSearchParams(record), range);

        const query = 'x=1&'.repeat(max - 1);
        const free = new URLSearchParams(query);
        free.append('last', '2');
        check(free.size, max);
        throws(() => free.append('extra', '3'), range);
        check([free.size, free.get('last'), free.get('extra')], [max, '2', null]);

        const url = new URL(`https://example.com/?${query}#section`);
        const params = url.searchParams;
        params.append('last', 'two words');
        check([params.size, url.search.endsWith('&last=two+words')], [max, true]);
        const beforeHref = url.href;
        const beforeParams = params.toString();
        throws(() => params.append('extra', '3'), range);
        check(url.href === beforeHref, true);
        check(url.searchParams === params, true);
        check(params.toString() === beforeParams, true);

        const beforeSearch = url.search;
        const overCap = 'x=2&'.repeat(max) + 'extra=3';
        for (const [key, value] of [
            ['search', `?${overCap}`],
            ['href', `https://other.example/new?${overCap}#other`],
        ]) {
            throws(() => { url[key] = value; }, range, `oversized URL.${key}`);
            check(url.href === beforeHref, true);
            check(url.search === beforeSearch, true);
            check(url.searchParams === params, true);
            check(params.size, max);
            check(params.toString() === beforeParams, true);
        }

        url.search = '?first=1&second=2';
        check([params.size, params.get('first')], [2, '1']);
        const seen = [];
        params.forEach((value, key) => {
            seen.push([key, value]);
            if (key === 'first') url.href = 'https://other.example/new?third=3&fourth=4';
        });
        check(seen, [['first', '1'], ['fourth', '4']]);
        check(url.searchParams === params, true);
        params.append('last', '5');
        check(String(params), 'third=3&fourth=4&last=5');
        check(url.href, 'https://other.example/new?third=3&fourth=4&last=5');
        "#,
    );
}

#[test]
fn interrupted_search_params_mutation_does_not_publish_uncommitted_pairs() {
    let mut rt = run_web_js(
        RuntimeLimits {
            cleanup_timeout: std::time::Duration::from_millis(100),
            ..RuntimeLimits::default()
        },
        r#"
        const url = new URL('https://example.com/?b=2&a=1');
        const params = url.searchParams;
        check(params.toString(), 'b=2&a=1');
        const sort = Array.prototype.sort;
        let sorted = false;
        "#,
    );
    let diag = rt
        .with_cleanup_context(|s| {
            eval(
                s,
                r#"
                Array.prototype.sort = function (compare) {
                    sort.call(this, compare);
                    sorted = true;
                    while (true) {}
                };
                params.sort();
                "#,
            )
            .map(|_| ())
        })
        .unwrap_err();
    assert_eq!(diag.kind, js_runtime::DiagnosticKind::Interrupted);
    assert_eq!(
        rt.evaluate_script("Array.prototype.sort = sort; `${sorted}|${url.search}|${params}`")
            .unwrap(),
        "true|?b=2&a=1|b=2&a=1"
    );
}

#[test]
fn utf8_encoding_preserves_scalar_boundaries_and_decoder_stream_state() {
    run_web_js(
        RuntimeLimits::default(),
        r#"
        const encoder = new TextEncoder();
        check([...encoder.encode('\ud800A\udc00')], [239, 191, 189, 65, 239, 191, 189]);
        const destination = new Uint8Array(7).fill(9);
        check(encoder.encodeInto('A😀界', destination.subarray(1)), { read: 3, written: 5 });
        check([...destination], [9, 65, 240, 159, 152, 128, 9]);
        check(encoder.encodeInto('😀', destination.subarray(0, 3)), { read: 0, written: 0 });
        throws(() => encoder.encodeInto('x', new Int8Array(8)), e => e instanceof TypeError);
        throws(() => new TextDecoder('latin1'), e => e instanceof RangeError);

        const decoder = new TextDecoder(' \tUTF8\n');
        const bytes = encoder.encode('\ufeff中文😀');
        check(decoder.decode(bytes.subarray(0, 1), { stream: true }), '');
        check(decoder.decode(bytes.subarray(1, 5), { stream: true }), '');
        check(decoder.decode(new DataView(bytes.buffer, 5, 4), { stream: true }), '中文');
        check(decoder.decode(bytes.subarray(9)), '😀');
        check(new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes), '\ufeff中文😀');
        check(decoder.decode(Uint8Array.of(0xed, 0xa0, 0x80, 0xe1, 0x80, 65, 0xf0)), '\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}A\u{FFFD}');

        const fatal = new TextDecoder('utf-8', { fatal: true });
        check(fatal.decode(Uint8Array.of(0xe4), { stream: true }), '');
        throws(() => fatal.decode(), e => e instanceof TypeError);
        check(fatal.decode(encoder.encode('prefix'), { stream: true }), 'prefix');
        throws(() => fatal.decode(Uint8Array.of(0xff), { stream: true }), e => e instanceof TypeError);
        check(fatal.decode(encoder.encode('\ufeffnew stream')), 'new stream');
        throws(() => decoder.decode({ buffer: bytes.buffer, byteLength: 4 }), e => e instanceof TypeError);
        const shared = new Uint8Array(new SharedArrayBuffer(4));
        shared.set([0, 65, 66, 0]);
        check(decoder.decode(shared.subarray(1, 3)), 'AB');
        const detached = Uint8Array.of(65);
        detached.buffer.transfer();
        check(decoder.decode(detached), '');
        "#,
    );
}

#[test]
fn text_decoder_decodes_multi_megabyte_utf8_within_tight_heap_and_turn_budget() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 64 * 1024 * 1024,
        entry_timeout: std::time::Duration::from_millis(100),
        ..RuntimeLimits::standard()
    })
    .unwrap();
    let repeats = 900_000;
    let raw = "abcde界😀\n".repeat(repeats);
    runtime
        .with_context(|s| {
            let ta = alloc_bytes(s, raw.as_bytes())?;
            let global = s.get_current_context().global(s);
            set_prop(s, global, "largeUtf8", ta.into())
        })
        .unwrap();
    let summary = runtime
        .evaluate_script("const d = new TextDecoder().decode(globalThis.largeUtf8); `${d.length}:${d.slice(0, 9)}:${d.slice(-9)}`")
        .expect("multi-megabyte UTF-8 decode must fit the managed heap and entry budget");
    assert_eq!(summary, format!("{}:abcde界😀\n:abcde界😀\n", repeats * 9));
}

#[test]
fn dom_exception_events_and_abort_primitives_follow_web_contracts() {
    run_web_js(
        RuntimeLimits::default(),
        r#"
        // DOMException inheritance, prototype getters, and key legacy codes.
        const abortErr = new DOMException('cancelled', 'AbortError');
        check([abortErr instanceof Error, abortErr instanceof DOMException, abortErr.name, abortErr.code], [true, true, 'AbortError', 20]);
        check(new DOMException('', 'CustomUnknownError').code, 0);
        for (const prop of ['name', 'message', 'code']) {
            check(typeof Object.getOwnPropertyDescriptor(DOMException.prototype, prop)?.get, 'function');
        }

        // Event cancelable/non-cancelable and CustomEvent detail.
        const ev = new Event('ping', { cancelable: true });
        ev.preventDefault();
        const plain = new Event('plain');
        plain.preventDefault();
        check([ev.defaultPrevented, plain.defaultPrevented], [true, false]);
        const ce = new CustomEvent('custom', { detail: { n: 42 } });
        check([ce instanceof Event, ce.detail, new CustomEvent('x').detail], [true, { n: 42 }, null]);

        // EventTarget: dedup, capture distinction, snapshot order, once, passive, stopImmediatePropagation, handleEvent.
        const target = new EventTarget();
        const log = [];
        const added = () => log.push('added');
        const fn1 = e => {
            log.push(`fn1:${e.target === target}:${e.currentTarget === target}:${e.eventPhase}`);
            target.removeEventListener('tick', fn2);
            target.addEventListener('tick', added);
        };
        const fn2 = () => log.push('fn2-removed');
        const fn3 = { handleEvent(e) { log.push(`obj:${e.detail}`); e.preventDefault(); } };
        target.addEventListener('tick', fn1);
        target.addEventListener('tick', fn1);
        target.addEventListener('tick', fn1, true);
        target.addEventListener('tick', fn2);
        target.addEventListener('tick', fn3, { once: true });
        const dispatched = new CustomEvent('tick', { detail: 'ok', cancelable: true });
        check(target.dispatchEvent(dispatched), false);
        check([dispatched.currentTarget, dispatched.eventPhase], [null, 0]);
        check(log, ['fn1:true:true:2', 'fn1:true:true:2', 'obj:ok']);
        log.length = 0;
        target.dispatchEvent(new Event('tick'));
        check(log, ['fn1:true:true:2', 'fn1:true:true:2', 'added']);

        const t2 = new EventTarget();
        const log2 = [];
        t2.addEventListener('stop', e => { e.preventDefault(); log2.push(`passive:${e.defaultPrevented}`); }, { passive: true });
        t2.addEventListener('stop', e => { e.stopImmediatePropagation(); log2.push('stop-here'); });
        t2.addEventListener('stop', () => log2.push('never'));
        check(t2.dispatchEvent(new Event('stop', { cancelable: true })), true);
        check(log2, ['passive:false', 'stop-here']);

        // AbortController, AbortSignal, { signal } auto-removal, falsy reasons, AbortSignal.any, AbortSignal.timeout.
        throws(() => new AbortSignal(), e => e instanceof TypeError, 'direct AbortSignal ctor');
        const ac = new AbortController();
        ac.signal.throwIfAborted();
        const t3 = new EventTarget();
        let hits = 0;
        t3.addEventListener('go', () => { hits++; }, { signal: ac.signal });
        t3.dispatchEvent(new Event('go'));
        const abortLog = [];
        ac.signal.onabort = () => abortLog.push('onabort');
        ac.signal.addEventListener('abort', () => abortLog.push('listener'));
        ac.abort();
        ac.abort('ignored-second');
        check(abortLog, ['onabort', 'listener']);
        check([ac.signal.aborted, ac.signal.reason instanceof DOMException, ac.signal.reason.name], [true, true, 'AbortError']);
        throws(() => ac.signal.throwIfAborted(), e => e === ac.signal.reason);
        t3.addEventListener('go', () => { hits += 100; }, { signal: ac.signal });
        t3.dispatchEvent(new Event('go'));
        check(hits, 1);

        for (const custom of [null, 0, '', { why: 7 }]) {
            const c = new AbortController();
            c.abort(custom);
            check(c.signal.reason === custom && AbortSignal.abort(custom).reason === custom, true);
            throws(() => c.signal.throwIfAborted(), e => e === custom);
        }

        const combined = AbortSignal.any([new AbortController().signal, AbortSignal.abort('first'), AbortSignal.abort('second')]);
        check([combined.aborted, combined.reason], [true, 'first']);
        const c1 = new AbortController(), c2 = new AbortController();
        const anyLive = AbortSignal.any([c1.signal, c2.signal]);
        const anyEvents = [];
        anyLive.addEventListener('abort', () => anyEvents.push(anyLive.reason));
        c2.abort('c2-won');
        c1.abort('c1-late');
        check([anyLive.reason, anyEvents], ['c2-won', ['c2-won']]);

        throws(() => AbortSignal.timeout(10), e => e instanceof DOMException && e.name === 'NotSupportedError' && e.code === 9);
        for (const bad of [-1, NaN, 10n, 0x1_0000_0000]) {
            throws(() => AbortSignal.timeout(bad), e => e instanceof RangeError || e instanceof TypeError);
        }
        "#,
    );
}

#[test]
fn abort_signal_any_collects_unobserved_dependents_and_retains_observed_listeners() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        // V8 retains WeakRef targets until the checkpoint; all 6000 are initially
        // live in the managed partition rather than sharing the entire reservation.
        memory_limit_bytes: 48 * 1024 * 1024,
        ..RuntimeLimits::standard()
    })
    .unwrap();
    runtime
        .with_context(|s| {
            eval(s, r#"
                globalThis.longLived = new AbortController();
                for (let i = 0; i < 6000; i++) AbortSignal.any([globalThis.longLived.signal]);
                globalThis.observedFired = [];
                (() => {
                    const dep = AbortSignal.any([globalThis.longLived.signal]);
                    dep.addEventListener('abort', () => globalThis.observedFired.push(`listener:${dep.reason}`));
                    const depOnAbort = AbortSignal.any([globalThis.longLived.signal]);
                    depOnAbort.onabort = () => globalThis.observedFired.push(`onabort:${depOnAbort.reason}`);
                    const nested = AbortSignal.any([AbortSignal.any([globalThis.longLived.signal])]);
                    nested.addEventListener('abort', () => globalThis.observedFired.push(`nested:${nested.reason}`));
                })();
                "#).map(|_| ())
        })
        .unwrap();
    assert!(runtime.pump_jobs().diagnostics.is_empty());
    runtime
        .with_context(|s| {
            s.low_memory_notification();
            eval(s, r#"
                globalThis.longLived.abort('still-reachable');
                const expected = JSON.stringify(['listener:still-reachable', 'onabort:still-reachable', 'nested:still-reachable']);
                if (JSON.stringify(globalThis.observedFired) !== expected) throw Error(JSON.stringify(globalThis.observedFired));
                "#).map(|_| ())
        })
        .unwrap();
    assert!(
        runtime.memory_usage_bytes() < 4 * 1024 * 1024,
        "unexpected heap growth: {} bytes",
        runtime.memory_usage_bytes(),
    );
}

#[test]
fn crypto_get_random_values_enforces_buffer_bounds_and_preserves_subview_sentinels() {
    run_web_js(
        RuntimeLimits {
            memory_limit_bytes: 16 * 1024 * 1024,
            ..RuntimeLimits::standard()
        },
        r#"
        check(['subtle' in crypto, Object.getOwnPropertyDescriptor(crypto, 'getRandomValues')?.writable, Object.getOwnPropertyDescriptor(crypto, 'randomUUID')?.writable], [false, false, false]);

        for (const Ctor of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, BigInt64Array, BigUint64Array]) {
            const view = new Ctor(4);
            if (crypto.getRandomValues(view) !== view) throw Error(`identity mismatch for ${Ctor.name}`);
        }

        // Exact 65,536-byte subview succeeds without touching prefix/suffix sentinels.
        const backing = new Uint8Array(4 + 65536 + 4).fill(0xAA);
        const subview = backing.subarray(4, 4 + 65536);
        if (crypto.getRandomValues(subview) !== subview) throw Error('subview identity changed');
        for (let i = 0; i < 4; i++) {
            if (backing[i] !== 0xAA || backing[4 + 65536 + i] !== 0xAA) throw Error(`sentinel corrupted at ${i}`);
        }
        if (!subview.subarray(0, 64).some(b => b !== 0xAA)) throw Error('65,536-byte view not filled');

        throws(() => crypto.getRandomValues(new Uint8Array(65537)), e => e instanceof DOMException && e.name === 'QuotaExceededError' && e.code === 22);
        for (const bad of [new Float32Array(4), new Float64Array(4), new DataView(new ArrayBuffer(16))]) {
            throws(() => crypto.getRandomValues(bad), e => e instanceof DOMException && e.name === 'TypeMismatchError' && e.code === 17);
        }
        for (const bad of [undefined, null, {}, new ArrayBuffer(16), new Uint8Array(new ArrayBuffer(16, { maxByteLength: 32 }))]) {
            throws(() => crypto.getRandomValues(bad), e => e instanceof TypeError);
        }
        if (typeof SharedArrayBuffer === 'function') {
            throws(() => crypto.getRandomValues(new Uint8Array(new SharedArrayBuffer(16))), e => e instanceof TypeError);
        }
        if (typeof ArrayBuffer.prototype.transfer === 'function') {
            const ab = new ArrayBuffer(16);
            const detached = new Uint8Array(ab);
            ab.transfer();
            throws(() => crypto.getRandomValues(detached), e => e instanceof TypeError);
        }
        "#,
    );
}

#[test]
fn crypto_rejects_immutable_views_even_when_empty_without_blocking_reads() {
    const CHILD: &str = "ZGUI_RUNTIME_IMMUTABLE_BUFFER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "web_globals::crypto_rejects_immutable_views_even_when_empty_without_blocking_reads"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // Keep the experimental V8 feature out of the process-wide default flags.
    v8::V8::set_flags_from_string("--js-immutable-arraybuffer");
    let mut rt = run_web_js(
        RuntimeLimits::default(),
        r#"
        globalThis.input = new TextEncoder().encode('hello').buffer.transferToImmutable();
        for (const size of [0, 5]) {
            throws(() => crypto.getRandomValues(new Uint8Array(input, 0, size)),
                e => e instanceof TypeError && e.message.includes('immutable'));
        }
        check(new TextDecoder().decode(input), 'hello');
        "#,
    );
    rt.with_context(|s| {
        use js_runtime::{
            v8::{ArrayBuffer, Local, Uint8Array},
            v8_helpers::{read_buffer_bytes, read_uint8_array, read_view_bytes},
        };
        let buffer = Local::<ArrayBuffer>::try_from(eval(s, "input")?).unwrap();
        let view = Local::<Uint8Array>::try_from(eval(s, "new Uint8Array(input)")?).unwrap();
        assert_eq!(read_buffer_bytes(s, buffer, 5, "input")?, b"hello");
        assert_eq!(read_uint8_array(s, view, 5, "input")?, b"hello");
        assert_eq!(read_view_bytes(s, view.into(), 5, "input")?, b"hello");
        Ok(())
    })
    .unwrap();
}

#[test]
fn crypto_deterministic_splitmix64_matches_pinned_vectors_and_default_uses_os_csprng() {
    // 1. Default runtime uses OS CSPRNG (two fresh runtimes produce distinct valid v4 UUIDs).
    let mut live_a = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let mut live_b = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let uuid_a = live_a.evaluate_script("crypto.randomUUID()").unwrap();
    let uuid_b = live_b.evaluate_script("crypto.randomUUID()").unwrap();
    assert_ne!(
        uuid_a, uuid_b,
        "OS CSPRNG must not repeat across independent live runtimes"
    );
    let valid_v4 = |s: &str| {
        s.len() == 36
            && s.as_bytes()[8] == b'-'
            && s.as_bytes()[13] == b'-'
            && s.as_bytes()[14] == b'4'
            && s.as_bytes()[18] == b'-'
            && matches!(s.as_bytes()[19], b'8' | b'9' | b'a' | b'b')
            && s.as_bytes()[23] == b'-'
            && s.bytes().enumerate().all(|(i, b)| {
                matches!(i, 8 | 13 | 18 | 23) || matches!(b, b'0'..=b'9' | b'a'..=b'f')
            })
    };
    assert!(valid_v4(&uuid_a), "invalid v4 UUID: {uuid_a}");
    assert!(valid_v4(&uuid_b), "invalid v4 UUID: {uuid_b}");

    // 2. Canonical deterministic splitmix64-v1 pinned test vectors.
    let mut det = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let state = std::rc::Rc::new(std::cell::Cell::new(42u64 ^ js_runtime::CRYPTO_STREAM_TAG));
    det.with_context(|s| {
        js_runtime::set_deterministic_crypto(s, state)?;
        eval(
            s,
            r#"
            const b3 = crypto.getRandomValues(new Uint8Array(3));
            const empty = new Uint8Array(0);
            if (crypto.getRandomValues(empty) !== empty) throw Error('empty identity');
            const b10 = crypto.getRandomValues(new Uint8Array(10));
            const uuid = crypto.randomUUID();
            const actual = JSON.stringify({ b3: [...b3], b10: [...b10], uuid });
            const expected = JSON.stringify({
                b3: [69, 201, 20],
                b10: [221, 79, 254, 90, 229, 172, 38, 68, 147, 123],
                uuid: '7fd11a1c-423b-4fa7-a058-2662b94b2209',
            });
            if (actual !== expected) throw Error(`${actual} != ${expected}`);
            "#,
        )
        .map(|_| ())
    })
    .unwrap();
}

#[test]
fn abort_timeout_scheduler_settles_only_when_the_host_fires() {
    use js_runtime::{
        register_teardown_hook, set_abort_timeout_scheduler,
        v8::{Global, Local},
    };
    use std::{cell::RefCell, rc::Rc};

    let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let scheduled = Rc::new(RefCell::new(None));
    runtime
        .with_context(|s| {
            let calls = Rc::clone(&scheduled);
            set_abort_timeout_scheduler(s, move |s, callback, millis| {
                *calls.borrow_mut() = Some((millis, Global::new(s, callback)));
                Ok(())
            })?;
            let clear = Rc::clone(&scheduled);
            register_teardown_hook(s, move || {
                clear.borrow_mut().take();
            })
        })
        .unwrap();
    assert_eq!(
        runtime
            .evaluate_script("globalThis.signal = AbortSignal.timeout(17); String(signal.aborted)")
            .unwrap(),
        "false"
    );
    runtime
        .with_context(|s| {
            let (millis, callback) = scheduled.borrow_mut().take().unwrap();
            assert_eq!(millis, 17.0);
            let callback = Local::new(s, &callback);
            let recv = v8::undefined(s);
            callback
                .call(s, recv.into(), &[])
                .ok_or(js_runtime::PendingException)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        runtime.evaluate_script("signal.reason.name").unwrap(),
        "TimeoutError"
    );
}
