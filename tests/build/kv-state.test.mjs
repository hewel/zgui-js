import assert from "node:assert/strict";
import { test } from "node:test";
import { flush } from "../../packages/ui/dist/index.js";
import { mountOwned } from "../../packages/ui/dist/renderer/index.js";
import { createKvState } from "../../packages/services/dist/index.js";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => ((resolve = res), (reject = rej)));
  return { promise, resolve, reject };
}

async function flushMicrotasks(rounds = 8) {
  for (let i = 0; i < rounds; i += 1) await Promise.resolve();
}

function trackUnhandled(t) {
  const unhandled = [];
  const handler = reason => unhandled.push(reason);
  process.on("unhandledRejection", handler);
  t.after(() => {
    process.off("unhandledRejection", handler);
    assert.deepEqual(unhandled, [], `unexpected unhandled rejections: ${unhandled.join(", ")}`);
  });
}

function installTimers(t) {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  const [prevSet, prevClear] = [globalThis.setTimeout, globalThis.clearTimeout];
  globalThis.setTimeout = (fn, d = 0) => (
    timers.set(nextId, { at: now + Math.max(0, Number(d) || 0), fn }),
    nextId++
  );
  globalThis.clearTimeout = id => timers.delete(id);
  t.after(() => {
    globalThis.setTimeout = prevSet;
    globalThis.clearTimeout = prevClear;
  });
  return {
    timers,
    advance(ms) {
      now += ms;
      while (true) {
        let next = null;
        for (const e of timers) if (e[1].at <= now && (!next || e[1].at < next[1].at)) next = e;
        if (!next) break;
        timers.delete(next[0]);
        next[1].fn();
        flush();
      }
    },
  };
}

function mountKv(t, kv, key, initial, options) {
  let state;
  let dispose = mountOwned(() => {
    state = createKvState(kv, key, initial, options);
  });
  const stop = () => {
    const fn = dispose;
    dispose = undefined;
    fn?.();
  };
  t.after(stop);
  return { state, dispose: stop };
}

test("createKvState validates admission, initial snapshot isolation, and JSON restrictions", t => {
  trackUnhandled(t);
  const clock = installTimers(t);
  let getCalls = 0;
  const noopStorage = {
    get: () => ((getCalls += 1), Promise.resolve(null)),
    set: () => Promise.resolve(),
  };
  const id = { validate: r => r };

  assert.throws(() => createKvState(noopStorage, "k", { count: 0 }, id), /active Solid owner/);
  assert.equal(getCalls, 0);

  for (const [key, initial, opts] of [
    ["", { a: 1 }, id],
    ["k", { a: 1 }, { ...id, version: 1.5 }],
    ["k", { a: 1 }, { ...id, version: Number.MAX_SAFE_INTEGER + 1 }],
    ["k", { a: 1 }, { ...id, debounceMs: -1 }],
    ["k", { a: 1 }, { ...id, debounceMs: 1.2 }],
    ["k", { a: 1 }, { ...id, debounceMs: 0x1_0000_0000 }],
    ["k", { a: 1 }, {}],
    ["k", { a: Number.NaN }, id],
    ["k", { a: Number.POSITIVE_INFINITY }, id],
    ["k", { fn: () => {} }, id],
    ["k", new Date(), id],
    ["k", new Map(), id],
  ]) {
    assert.throws(() => mountKv(t, noopStorage, key, initial, opts));
  }
  const cyclic = { self: null };
  cyclic.self = cyclic;
  assert.throws(() => mountKv(t, noopStorage, "k", cyclic, id));
  assert.equal(getCalls, 0, "failed admission must not trigger storage I/O");

  const mutableInitial = { nested: { count: 1 }, list: [1, 2] };
  const { state } = mountKv(t, noopStorage, "k", mutableInitial, id);
  mutableInitial.nested.count = 999;
  mutableInitial.list.push(3);
  assert.deepEqual(state.value(), { nested: { count: 1 }, list: [1, 2] });
  assert.deepEqual(
    [
      Object.isFrozen(state.value()),
      Object.isFrozen(state.value().nested),
      Object.isFrozen(state.value().list),
    ],
    [true, true, true],
  );
  assert.deepEqual([getCalls, clock.timers.size], [1, 0]);
});

