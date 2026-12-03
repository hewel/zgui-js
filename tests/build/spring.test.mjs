import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { bundle } from "../../packages/build/src/build.ts";

const sdk = await (async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-spring-"));
  try {
    const entry = path.join(dir, "entry.ts");
    await writeFile(
      entry,
      'export { createEffect, createSignal, createSpring, flush, getReducedMotion, setReducedMotion } from "@hewel/zgui";\nexport { mountOwned } from "@hewel/zgui/renderer";\n',
    );
    const { files } = await bundle(entry, { appDirectory: dir, hostEntry: false });
    for (const [name, bytes] of files) await writeFile(path.join(dir, name), bytes);
    return await import(pathToFileURL(path.join(dir, "app.mjs")).href);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
})();
const {
  createEffect,
  createSignal,
  createSpring,
  flush,
  getReducedMotion,
  mountOwned,
  setReducedMotion,
} = sdk;

function installEnv(t) {
  let now = 0;
  let nextId = 1;
  const frames = new Map();
  const cleanups = [];
  const keys = ["__zgui", "requestAnimationFrame", "cancelAnimationFrame"];
  const prev = keys.map(k => globalThis[k]);
  globalThis.__zgui = { getReducedMotion: () => false };
  globalThis.requestAnimationFrame = cb => (frames.set(nextId, cb), nextId++);
  globalThis.cancelAnimationFrame = id => frames.delete(id);
  t.after(() => {
    while (cleanups.length) cleanups.pop()();
    setReducedMotion(null);
    keys.forEach((k, i) =>
      prev[i] === undefined ? delete globalThis[k] : (globalThis[k] = prev[i]),
    );
  });
  const frame = (ts = now) => {
    const batch = [...frames.entries()];
    frames.clear();
    for (const [, cb] of batch) cb(ts);
    flush();
  };
  const tick = (ms = 16) => frame((now += ms));
  const runToRest = (limit = 300) => {
    for (let i = 0; i < limit && frames.size; i += 1) tick();
  };
  const mount = factory => {
    let result;
    let dispose = mountOwned(() => {
      result = factory(() => dispose?.());
    });
    const stop = () => {
      const fn = dispose;
      dispose = undefined;
      fn?.();
    };
    cleanups.push(stop);
    return { ...result, dispose: stop };
  };
  return { frames, frame, tick, runToRest, mount };
}

const NON_FINITE = [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY];
const assertRejectsNonFiniteJump = spring => {
  for (const bad of NON_FINITE) assert.throws(() => spring.jump(bad), RangeError);
};

function mountGuarded(clock, opts = { stiffness: 170, damping: 18 }) {
  let mode = "ok";
  let stop;
  const ctx = clock.mount(d => {
    stop = d;
    const [target, setTarget] = createSignal(0);
    const spring = createSpring(() => {
      const cur = target();
      if (mode === "nan") return Number.NaN;
      if (mode === "throw") throw new Error("target boom");
      if (mode === "dispose") stop();
      return cur;
    }, opts);
    return { spring, target, setTarget };
  });
  return { ...ctx, setMode: m => (mode = m) };
}

test("spring carries momentum through reversal, survives frame stalls, and handles extreme finite targets", t => {
  const clock = installEnv(t);
  const { spring, setTarget } = clock.mount(() => {
    const [target, setTarget] = createSignal(0);
    return { spring: createSpring(target, { stiffness: 170, damping: 18 }), setTarget };
  });

  assert.equal(clock.frames.size, 0);
  setTarget(100);
  flush();
  assert.equal(clock.frames.size, 1);
  setTarget(0);
  flush();
  assert.equal(clock.frames.size, 0, "settling before first frame cancels it");

  setTarget(100);
  flush();
  for (let i = 0; i < 5; i += 1) clock.tick();
  const before = spring();
  assert.ok(before > 10 && before < 90);

  setTarget(0);
  flush();
  clock.tick();
  assert.ok(spring() > before, "momentum briefly carries past reversal");

  const moving = spring();
  setTarget(moving);
  flush();
  clock.tick();
  assert.ok(spring() > moving, "zero displacement does not settle a moving spring");

  setTarget(0);
  flush();
  clock.tick(10_000);
  assert.ok(Math.abs(spring()) < 100, "frame stall must not destabilize spring");
  clock.runToRest();
  assert.deepEqual([spring(), clock.frames.size], [0, 0]);

  setTarget(25);
  flush();
  clock.runToRest();
  assert.equal(spring(), 25, "idle spring wakes for new target");

  for (const extreme of [1.5e308, Number.MAX_VALUE, -Number.MAX_VALUE]) {
    setTarget(extreme);
    flush();
    for (let i = 0; i < 240 && clock.frames.size; i += 1) {
      clock.tick();
      assert.ok(Number.isFinite(spring()));
    }
    assert.deepEqual([clock.frames.size, spring()], [0, extreme]);
  }
});

