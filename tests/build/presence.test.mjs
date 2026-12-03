import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { bundle } from "../../packages/build/src/build.ts";

const sdk = await (async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-presence-"));
  try {
    const entry = path.join(dir, "entry.ts");
    await writeFile(
      entry,
      'export { createEffect, createSignal, createSpring, flush } from "@hewel/zgui";\nexport { createRetainedPresence } from "@hewel/zgui/primitives";\nexport { mountOwned } from "@hewel/zgui/renderer";\n',
    );
    const { files } = await bundle(entry, { appDirectory: dir, hostEntry: false });
    for (const [name, bytes] of files) await writeFile(path.join(dir, name), bytes);
    return await import(pathToFileURL(path.join(dir, "app.mjs")).href);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
})();
const { createEffect, createRetainedPresence, createSignal, createSpring, flush, mountOwned } = sdk;

function installEnv(t) {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  const frames = new Map();
  const animating = new Map();
  const keys = [
    "__zgui",
    "setTimeout",
    "clearTimeout",
    "requestAnimationFrame",
    "cancelAnimationFrame",
  ];
  const prev = keys.map(k => globalThis[k]);
  globalThis.__zgui = {
    getReducedMotion: () => false,
    isAnimating: n => Boolean(animating.get(n)),
  };
  globalThis.setTimeout = (cb, d = 0) => (
    timers.set(nextId, { at: now + Math.max(0, Number(d) || 0), cb }),
    nextId++
  );
  globalThis.clearTimeout = id => timers.delete(id);
  globalThis.requestAnimationFrame = cb => (frames.set(nextId, cb), nextId++);
  globalThis.cancelAnimationFrame = id => frames.delete(id);
  t.after(() =>
    keys.forEach((k, i) =>
      prev[i] === undefined ? delete globalThis[k] : (globalThis[k] = prev[i]),
    ),
  );
  const frame = (ts = now) => {
    flush();
    const due = [...frames.entries()];
    frames.clear();
    for (const [, cb] of due) cb(ts);
    flush();
  };
  const advance = ms => {
    flush();
    const target = now + ms;
    while (true) {
      let next;
      for (const e of timers) if (e[1].at <= target && (!next || e[1].at < next[1].at)) next = e;
      if (!next) break;
      timers.delete(next[0]);
      now = next[1].at;
      next[1].cb();
      flush();
    }
    now = target;
  };
  return { timers, frames, animating, frame, advance };
}

test("createRetainedPresence tracks falsy/callable payloads, same-turn batching, reopen cancel, and atomic release", t => {
  const env = installEnv(t);
  const snapshots = [];
  let rp;
  let setItem;
  const dispose = mountOwned(() => {
    const [item, setter] = createSignal(null);
    setItem = setter;
    rp = createRetainedPresence(item, { settled: undefined });
    createEffect(
      () => ({
        mounted: rp.mounted(),
        present: rp.present(),
        state: rp.state(),
        value: rp.value(),
      }),
      snap => {
        snapshots.push(snap);
      },
    );
  });
  t.after(() => dispose());

  assert.deepEqual(
    [rp.mounted(), rp.value(), env.frames.size, env.timers.size],
    [false, undefined, 0, 0],
  );
  setItem(undefined);
  flush();
  assert.equal(rp.mounted(), false);
  for (const falsy of [0, "", false]) {
    setItem(falsy);
    flush();
    assert.deepEqual(
      [rp.present(), rp.state(), rp.mounted(), rp.value()],
      [true, "open", true, falsy],
    );
  }

  let calls = 0;
  const payloadFn = () => ((calls += 1), "never");
  setItem(() => payloadFn);
  flush();
  assert.equal(rp.value(), payloadFn);
  setItem(null);
  flush();
  assert.deepEqual([rp.mounted(), rp.value(), calls], [true, payloadFn, 0]);

  // Same-turn transient null -> "B" starts no exit.
  setItem(() => payloadFn);
  flush();
  setItem(null);
  setItem("B");
  flush();
  assert.deepEqual([rp.value(), env.frames.size, env.timers.size], ["B", 0, 0]);

  // Reopen during exit cancels timers/frames with zero intermediate undefined payload.
  rp.ref({ id: "surface" });
  setItem(null);
  flush();
  assert.deepEqual([env.frames.size, env.timers.size], [1, 1]);
  const beforeReopen = snapshots.length;
  setItem("C");
  flush();
  assert.deepEqual([env.frames.size, env.timers.size], [0, 0]);
  assert.ok(snapshots.slice(beforeReopen).every(s => s.value !== undefined));

  // Idle exit completes after styled frame + setTimeout(0), publishing mounted=false & value=undefined atomically.
  setItem(null);
  flush();
  env.frame();
  env.advance(0);
  assert.deepEqual(snapshots.at(-1), {
    mounted: false,
    present: false,
    state: "closed",
    value: undefined,
  });
});

