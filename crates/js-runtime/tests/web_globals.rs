use js_runtime::{JsRuntime, RuntimeLimits};

#[test]
fn url_and_search_params_follow_whatwg_mutation_rules() {
    let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                const check = (actual, expected) => {
                    if (JSON.stringify(actual) !== JSON.stringify(expected))
                        throw Error(`${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
                };
                const url = new URL('../a?z=1&n=two%20words&z=2#', 'HTTPS://u:p@bücher.example:443/dir/x');
                const params = url.searchParams;
                check(url.href, 'https://u:p@xn--bcher-kva.example/a?z=1&n=two%20words&z=2#');
                check([url.origin, url.protocol, url.username, url.password, url.host, url.hostname,
                       url.port, url.pathname, url.search, url.hash],
                      ['https://xn--bcher-kva.example', 'https:', 'u', 'p', 'xn--bcher-kva.example',
                       'xn--bcher-kva.example', '', '/a', '?z=1&n=two%20words&z=2', '']);
                params.delete('z', '1');
                params.append('n', '✓');
                params.sort();
                check([...params], [['n', 'two words'], ['n', '✓'], ['z', '2']]);
                check(params.getAll('n'), ['two words', '✓']);
                check([params.get('missing'), params.has('n', '✓'), params.size], [null, true, 3]);
                check(url.search, '?n=two+words&n=%E2%9C%93&z=2');
                url.search = '?a=1&a=2';
                check(url.searchParams === params, true);
                params.set('a', '3');
                check([...params.keys()], ['a']);
                check([...params.values()], ['3']);
                const calls = [];
                params.forEach((value, key, list) => calls.push([key, value, list === params]));
                check(calls, [['a', '3', true]]);
                url.host = 'example.org:8443';
                url.pathname = '/a b';
                url.hash = 'a b';
                check(url.toJSON(), 'https://u:p@example.org:8443/a%20b?a=3#a%20b');
                url.href = 'data:text/plain,hello';
                check([url.toString(), url.origin, params.size], ['data:text/plain,hello', 'null', 0]);
                check([URL.canParse('bad'), URL.canParse('bad', 'https://example.com'),
                       URL.canParse('https://example.com', 'bad')], [false, true, false]);
                check(String(new URLSearchParams({ x: 'a + b', y: '\ud800' })), 'x=a+%2B+b&y=%EF%BF%BD');
                check(String(new URLSearchParams([['a', '1'], ['a', '2']])), 'a=1&a=2');
                const live = new URL('https://example.com/?a=1&b=2');
                const cursor = live.searchParams.entries();
                for (const entry of cursor) { check(entry, ['a', '1']); break; }
                live.search = '?c=3&d=4';
                check(cursor.next().value, ['d', '4']);
                check(cursor.next().done, true);
                live.searchParams.append('e', '5');
                check(cursor.next().value, ['e', '5']);
                check(URL.parse('x', live).href, 'https://example.com/x');
                check(URL.parse('x'), null);
                "#,
            )
        })
        .unwrap();
}

#[test]
fn url_search_params_serialization_rejects_an_oversized_array() {
    let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let name = runtime
        .with_context(|ctx| {
            ctx.eval::<String, _>(
                r#"
                const pairs = new URLSearchParams('a=b&'.repeat(65_537));
                try { pairs.toString(); 'unbounded'; }
                catch (error) { error.name; }
                "#,
            )
        })
        .unwrap();
    assert_eq!(name, "RangeError");
}

#[test]
fn utf8_encoding_preserves_scalar_boundaries_and_decoder_stream_state() {
    let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                const check = (actual, expected) => {
                    if (JSON.stringify(actual) !== JSON.stringify(expected))
                        throw Error(`${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
                };
                const throws = (fn, kind) => {
                    try { fn(); } catch (e) { if (e instanceof kind) return; throw e; }
                    throw Error(`Expected ${kind.name}`);
                };
                const encoder = new TextEncoder();
                check(encoder.encoding, 'utf-8');
                check([...encoder.encode('\ud800A\udc00')], [239, 191, 189, 65, 239, 191, 189]);
                const destination = new Uint8Array(7).fill(9);
                check(encoder.encodeInto('A😀界', destination.subarray(1)), {read: 3, written: 5});
                check([...destination], [9, 65, 240, 159, 152, 128, 9]);
                check(encoder.encodeInto('😀', destination.subarray(0, 3)), {read: 0, written: 0});
                throws(() => encoder.encodeInto('x', new Int8Array(8)), TypeError);
                throws(() => new TextDecoder('latin1'), RangeError);
                const decoder = new TextDecoder(' \tUTF8\n');
                check([decoder.encoding, decoder.fatal, decoder.ignoreBOM], ['utf-8', false, false]);
                const bytes = encoder.encode('\ufeff中文😀');
                check(decoder.decode(bytes.subarray(0, 1), {stream: true}), '');
                check(decoder.decode(bytes.subarray(1, 5), {stream: true}), '');
                check(decoder.decode(new DataView(bytes.buffer, 5, 4), {stream: true}), '中文');
                check(decoder.decode(bytes.subarray(9)), '😀');
                check(decoder.decode(bytes.buffer), '中文😀');
                check(new TextDecoder('utf-8', {ignoreBOM: true}).decode(bytes), '\ufeff中文😀');
                check(decoder.decode(Uint8Array.of(0xed, 0xa0, 0x80, 0xe1, 0x80, 65, 0xf0)), '����A�');
                const fatal = new TextDecoder('utf-8', {fatal: true});
                check(fatal.decode(Uint8Array.of(0xe4), {stream: true}), '');
                throws(() => fatal.decode(), TypeError);
                check(fatal.decode(encoder.encode('ok')), 'ok');
                check(fatal.decode(encoder.encode('prefix'), {stream: true}), 'prefix');
                throws(() => fatal.decode(Uint8Array.of(0xff), {stream: true}), TypeError);
                check(fatal.decode(encoder.encode('\ufeffnew stream')), 'new stream');
                throws(() => decoder.decode({ buffer: bytes.buffer, byteLength: 4 }), TypeError);
                "#,
            )
        })
        .unwrap();
}