test("jump restarts motion, snaps to destination, syncs same-turn targets, and protects against failing reads", t => {
  const clock = installEnv(t);
  const { spring, target, setTarget, dispose, setMode } = mountGuarded(clock);

  assert.notEqual(spring, target);
  assert.equal(Object.hasOwn(target, "jump"), false);
  for (const prop of ["settled", "jump", "impulse", "configure"]) {
    const d = Object.getOwnPropertyDescriptor(spring, prop);
    assert.ok(typeof d?.value === "function" && !d.writable && !d.configurable, prop);
  }

  setTarget(1);
  assert.equal(clock.frames.size, 0);
  spring.jump(0);
  assert.deepEqual([spring(), clock.frames.size], [0, 1]);
  flush();
  clock.tick();
  const firstStep = spring();
  assert.ok(firstStep > 0 && firstStep < 1);

  const [oldFrame] = clock.frames.keys();
  spring.jump(0);
  assert.equal(clock.frames.has(oldFrame), false);
  clock.tick(100);
  assert.equal(spring(), firstStep, "neither momentum nor prior timestamp survives jump");

  const mid = spring();
  const frames = [...clock.frames.keys()];
  assertRejectsNonFiniteJump(spring);
  setMode("nan");
  assert.throws(() => spring.jump(0), RangeError);
  setMode("throw");
  assert.throws(() => spring.jump(0), /target boom/);
  setMode("ok");
  assert.equal(spring(), mid);
  assert.deepEqual([...clock.frames.keys()], frames);

  spring.jump(1);
  assert.deepEqual([spring(), clock.frames.size], [1, 0]);

  const [trigger, setTrigger] = createSignal(0);
  const nested = clock.mount(() => {
    const [nt, setNt] = createSignal(0);
    const ns = createSpring(nt, { stiffness: 170, damping: 18 });
    createEffect(trigger, step => {
      if (step === 1) {
        setNt(1);
        ns.jump(0);
      } else if (step === 2) {
        setNt(0);
        ns.jump(0);
      }
    });
    return { ns };
  });
  setTrigger(1);
  flush();
  assert.deepEqual([nested.ns(), clock.frames.size], [0, 1]);
  clock.runToRest();
  assert.equal(nested.ns(), 1);
  setTrigger(2);
  flush();
  assert.deepEqual([nested.ns(), clock.frames.size], [0, 0]);

  spring.jump(0);
  clock.tick();
  const beforeDispose = spring();
  setMode("dispose");
  spring.jump(0);
  assert.deepEqual([clock.frames.size, spring()], [0, beforeDispose]);
  dispose();
  assertRejectsNonFiniteJump(spring);
  setTarget(50);
  flush();
  assert.equal(spring(), beforeDispose);
});

test("impulse validates inputs, cancels opposing rest velocity, syncs same-turn targets, and handles overflow/disposal", t => {
  const clock = installEnv(t);
  const { spring, setTarget, setMode } = mountGuarded(clock, { stiffness: 170, damping: 20 });

  for (const bad of NON_FINITE) assert.throws(() => spring.impulse(bad), RangeError);
  spring.impulse(0);
  assert.deepEqual([spring.settled(), clock.frames.size], [true, 0]);
  spring.impulse(0.0001);
  assert.equal(spring.settled(), false);
  spring.impulse(-0.0001);
  assert.deepEqual([spring.settled(), clock.frames.size], [true, 0]);

  setTarget(10);
  spring.impulse(200);
  flush();
  clock.tick();
  assert.ok(spring() > 2);

  const beforeOverflow = spring();
  spring.impulse(Number.MAX_VALUE);
  assert.throws(() => spring.impulse(Number.MAX_VALUE), RangeError);
  assert.equal(spring(), beforeOverflow);
  spring.jump(beforeOverflow);

  setMode("nan");
  assert.throws(() => spring.impulse(10), RangeError);
  assert.equal(spring(), beforeOverflow);
  setMode("dispose");
  spring.impulse(50);
  assert.deepEqual([spring.settled(), clock.frames.size], [true, 0]);
  assert.throws(() => spring.impulse(Number.POSITIVE_INFINITY), RangeError);
  spring.impulse(100);
  assert.equal(spring.settled(), true);
});