test("createRetainedPresence coordinates CSS and JS settled gates in both orders, guards stale close-turn settled, and cleans up on dispose", t => {
  const env = installEnv(t);
  let rp;
  let spring;
  let setItem;
  let setManualSettled;
  let setUseManual;
  let dispose = mountOwned(() => {
    const [item, si] = createSignal(null);
    const [manualSettled, sms] = createSignal(true);
    const [useManual, sum] = createSignal(false);
    [setItem, setManualSettled, setUseManual] = [si, sms, sum];
    spring = createSpring(() => (item() !== null ? 1 : 0), { stiffness: 18, damping: 12, mass: 2 });
    rp = createRetainedPresence(item, {
      settled: () => (useManual() ? manualSettled() : spring.settled()),
    });
  });
  t.after(() => dispose?.());

  // 1) CSS finishes before slow JS spring -> clears CSS deadline and waits past 1500ms until spring settles.
  const [node1, child] = [{ id: "s1" }, { id: "child" }];
  setItem("toast-1");
  flush();
  rp.ref(node1);
  let ts = 0;
  for (let i = 0; i < 600 && env.frames.size; i += 1) env.frame((ts += 16));
  assert.equal(spring.settled(), true);
  env.animating.set(node1, true);

  setItem(null);
  flush();
  assert.equal(rp.mounted(), true, "stale close-turn settled=true must not unmount early");
  env.frame((ts += 16));
  env.advance(0);
  assert.equal(rp.mounted(), true);

  env.animating.set(node1, false);
  rp.onEnd({ target: child }); // descendant ignored
  assert.equal(rp.mounted(), true);
  rp.onEnd({ target: node1 }); // CSS gate satisfied, deadline cleared, slow JS spring still running
  assert.deepEqual([rp.mounted(), env.timers.size], [true, 0]);

  env.advance(1500);
  assert.equal(rp.mounted(), true, "1000ms CSS deadline must never kill slow JS spring");
  for (let i = 0; i < 600 && rp.mounted(); i += 1) env.frame((ts += 16));
  assert.deepEqual([spring.settled(), rp.mounted(), rp.value()], [true, false, undefined]);

  // 2) JS settles before CSS finishes -> waits for own-node onEnd and ignores replaced-ref events.
  const [node2, node3] = [{ id: "s2" }, { id: "s3" }];
  setUseManual(true);
  setManualSettled(false);
  setItem("toast-2");
  flush();
  rp.ref(node2);
  rp.ref(node3);
  env.animating.set(node3, true);
  setItem(null);
  flush();
  env.frame();
  env.advance(0);
  setManualSettled(true);
  flush();
  assert.equal(rp.mounted(), true, "JS settled first; must still wait for CSS");
  rp.onEnd({ target: node2 });
  assert.equal(rp.mounted(), true, "replaced ref onEnd must be ignored");
  env.animating.set(node3, false);
  rp.onEnd({ target: node3 });
  assert.equal(rp.mounted(), false);

  // 3) 1000ms CSS deadline with no rAF releases CSS gate without overriding unsettled JS gate; disposal cleans up.
  setManualSettled(false);
  setItem("toast-3");
  flush();
  rp.ref(node3);
  setItem(null);
  flush();
  env.advance(1000);
  assert.deepEqual([rp.mounted(), env.frames.size, env.timers.size], [true, 0, 0]);

  setItem("toast-4");
  flush();
  setItem(null);
  flush();
  const stale = [...env.frames.values(), ...[...env.timers.values()].map(x => x.cb)];
  dispose();
  dispose = undefined;
  assert.deepEqual([env.frames.size, env.timers.size, rp.value()], [0, 0, undefined]);
  for (const cb of stale) cb(9999);
  assert.equal(rp.value(), undefined);
});