#[test]
fn text_decoder_decodes_multi_megabyte_utf8_within_tight_heap_and_turn_budget() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 36 * 1024 * 1024,
        entry_timeout: std::time::Duration::from_millis(100),
        ..RuntimeLimits::standard()
    })
    .unwrap();
    let unit = "abcde界😀\n"; // 13 UTF-8 bytes, 9 UTF-16 code units
    let repeats = 900_000; // ~11.7 MiB UTF-8
    let raw = unit.repeat(repeats);
    runtime
        .with_context(|ctx| {
            let ta = js_runtime::alloc_bytes(&ctx, raw.as_bytes())?;
            ctx.globals().set("largeUtf8", ta)?;
            Ok(())
        })
        .unwrap();
    let summary = runtime
        .evaluate_script(
            r#"
            const decoded = new TextDecoder().decode(globalThis.largeUtf8);
            `${decoded.length}:${decoded.slice(0, 9)}:${decoded.slice(-9)}`
            "#,
        )
        .expect("11.7 MiB UTF-8 decode must fit inside 36 MiB heap and 100 ms turn");
    assert_eq!(summary, format!("{}:abcde界😀\n:abcde界😀\n", repeats * 9));
}

#[test]
fn dom_exception_events_and_abort_primitives_follow_web_contracts() {
    let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                const check = (actual, expected) => {
                    if (JSON.stringify(actual) !== JSON.stringify(expected))
                        throw Error(`${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
                };
                const throws = (fn, predicate, label) => {
                    try { fn(); } catch (e) { if (predicate(e)) return; throw e; }
                    throw Error(`Expected throw: ${label}`);
                };

                // DOMException defaults, error inheritance, prototype getters, and legacy codes.
                const defErr = new DOMException();
                check([defErr instanceof Error, defErr instanceof DOMException, defErr.name, defErr.message, defErr.code],
                      [true, true, 'Error', '', 0]);
                const abortErr = new DOMException('cancelled', 'AbortError');
                check([abortErr.name, abortErr.message, abortErr.code, DOMException.ABORT_ERR],
                      ['AbortError', 'cancelled', 20, 20]);
                check([
                    new DOMException('', 'NotSupportedError').code,
                    new DOMException('', 'TypeMismatchError').code,
                    new DOMException('', 'QuotaExceededError').code,
                    new DOMException('', 'TimeoutError').code,
                    new DOMException('', 'CustomUnknownError').code,
                ], [9, 17, 22, 23, 0]);
                check([
                    DOMException.NOT_SUPPORTED_ERR,
                    DOMException.TYPE_MISMATCH_ERR,
                    DOMException.ABORT_ERR,
                    DOMException.QUOTA_EXCEEDED_ERR,
                    DOMException.TIMEOUT_ERR,
                ], [9, 17, 20, 22, 23]);
                check(typeof Object.getOwnPropertyDescriptor(DOMException.prototype, 'name')?.get, 'function');
                check(typeof Object.getOwnPropertyDescriptor(DOMException.prototype, 'message')?.get, 'function');
                check(typeof Object.getOwnPropertyDescriptor(DOMException.prototype, 'code')?.get, 'function');

                // Event and CustomEvent contracts.
                const ev = new Event('ping', { bubbles: true, cancelable: true, composed: true });
                check([ev.type, ev.bubbles, ev.cancelable, ev.composed, ev.defaultPrevented, ev.isTrusted, ev.target, ev.currentTarget, ev.eventPhase],
                      ['ping', true, true, true, false, false, null, null, 0]);
                ev.preventDefault();
                check(ev.defaultPrevented, true);
                const nonCancelable = new Event('plain');
                nonCancelable.preventDefault();
                check([nonCancelable.defaultPrevented, nonCancelable.bubbles, nonCancelable.cancelable, nonCancelable.composed],
                      [false, false, false, false]);
                const ceDefault = new CustomEvent('custom');
                check(ceDefault.detail, null);
                const ce = new CustomEvent('custom', { detail: { n: 42 }, cancelable: true });
                check([ce.type, ce.detail, ce.cancelable, ce instanceof Event, ce instanceof CustomEvent],
                      ['custom', { n: 42 }, true, true, true]);

                // EventTarget: deduplication, snapshot order, once, passive, stopImmediatePropagation, { signal }, handleEvent.
                const target = new EventTarget();
                const log = [];
                const addedDuringDispatch = () => log.push('added-during-dispatch');
                const fn1 = e => {
                    log.push(`fn1:${e.type}:${e.target === target}:${e.currentTarget === target}:${e.eventPhase}`);
                    target.removeEventListener('tick', fn2);
                    target.addEventListener('tick', addedDuringDispatch);
                };
                const fn2 = () => log.push('fn2-should-not-run');
                const fn3 = { handleEvent(e) { log.push(`obj:${e.detail}`); e.preventDefault(); } };
                target.addEventListener('tick', fn1);
                target.addEventListener('tick', fn1); // duplicate ignored
                target.addEventListener('tick', fn1, true); // distinct capture flag
                target.addEventListener('tick', fn2);
                target.addEventListener('tick', fn3, { once: true });
                const dispatched = new CustomEvent('tick', { detail: 'ok', cancelable: true });
                const notCanceled = target.dispatchEvent(dispatched);
                check(notCanceled, false);
                check(dispatched.target === target && dispatched.currentTarget === null && dispatched.eventPhase === 0, true);
                check(log, [
                    'fn1:tick:true:true:2',
                    'fn1:tick:true:true:2',
                    'obj:ok',
                ]);
                // Second dispatch: once listener removed, newly added listener now runs.
                log.length = 0;
                target.dispatchEvent(new Event('tick'));
                check(log, [
                    'fn1:tick:true:true:2',
                    'fn1:tick:true:true:2',
                    'added-during-dispatch',
                ]);
                // Passive listener cannot preventDefault; stopImmediatePropagation halts remaining listeners.
                const t2 = new EventTarget();
                const log2 = [];
                t2.addEventListener('stop', e => { e.preventDefault(); log2.push(`passive:${e.defaultPrevented}`); }, { passive: true });
                t2.addEventListener('stop', e => { e.stopImmediatePropagation(); log2.push('stop-here'); });
                t2.addEventListener('stop', () => { log2.push('never'); });
                const eStop = new Event('stop', { cancelable: true });
                check(t2.dispatchEvent(eStop), true);
                check(log2, ['passive:false', 'stop-here']);

                // AbortController & AbortSignal.
                throws(() => new AbortSignal(), e => e instanceof TypeError, 'direct AbortSignal ctor');
                const ac = new AbortController();
                check([ac.signal instanceof EventTarget, ac.signal instanceof AbortSignal, ac.signal.aborted, ac.signal.reason],
                      [true, true, false, undefined]);
                ac.signal.throwIfAborted();

                // EventTarget { signal } auto-removal and pre-aborted skip.
                const t3 = new EventTarget();
                let t3Hits = 0;
                t3.addEventListener('go', () => { t3Hits++; }, { signal: ac.signal });
                t3.dispatchEvent(new Event('go'));
                check(t3Hits, 1);

                const abortLog = [];
                ac.signal.onabort = () => abortLog.push('onabort');
                ac.signal.addEventListener('abort', () => abortLog.push('listener'));
                ac.abort();
                ac.abort('ignored-second');
                check(abortLog, ['onabort', 'listener']);
                check([ac.signal.aborted, ac.signal.reason instanceof DOMException, ac.signal.reason instanceof Error, ac.signal.reason.name],
                      [true, true, true, 'AbortError']);
                throws(() => ac.signal.throwIfAborted(), e => e === ac.signal.reason, 'throwIfAborted default');
                t3.dispatchEvent(new Event('go'));
                check(t3Hits, 1); // listener was removed on abort
                t3.addEventListener('go', () => { t3Hits += 100; }, { signal: ac.signal });
                t3.dispatchEvent(new Event('go'));
                check(t3Hits, 1); // pre-aborted signal skips registration

                // Custom abort reasons including falsy values (null, 0, '').
                for (const custom of [null, 0, '', 'custom-stop', { why: 7 }]) {
                    const c = new AbortController();
                    c.abort(custom);
                    check(c.signal.aborted, true);
                    check(c.signal.reason === custom, true);
                    throws(() => c.signal.throwIfAborted(), e => e === custom, 'custom throwIfAborted');
                    const s = AbortSignal.abort(custom);
                    check(s.aborted && s.reason === custom, true);
                }
                const defaultStaticAbort = AbortSignal.abort();
                check([defaultStaticAbort.aborted, defaultStaticAbort.reason instanceof DOMException, defaultStaticAbort.reason.name],
                      [true, true, 'AbortError']);

                // AbortSignal.any: short-circuit on first already-aborted, otherwise abort once on first input abort.
                const sA = AbortSignal.abort('first-reason');
                const sB = AbortSignal.abort('second-reason');
                const combinedAlready = AbortSignal.any([new AbortController().signal, sA, sB]);
                check([combinedAlready.aborted, combinedAlready.reason], [true, 'first-reason']);

                const c1 = new AbortController();
                const c2 = new AbortController();
                const anyLive = AbortSignal.any([c1.signal, c2.signal]);
                const anyEvents = [];
                anyLive.addEventListener('abort', () => anyEvents.push(anyLive.reason));
                c2.abort('c2-won');
                c1.abort('c1-late');
                check([anyLive.aborted, anyLive.reason, anyEvents], [true, 'c2-won', ['c2-won']]);

                // Worker/timerless AbortSignal.timeout throws NotSupportedError DOMException; invalid ms throws RangeError/TypeError.
                throws(() => AbortSignal.timeout(10), e => e instanceof DOMException && e.name === 'NotSupportedError' && e.code === 9, 'timerless timeout');
                throws(() => AbortSignal.timeout(-1), e => e instanceof RangeError || e instanceof TypeError, 'negative timeout');
                throws(() => AbortSignal.timeout(NaN), e => e instanceof RangeError || e instanceof TypeError, 'NaN timeout');
                throws(() => AbortSignal.timeout(10n), e => e instanceof TypeError, 'BigInt timeout');
                throws(() => AbortSignal.timeout(0x1_0000_0000), e => e instanceof RangeError || e instanceof TypeError, 'u32 overflow timeout');
                "#,
            )
        })
        .unwrap();
}

#[test]
fn abort_signal_any_collects_unobserved_dependents_and_retains_observed_listeners() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 16 * 1024 * 1024,
        ..RuntimeLimits::standard()
    })
    .unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                globalThis.longLived = new AbortController();
                // Create thousands of unobserved dependent signals on a long-lived source.
                for (let i = 0; i < 6000; i++) {
                    AbortSignal.any([globalThis.longLived.signal]);
                }
                // Create observed dependent signals (via addEventListener, onabort, and nested any),
                // drop local refs, force GC, then abort source.
                globalThis.observedFired = [];
                (() => {
                    const dep = AbortSignal.any([globalThis.longLived.signal]);
                    dep.addEventListener('abort', () => {
                        globalThis.observedFired.push(`listener:${dep.reason}`);
                    });
                    const depOnAbort = AbortSignal.any([globalThis.longLived.signal]);
                    depOnAbort.onabort = () => {
                        globalThis.observedFired.push(`onabort:${depOnAbort.reason}`);
                    };
                    const nested = AbortSignal.any([AbortSignal.any([globalThis.longLived.signal])]);
                    nested.addEventListener('abort', () => {
                        globalThis.observedFired.push(`nested:${nested.reason}`);
                    });
                })();
                "#,
            )?;
            ctx.run_gc();
            ctx.eval::<(), _>(
                r#"
                globalThis.longLived.abort('still-reachable');
                const expected = JSON.stringify([
                    'listener:still-reachable',
                    'onabort:still-reachable',
                    'nested:still-reachable',
                ]);
                if (JSON.stringify(globalThis.observedFired) !== expected) {
                    throw Error(`observed dependent signal lost: ${JSON.stringify(globalThis.observedFired)}`);
                }
                "#,
            )
        })
        .unwrap();
    // Heap must remain well below the 16 MiB cap after 6,000 unobserved dependent creations.
    assert!(
        runtime.memory_usage_bytes() < 4 * 1024 * 1024,
        "unexpected heap growth from unobserved AbortSignal.any dependents: {} bytes",
        runtime.memory_usage_bytes(),
    );
}

#[test]
fn crypto_get_random_values_enforces_buffer_bounds_and_preserves_subview_sentinels() {
    let mut runtime = JsRuntime::new(RuntimeLimits {
        memory_limit_bytes: 16 * 1024 * 1024,
        ..RuntimeLimits::standard()
    })
    .unwrap();
    runtime
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                const check = (actual, expected) => {
                    if (JSON.stringify(actual) !== JSON.stringify(expected))
                        throw Error(`${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
                };
                const throws = (fn, predicate, label) => {
                    try { fn(); } catch (e) { if (predicate(e)) return; throw e; }
                    throw Error(`Expected throw: ${label}`);
                };

                // crypto shape: no subtle, non-writable methods.
                check('subtle' in crypto, false);
                check(crypto.subtle, undefined);
                check(Object.getOwnPropertyDescriptor(crypto, 'getRandomValues')?.writable, false);
                check(Object.getOwnPropertyDescriptor(crypto, 'randomUUID')?.writable, false);

                // All 9 integer/BigInt TypedArray kinds succeed and return same view identity.
                for (const Ctor of [
                    Int8Array, Uint8Array, Uint8ClampedArray,
                    Int16Array, Uint16Array,
                    Int32Array, Uint32Array,
                    BigInt64Array, BigUint64Array,
                ]) {
                    const view = new Ctor(4);
                    const returned = crypto.getRandomValues(view);
                    if (returned !== view) throw Error(`identity mismatch for ${Ctor.name}`);
                }

                // Exact 65,536-byte subview succeeds without touching prefix/suffix sentinels.
                const backing = new Uint8Array(4 + 65536 + 4);
                backing.fill(0xAA);
                const subview = backing.subarray(4, 4 + 65536);
                const ret = crypto.getRandomValues(subview);
                if (ret !== subview) throw Error('subview identity changed');
                for (let i = 0; i < 4; i++) {
                    if (backing[i] !== 0xAA) throw Error(`prefix sentinel corrupted at ${i}`);
                    if (backing[4 + 65536 + i] !== 0xAA) throw Error(`suffix sentinel corrupted at ${i}`);
                }
                let nonSentinel = 0;
                for (let i = 0; i < 64; i++) {
                    if (subview[i] !== 0xAA) nonSentinel++;
                }
                if (nonSentinel === 0) throw Error('65,536-byte view was not filled');

                // 65,537 bytes throws QuotaExceededError DOMException.
                throws(
                    () => crypto.getRandomValues(new Uint8Array(65537)),
                    e => e instanceof DOMException && e.name === 'QuotaExceededError' && e.code === 22,
                    '65537 QuotaExceededError',
                );

                // Float views and DataView throw TypeMismatchError DOMException.
                for (const bad of [
                    new Float32Array(4),
                    new Float64Array(4),
                    new DataView(new ArrayBuffer(16)),
                ]) {
                    throws(
                        () => crypto.getRandomValues(bad),
                        e => e instanceof DOMException && e.name === 'TypeMismatchError' && e.code === 17,
                        `${bad.constructor.name} TypeMismatchError`,
                    );
                }

                // Non-views, resizable ArrayBuffer, detached ArrayBuffer, and SharedArrayBuffer throw TypeError.
                for (const bad of [
                    undefined,
                    null,
                    {},
                    new ArrayBuffer(16),
                    new Uint8Array(new ArrayBuffer(16, { maxByteLength: 32 })),
                ]) {
                    throws(() => crypto.getRandomValues(bad), e => e instanceof TypeError, 'non-view/resizable TypeError');
                }
                if (typeof SharedArrayBuffer === 'function') {
                    throws(
                        () => crypto.getRandomValues(new Uint8Array(new SharedArrayBuffer(16))),
                        e => e instanceof TypeError,
                        'SharedArrayBuffer TypeError',
                    );
                }
                if (typeof ArrayBuffer.prototype.transfer === 'function') {
                    const ab = new ArrayBuffer(16);
                    const detachedView = new Uint8Array(ab);
                    ab.transfer();
                    throws(
                        () => crypto.getRandomValues(detachedView),
                        e => e instanceof TypeError,
                        'detached ArrayBuffer TypeError',
                    );
                }
                "#,
            )
        })
        .unwrap();
}