test("initial validates synchronously, reads once untracked, and handles sub-precision and reduced motion", t => {
  const clock = installEnv(t);
  setReducedMotion(true);
  for (const bad of NON_FINITE)
    assert.throws(
      () => clock.mount(() => ({ s: createSpring(() => 0, { initial: bad }) })),
      RangeError,
    );
  const rm = clock.mount(() => ({ s: createSpring(() => 42, { initial: 0 }) }));
  assert.deepEqual([rm.s(), rm.s.settled(), clock.frames.size], [42, true, 0]);
  rm.dispose();
  setReducedMotion(false);
  flush();

  let initialReads = 0;
  let effectRuns = 0;
  const { setDep, sOmitted, sDistinct, sSubPrecision, sEarlyImpulse } = clock.mount(() => {
    const [target] = createSignal(10);
    const [dep, setDep] = createSignal(0);
    let sDistinct;
    createEffect(
      () => {
        effectRuns += 1;
        sDistinct = createSpring(target, {
          stiffness: 170,
          damping: 20,
          get initial() {
            initialReads += 1;
            dep();
            return 0;
          },
        });
      },
      () => {},
    );
    const sEarlyImpulse = createSpring(() => 0, { stiffness: 170, damping: 20 });
    sEarlyImpulse.impulse(120);
    return {
      setDep,
      sOmitted: createSpring(target),
      sDistinct,
      sSubPrecision: createSpring(() => 0, { initial: 0.0001, precision: 0.01 }),
      sEarlyImpulse,
    };
  });

  assert.equal(sOmitted(), 10);
  assert.equal(sOmitted.settled(), true);
  assert.equal(sDistinct(), 0);
  assert.equal(sDistinct.settled(), false);
  assert.equal(sSubPrecision.settled(), false);
  assert.equal(sEarlyImpulse.settled(), false);
  assert.equal(initialReads, 1);
  assert.equal(clock.frames.size, 1);
  setDep(1);
  flush();
  assert.equal(effectRuns, 1, "initial getter read is untracked");
  sDistinct.configure({ stiffness: 200 });
  assert.equal(initialReads, 1);

  clock.tick();
  assert.equal(sSubPrecision(), 0);
  assert.equal(sSubPrecision.settled(), true);
  assert.ok(sDistinct() > 0 && sDistinct() < 10 && sEarlyImpulse() > 0);
  clock.runToRest();
  assert.equal(sDistinct(), 10);
  assert.equal(sEarlyImpulse(), 0);
  assert.equal(clock.frames.size, 0);
});

