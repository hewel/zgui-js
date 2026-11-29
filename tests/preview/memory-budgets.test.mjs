import assert from "node:assert/strict";
import path from "node:path";
import { test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  readMetrics,
  runPreview,
  writeScenario,
} from "./harness.mjs";

const MiB = 1024 * 1024;
const allocationBytes = 8 * MiB;
const smallBudget = 4 * MiB;
const roomyBudget = 16 * MiB;
const profile = { profile: functionalProfile, width: 320, height: 200, scale: 1 };

const entry = `
import { renderApp, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => <App />, root);
}
`;

function buildInlineApp(directory, name, source) {
  return buildFixtureApp(path.join(directory, name), name, entry + source, { rawSource: true });
}

test("preview gates a transient JS heap peak even after the allocation is released", async t => {
  const temp = await createTempWorkspace("preview-heap-peak-");
  t.after(() => temp.cleanup());
  const bundle = await buildInlineApp(
    temp.dir,
    "heap-peak",
    `
function App() {
  let buffer: Uint8Array | null = null;
  setTimeout(() => {
    buffer = new Uint8Array(${allocationBytes});
    queueMicrotask(() => {
      if (buffer?.byteLength !== ${allocationBytes}) throw new Error("missing allocation");
      buffer = null;
    });
  }, 10);
  return <text>Transient heap</text>;
}
`,
  );
  const scenario = path.join(temp.dir, "scenario.json");
  // The timer and its release microtask run in a single checkpoint.
  await writeScenario(
    scenario,
    "heap-peak",
    [{ id: "allocate-and-release", op: "clock.advance", byMs: 10 }],
    ["virtual-time"],
  );

  const { result } = await runPreview({
    ...profile,
    bundle,
    scenario,
    out: path.join(temp.dir, "over-budget"),
    maxJsHeapUsedBytes: smallBudget,
    allowFailure: true,
  });
  assert.equal(result.status, "failed");
  assert.equal(result.exitCode, 5, JSON.stringify(result.firstError));
  assert.equal(result.firstError.code, "E_MEMORY_BUDGET");
  assert.equal(result.teardown.clean, true);

  const { out } = await runPreview({
    ...profile,
    bundle,
    scenario,
    out: path.join(temp.dir, "within-budget"),
    maxJsHeapUsedBytes: roomyBudget,
  });
  const metrics = await readMetrics(out);
  assert.ok(metrics.jsHeapBytes >= allocationBytes && metrics.jsHeapBytes < roomyBudget);
  assert.ok(metrics.jsHeapLiveBytes < smallBudget && metrics.jsHeapBytes > metrics.jsHeapLiveBytes);
  assert.ok(metrics.jsHeapPostDisposeBytes < smallBudget);
});

test("preview fails teardown for a global buffer unless root cleanup releases it", async t => {
  const temp = await createTempWorkspace("preview-heap-post-dispose-");
  t.after(() => temp.cleanup());
  const scenario = path.join(temp.dir, "scenario.json");
  await writeScenario(
    scenario,
    "heap-post-dispose",
    [{ id: "run", op: "clock.advance", byMs: 10 }],
    ["virtual-time"],
  );

  const build = (name, cleanup) =>
    buildInlineApp(
      temp.dir,
      name,
      `
import { onCleanup } from "solid-js";
const state = globalThis as typeof globalThis & { heapBudgetBuffer?: Uint8Array };
function App() {
  state.heapBudgetBuffer = new Uint8Array(${allocationBytes});
  ${cleanup ? "onCleanup(() => { delete state.heapBudgetBuffer; });" : ""}
  return <text>Retained heap</text>;
}
`,
    );
  const { result } = await runPreview({
    ...profile,
    bundle: await build("heap-retained", false),
    scenario,
    out: path.join(temp.dir, "retained"),
    maxJsHeapPostDisposeBytes: smallBudget,
    allowFailure: true,
  });
  assert.equal(result.status, "failed");
  assert.equal(result.exitCode, 8, JSON.stringify(result.firstError));
  assert.equal(result.firstError.code, "E_TEARDOWN");
  assert.equal(result.teardown.clean, false);
  assert.ok(result.firstError.details.jsHeapPostDisposeBytes >= allocationBytes);

  const { out } = await runPreview({
    ...profile,
    bundle: await build("heap-cleaned", true),
    scenario,
    out: path.join(temp.dir, "cleaned"),
    maxJsHeapPostDisposeBytes: smallBudget,
  });
  const metrics = await readMetrics(out);
  assert.ok(metrics.jsHeapBytes >= allocationBytes);
  assert.ok(metrics.jsHeapPostDisposeBytes < smallBudget);
});

test("preview budgets include a reload candidate rejected during top-level evaluation", async t => {
  const temp = await createTempWorkspace("preview-heap-rejected-");
  t.after(() => temp.cleanup());
  const name = "heap-rejected";
  const active = await buildInlineApp(
    temp.dir,
    name,
    "function App() { return <text>Active</text>; }",
  );
  const candidate = await buildInlineApp(
    path.join(temp.dir, "rejected"),
    name,
    `
Object.assign(globalThis, { retained: new Uint8Array(${allocationBytes}) });
throw new Error("reject candidate after allocation");
function App() { return <text>Rejected</text>; }
`,
  );
  const scenario = path.join(temp.dir, "scenario.json");
  await writeScenario(
    scenario,
    name,
    [{ id: "reject", op: "lifecycle.reload", bundle: candidate, expect: "rejected" }],
    ["lifecycle.reload"],
  );

  const { result: overBudget } = await runPreview({
    ...profile,
    bundle: active,
    scenario,
    out: path.join(temp.dir, "over-budget"),
    maxJsHeapUsedBytes: smallBudget,
    allowFailure: true,
  });
  assert.equal(overBudget.exitCode, 5, JSON.stringify(overBudget.firstError));
  assert.equal(overBudget.firstError.code, "E_MEMORY_BUDGET");
  assert.ok(overBudget.firstError.details.jsHeapBytes >= allocationBytes);

  const { result: withinBudget, out } = await runPreview({
    ...profile,
    bundle: active,
    scenario,
    out: path.join(temp.dir, "within-budget"),
    maxJsHeapUsedBytes: roomyBudget,
    maxJsHeapPostDisposeBytes: smallBudget,
  });
  assert.equal(withinBudget.exitCode, 0);
  assert.equal(withinBudget.teardown.clean, true);
  const metrics = await readMetrics(out);
  assert.ok(metrics.jsHeapBytes >= allocationBytes);
  assert.ok(metrics.jsHeapLiveBytes < smallBudget);
  assert.ok(metrics.jsHeapPostDisposeBytes < smallBudget);
});