#[test]
fn crypto_deterministic_splitmix64_matches_pinned_vectors_and_default_uses_os_csprng() {
    // 1. Default runtime uses OS CSPRNG (two fresh runtimes produce distinct valid v4 UUIDs).
    let mut live_a = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let mut live_b = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let uuid_a: String = live_a.with_context(|ctx| ctx.eval("crypto.randomUUID()")).unwrap();
    let uuid_b: String = live_b.with_context(|ctx| ctx.eval("crypto.randomUUID()")).unwrap();
    assert_ne!(uuid_a, uuid_b, "OS CSPRNG must not repeat across independent live runtimes");
    let valid_v4 = |s: &str| {
        s.len() == 36
            && s.as_bytes()[8] == b'-'
            && s.as_bytes()[13] == b'-'
            && s.as_bytes()[14] == b'4'
            && s.as_bytes()[18] == b'-'
            && matches!(s.as_bytes()[19], b'8' | b'9' | b'a' | b'b')
            && s.as_bytes()[23] == b'-'
            && s.bytes()
                .enumerate()
                .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    assert!(valid_v4(&uuid_a), "invalid v4 UUID: {uuid_a}");
    assert!(valid_v4(&uuid_b), "invalid v4 UUID: {uuid_b}");

    // 2. Deterministic splitmix64-v1 stream matches pinned known test vectors.
    let mut det = JsRuntime::new(RuntimeLimits::default()).unwrap();
    let state = std::rc::Rc::new(std::cell::Cell::new(42u64 ^ js_runtime::CRYPTO_STREAM_TAG));
    det.with_context(|ctx| {
        js_runtime::set_deterministic_crypto(&ctx, state.clone())?;
        ctx.eval::<(), _>(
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
    })
    .unwrap();
}