test("settled, configure, reactive physics, dynamic reducedMotion, and ignoreReducedMotion work live", t => {
  const clock = installEnv(t);
  const settledLog = [];
  let posUpdates = 0;

  const { spring, setTarget, setStiffness, setDamping, dispose } = clock.mount(() => {
    const [target, setTarget] = createSignal(0);
    const [stiffness, setStiffness] = createSignal(120);
    const [damping, setDamping] = createSignal(14);
    const spring = createSpring(target, { stiffness, damping, mass: 1 });
    createEffect(
      () => spring.settled(),
      next => {
        settledLog.push(next);
      },
    );
    createEffect(
      () => spring(),
      () => {
        posUpdates += 1;
      },
    );
    return { spring, setTarget, setStiffness, setDamping };
  });

  assert.deepEqual(settledLog, [true]);
  const initialPos = posUpdates;
  setTarget(100);
  flush();
  for (let i = 0; i < 6; i += 1) clock.tick();
  assert.ok(posUpdates >= initialPos + 6);
  assert.deepEqual(settledLog, [true, false], "settled effect must not fire per frame");

  const mid = spring();
  setStiffness(420);
  setDamping(28);
  flush();
  assert.equal(spring(), mid);
  assert.throws(() => spring.configure({ stiffness: 0 }), RangeError);
  spring.configure({ stiffness: 600, damping: 32 });
  assert.equal(spring(), mid);
  clock.tick();
  assert.ok(spring() > mid);
  clock.runToRest();
  assert.deepEqual([spring(), spring.settled(), settledLog], [100, true, [true, false, true]]);

  // Dynamic reducedMotion settles an in-flight spring immediately and resumes when disabled.
  setTarget(0);
  flush();
  clock.tick();
  assert.ok(spring() > 0 && spring() < 100);
  setReducedMotion(true);
  flush();
  assert.ok(getReducedMotion() && spring() === 0 && spring.settled() && clock.frames.size === 0);
  assertRejectsNonFiniteJump(spring);
  spring.jump(50);
  spring.impulse(500);
  assert.ok(spring() === 0 && spring.settled());

  setReducedMotion(false);
  flush();
  setTarget(100);
  flush();
  assert.equal(clock.frames.size, 1);
  clock.tick();
  assert.ok(spring() > 0 && spring() < 100);
  dispose();
  assert.ok(spring.settled() && clock.frames.size === 0);

  // Per-spring ignoreReducedMotion exemption isolates from sibling springs.
  setReducedMotion(true);
  const iso = clock.mount(() => {
    const [target] = createSignal(10);
    const [exempt, setExempt] = createSignal(true);
    return {
      spring: createSpring(target, { initial: 0, ignoreReducedMotion: exempt }),
      sibling: createSpring(target, { initial: 0 }),
      setExempt,
    };
  });
  assert.ok(
    iso.spring() === 0 && !iso.spring.settled() && iso.sibling() === 10 && iso.sibling.settled(),
  );
  clock.tick();
  assert.ok(iso.spring() > 0 && iso.spring() < 10);
  iso.spring.configure({ ignoreReducedMotion: false });
  assert.ok(iso.spring() === 10 && iso.spring.settled() && clock.frames.size === 0);
  iso.spring.configure({ ignoreReducedMotion: true });
  iso.spring.impulse(100);
  clock.tick();
  assert.ok(iso.spring() > 10);
  iso.setExempt(false);
  iso.spring.configure({ ignoreReducedMotion: undefined });
  flush();
  assert.ok(iso.spring() === 10 && iso.spring.settled());
});

test("shared rAF ticker coalesces, handles stale/NaN/backward timestamps, and snapshots mid-tick edits", t => {
  const clock = installEnv(t);
  const { s1, s2, s3, setT1, setT2 } = clock.mount(() => {
    const [t1, setT1] = createSignal(0);
    const [t2, setT2] = createSignal(0);
    const [t3] = createSignal(0);
    const opts = { stiffness: 170, damping: 20 };
    return {
      s1: createSpring(t1, opts),
      s2: createSpring(t2, opts),
      s3: createSpring(t3, opts),
      setT1,
      setT2,
    };
  });

  setT1(100);
  setT2(50);
  flush();
  assert.equal(clock.frames.size, 1);
  const [[firstId, firstCb]] = clock.frames.entries();
  setT1(0);
  flush();
  assert.equal(clock.frames.has(firstId), true, "settling one spring preserves sibling frame");
  setT2(0);
  flush();
  assert.equal(clock.frames.size, 0);
  firstCb(16);
  assert.deepEqual([s2(), clock.frames.size], [0, 0]);

  setT2(80);
  flush();
  clock.frame(Number.NaN);
  assert.deepEqual([s2(), clock.frames.size], [0, 1]);
  clock.frame(100);
  const afterFirst = s2();
  assert.ok(afterFirst > 0);
  clock.frame(50);
  assert.equal(s2(), afterFirst);
  clock.frame(116);
  assert.ok(s2() > afterFirst);

  setT1(100);
  setT2(100);
  flush();
  let hooked = false;
  let throwOnce = false;
  clock.mount(() => {
    createEffect(
      () => s1(),
      () => {
        if (!hooked && s1() > 0) {
          hooked = true;
          s2.jump(5);
          s3.impulse(120);
        } else if (throwOnce) {
          throwOnce = false;
          throw new Error("tick boom");
        }
      },
    );
    return {};
  });
  clock.frame(132);
  assert.deepEqual([hooked, s2(), s3()], [true, 5, 0]);
  clock.frame(148);
  assert.ok(s2() > 5 && s3() > 0);

  throwOnce = true;
  assert.throws(() => clock.frame(164), { message: "tick boom" });
  assert.equal(clock.frames.size, 1, "ticker rearms in finally after exception");
  const beforeRecover = s1();
  clock.frame(180);
  assert.ok(s1() > beforeRecover);
});