test("createKvState handles hydration miss, mismatch, null data, malformed envelopes, read errors, and early-edit dominance", async t => {
  trackUnhandled(t);
  const clock = installTimers(t);

  // 1) Missing key -> keeps defaults, clean flush resolves without writing.
  {
    const getDef = deferred();
    const writes = [];
    const kv = {
      get: () => getDef.promise,
      set: (k, v) => (writes.push([k, v]), Promise.resolve()),
    };
    const { state } = mountKv(t, kv, "prefs", { a: 1 }, { validate: r => r });
    assert.equal(state.hydrated(), false);
    const cleanFlush = state.flush();
    getDef.resolve(null);
    await cleanFlush;
    assert.deepEqual(
      [state.hydrated(), state.error(), state.value(), writes.length],
      [true, undefined, { a: 1 }, 0],
    );
  }

  // 2) Version mismatch -> keeps defaults without error or write.
  {
    const writes = [];
    const kv = {
      get: () => Promise.resolve({ v: 2, data: { a: 99 } }),
      set: (k, v) => (writes.push([k, v]), Promise.resolve()),
    };
    const { state } = mountKv(t, kv, "prefs", { a: 1 }, { validate: r => r, version: 1 });
    await flushMicrotasks();
    assert.deepEqual(
      [state.hydrated(), state.error(), state.value(), writes.length],
      [true, undefined, { a: 1 }, 0],
    );
  }

  // 3) Stored data: null is accepted when validate permits null.
  {
    const kv = { get: () => Promise.resolve({ v: 1, data: null }), set: () => Promise.resolve() };
    const { state } = mountKv(t, kv, "nullable", "default", {
      validate: r => {
        if (r === null || typeof r === "string") return r;
        throw new TypeError("bad");
      },
    });
    await flushMicrotasks();
    assert.deepEqual([state.hydrated(), state.value()], [true, null]);
  }

  // 4) Malformed envelope, rejected read, and throwing validate surface error() without auto-repair.
  const objValidate = raw => {
    if (raw === null || typeof raw !== "object" || Array.isArray(raw)) throw new TypeError("obj");
    return raw;
  };
  for (const scenario of [
    { name: "malformed", resolveWith: { v: 1, data: { a: 2 }, extra: true } },
    { name: "missing-data", resolveWith: { v: 1 } },
    { name: "bad-validate", resolveWith: { v: 1, data: "wrong-type" } },
    { name: "read-reject", rejectWith: new Error("disk read failed") },
  ]) {
    const writes = [];
    const kv = {
      get: () =>
        scenario.rejectWith
          ? Promise.reject(scenario.rejectWith)
          : Promise.resolve(scenario.resolveWith),
      set: (k, v) => (writes.push([k, v]), Promise.resolve()),
    };
    const { state } = mountKv(t, kv, "prefs", { a: 1 }, { validate: objValidate });
    await state.flush();
    assert.equal(state.hydrated(), true, scenario.name);
    assert.ok(state.error() instanceof Error, scenario.name);
    assert.deepEqual([state.value(), writes.length], [{ a: 1 }, 0], scenario.name);
  }

  // 5) Early edit wins as whole record, composes same-turn updaters, waits for hydration, and writes even after read failure.
  {
    const [getDef, setDef] = [deferred(), deferred()];
    const writes = [];
    const kv = { get: () => getDef.promise, set: (k, v) => (writes.push([k, v]), setDef.promise) };
    const { state } = mountKv(
      t,
      kv,
      "prefs",
      { scheme: "dark", preset: "base" },
      { validate: r => r, version: 1, debounceMs: 50 },
    );

    state.set(prev => ({ ...prev, preset: "ocean" }));
    state.set(prev => ({ ...prev, scheme: "light" }));
    flush();
    assert.deepEqual(state.value(), { scheme: "light", preset: "ocean" });

    clock.advance(50);
    assert.equal(writes.length, 0, "writes must wait for hydration attempt");
    getDef.reject(new Error("read failed"));
    await flushMicrotasks();
    assert.equal(state.hydrated(), true);
    assert.deepEqual(writes, [["prefs", { v: 1, data: { scheme: "light", preset: "ocean" } }]]);
    assert.equal(state.saving(), true);
    setDef.resolve();
    await flushMicrotasks();
    assert.deepEqual([state.saving(), state.error()], [false, undefined]);
  }
});

test("createKvState serializes writes, coalesces snapshots, shares flush barriers, handles failures and disposal", async t => {
  trackUnhandled(t);
  const clock = installTimers(t);
  const writes = [];
  let closeCalls = 0;
  const kv = {
    get() {
      assert.equal(this, kv, "kv.get preserves storage receiver");
      return Promise.resolve({ v: 3, data: { count: 10 } });
    },
    set(key, value) {
      assert.equal(this, kv, "kv.set preserves storage receiver");
      const d = deferred();
      writes.push({ key, value, d });
      return d.promise;
    },
    close: () => {
      closeCalls += 1;
    },
  };

  const { state, dispose } = mountKv(
    t,
    kv,
    "counter",
    { count: 0 },
    {
      validate: raw => {
        if (!raw || typeof raw !== "object" || typeof raw.count !== "number")
          throw new TypeError("bad counter");
        if (raw.count < 0) throw new RangeError("negative");
        return { count: raw.count };
      },
      version: 3,
      debounceMs: 100,
    },
  );
  await flushMicrotasks();
  assert.deepEqual(state.value(), { count: 10 });

  assert.throws(() => state.set({ count: -5 }), RangeError);
  assert.throws(
    () =>
      state.set(() => {
        throw new Error("updater boom");
      }),
    /updater boom/,
  );
  assert.deepEqual([state.value(), clock.timers.size], [{ count: 10 }, 0]);

  state.set(p => ({ count: p.count + 1 }));
  clock.advance(50);
  state.set(p => ({ count: p.count + 1 }));
  clock.advance(50);
  assert.equal(writes.length, 0);
  clock.advance(50);
  assert.equal(writes.length, 1);
  assert.deepEqual([writes[0].value, state.saving()], [{ v: 3, data: { count: 12 } }, true]);

  state.set({ count: 13 });
  const flushA = state.flush();
  state.set({ count: 14 });
  const flushB = state.flush();
  assert.equal(writes.length, 1, "at most one kv.set in flight");

  writes[0].d.resolve();
  await flushMicrotasks();
  assert.equal(writes.length, 2);
  assert.deepEqual(writes[1].value, { v: 3, data: { count: 14 } });

  writes[1].d.reject(new Error("disk full"));
  await assert.rejects(flushA, /disk full/);
  await assert.rejects(flushB, /disk full/);
  assert.deepEqual([state.saving(), state.error()?.message], [false, "disk full"]);
  clock.advance(10_000);
  assert.equal(writes.length, 2);

  const retryFlush = state.flush();
  assert.equal(writes.length, 3);
  writes[2].d.resolve();
  await retryFlush;
  assert.equal(state.error(), undefined);

  state.reset();
  assert.deepEqual(state.value(), { count: 0 });
  const resetFlush = state.flush();
  assert.deepEqual(writes[3].value, { v: 3, data: { count: 0 } });

  dispose();
  await assert.rejects(resetFlush, /disposed/);
  await assert.rejects(() => state.flush(), /disposed/);
  assert.deepEqual([state.saving(), closeCalls], [false, 0]);
  writes[3].d.reject(new Error("late failure after dispose"));
  await flushMicrotasks();
});
