import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  emptyResources,
  functionalProfile,
  getNode,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

const uuidV4Pattern = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

const fakeFiberPackageJson = JSON.stringify({
  name: "fake-fiber-runtime",
  version: "1.0.0",
  type: "module",
  types: "./index.d.ts",
  exports: { ".": { types: "./index.d.ts", default: "./index.mjs" } },
});

const fakeFiberDts = `
export function probeHostEnvironment(): string;
export function startKeepAlive(onTick: () => void, ms: number): () => void;
`;

const fakeFiberMjs = `
export function probeHostEnvironment() {
  const hasNodeHrtime =
    typeof process === "object" && process !== null && "hrtime" in process && typeof process.hrtime === "function";
  const hasIntervals = "function" === typeof setInterval && "function" === typeof clearInterval;
  if (hasNodeHrtime) return "node";
  if (hasIntervals) return "zgui-native";
  return "unknown";
}

export function startKeepAlive(onTick, ms) {
  const id = setInterval(onTick, ms);
  return () => clearInterval(id);
}
`;

const sharedRuntimeChecksTs = `
export interface RuntimeReport {
  parity: string;
  randBefore: string;
  randAfter: string;
  cryptoHex: string;
  uuid: string;
}

export function runSharedRuntimeChecks(): RuntimeReport {
  const err = new DOMException("stop", "AbortError");
  if (!(err instanceof Error) || !(err instanceof DOMException) || err.name !== "AbortError" || err.code !== 20) {
    throw new Error("DOMException mismatch");
  }

  const target = new EventTarget();
  const events: string[] = [];
  const ac = new AbortController();
  const onceFn = (ev: Event) => {
    events.push(\`once:\${ev.type}:\${(ev as CustomEvent<number>).detail}\`);
  };
  const sigFn = (ev: Event) => {
    events.push(\`sig:\${ev.type}\`);
  };
  target.addEventListener("ping", onceFn, { once: true });
  target.addEventListener("ping", onceFn, { once: true });
  target.addEventListener("ping", sigFn, { signal: ac.signal });
  target.dispatchEvent(new CustomEvent("ping", { detail: 7 }));
  ac.abort("done");
  target.dispatchEvent(new CustomEvent("ping", { detail: 8 }));

  const preAny = AbortSignal.any([new AbortController().signal, AbortSignal.abort("pre-first"), AbortSignal.abort("pre-second")]);
  const liveA = new AbortController();
  const liveB = new AbortController();
  const liveAny = AbortSignal.any([liveA.signal, liveB.signal]);
  let liveAbortCount = 0;
  liveAny.addEventListener("abort", () => {
    liveAbortCount += 1;
  });
  liveB.abort("b-won");
  liveA.abort("a-late");

  const parity = [
    events.join(","),
    String(preAny.aborted),
    String(preAny.reason),
    String(liveAny.aborted),
    String(liveAny.reason),
    String(liveAbortCount),
  ].join("|");

  const randBefore = String(Math.random());
  const bytes = crypto.getRandomValues(new Uint8Array(8));
  let cryptoHex = "";
  for (let i = 0; i < bytes.length; i++) {
    cryptoHex += bytes[i]!.toString(16).padStart(2, "0");
  }
  const uuid = crypto.randomUUID();
  const randAfter = String(Math.random());

  return { parity, randBefore, randAfter, cryptoHex, uuid };
}
`;

const parityWorkerTs = `
import { runSharedRuntimeChecks } from "./runtime-checks";
declare function postMessage(value: string): void;

export function onMessage() {
  const report = runSharedRuntimeChecks();
  let timeoutStatus = "UNEXPECTED_OK";
  try {
    AbortSignal.timeout(10);
  } catch (error) {
    if (error instanceof DOMException) {
      timeoutStatus = \`\${error.name}:\${error.code}\`;
    } else {
      timeoutStatus = "NON_DOM_EXCEPTION";
    }
  }
  postMessage(JSON.stringify({ ...report, timeoutStatus }));
}
`;

const parityAppSource = `
import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { createScopedFetch, spawnWorker } from "@hewel/zgui-services";
import { probeHostEnvironment } from "fake-fiber-runtime";
import { runSharedRuntimeChecks } from "./runtime-checks";

export const hostApiVersion = 1;

function App() {
  const envProbe = probeHostEnvironment();
  const sorted = [3, 1, 2].toSorted((a, b) => a - b);
  const found = [1, 4, 2, 5].findLast(n => n > 2);
  const perfOk = typeof performance.now() === "number";
  const uiReport = runSharedRuntimeChecks();

  const [workerJson, setWorkerJson] = createSignal("pending");
  const [preFetch, setPreFetch] = createSignal("pending");
  const [inFlightFetch, setInFlightFetch] = createSignal("pending");
  const [settledFetch, setSettledFetch] = createSignal("pending");

  const worker = spawnWorker("runtime", {
    onMessage: value => setWorkerJson(String(value)),
    onError: error => setWorkerJson(\`ERR:\${error.code}:\${error.message}\`),
  });
  worker.postMessage("run");

  const scopedFetch = createScopedFetch({ baseUrl: "https://api.example.com" });

  // 1. Pre-aborted AbortController.signal skips network dispatch.
  const preController = new AbortController();
  preController.abort("pre-cancelled");
  void scopedFetch("/never-sent", { signal: preController.signal }).then(
    () => setPreFetch("UNEXPECTED_OK"),
    error => {
      const code = error instanceof Error && "code" in error ? String(error.code) : "UNKNOWN";
      setPreFetch(\`CANCELLED:\${code}\`);
    },
  );

  // 2. In-flight AbortController.signal cancels pending HTTP request.
  const inFlightController = new AbortController();
  void scopedFetch("/slow", { signal: inFlightController.signal }).then(
    () => setInFlightFetch("UNEXPECTED_OK"),
    error => {
      const code = error instanceof Error && "code" in error ? String(error.code) : "UNKNOWN";
      setInFlightFetch(\`CANCELLED:\${code}\`);
    },
  );
  setTimeout(() => inFlightController.abort("stop-in-flight"), 10);

  // 3. Settled fetch detaches abort listener cleanly.
  const settledController = new AbortController();
  void (async () => {
    const response = await scopedFetch("/fast", { signal: settledController.signal });
    const text = await response.text();
    settledController.abort("after-settle");
    setSettledFetch(\`OK:\${text}\`);
  })();

  return (
    <column>
      <text testId="env-probe">{envProbe}</text>
      <text testId="es2023">{\`\${sorted.join(",")}/\${String(found)}/\${String(perfOk)}\`}</text>
      <text testId="ui-report">{JSON.stringify(uiReport)}</text>
      <text testId="worker-report">{workerJson()}</text>
      <text testId="pre-fetch">{preFetch()}</text>
      <text testId="inflight-fetch">{inFlightFetch()}</text>
      <text testId="settled-fetch">{settledFetch()}</text>
    </column>
  );
}

export function mount(root: NativeNode) {
  return renderApp(() => <App />, root);
}
`;

const mathOnlyAppSource = `
import { renderApp, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  const first = String(Math.random());
  const second = String(Math.random());
  return renderApp(() => <text testId="math-pair">{\`\${first}|\${second}\`}</text>, root);
}
`;

async function writeDerivedProfile(tempDir, filename, overrides) {
  const base = JSON.parse(await readFile(functionalProfile, "utf8"));
  const fontsDir = path.resolve(path.dirname(functionalProfile), path.dirname(base.fonts.manifest));
  const profilesDir = path.join(tempDir, "profiles");
  await mkdir(profilesDir, { recursive: true });
  const profilePath = path.join(profilesDir, filename);
  await writeJson(profilePath, {
    ...base,
    ...overrides,
    fonts: {
      ...base.fonts,
      manifest: path.relative(profilesDir, path.join(fontsDir, path.basename(base.fonts.manifest))),
    },
  });
  return profilePath;
}

test("preview verifies UI/worker cancellation & event parity, bundled typeof-guarded deps, clock-mode crypto, and AbortController fetch cancellation", async t => {
  const work = await createTempWorkspace("preview-web-runtime-");
  t.after(() => work.cleanup());

  const bundle = await buildFixtureApp(path.join(work.dir, "app"), "web-runtime", parityAppSource, {
    rawSource: true,
    files: {
      "package.json": JSON.stringify({
        name: "web-runtime",
        private: true,
        zgui: {
          workers: { runtime: "src/worker.ts" },
          capabilities: {
            network: { origins: ["https://api.example.com"] },
          },
        },
      }),
      "node_modules/fake-fiber-runtime/package.json": fakeFiberPackageJson,
      "node_modules/fake-fiber-runtime/index.d.ts": fakeFiberDts,
      "node_modules/fake-fiber-runtime/index.mjs": fakeFiberMjs,
      "src/runtime-checks.ts": sharedRuntimeChecksTs,
      "src/worker.ts": parityWorkerTs,
    },
  });

  const mathOnlyBundle = await buildFixtureApp(
    path.join(work.dir, "math-only"),
    "math-only",
    mathOnlyAppSource,
    { rawSource: true },
  );

  const fixturePath = path.join(work.dir, "network.fixture.json");
  await writeJson(fixturePath, {
    schemaVersion: 1,
    id: "web-runtime-network",
    services: {
      network: {
        http: [
          {
            method: "GET",
            url: "https://api.example.com/slow",
            atMs: 80,
            status: 200,
            headers: { "content-type": "text/plain" },
            responseBody: "too-late",
          },
          {
            method: "GET",
            url: "https://api.example.com/fast",
            atMs: 5,
            status: 200,
            headers: { "content-type": "text/plain" },
            responseBody: "settled-body",
          },
        ],
      },
    },
    events: [],
  });

  const expectedParity = "once:ping:7,sig:ping|true|pre-first|true|b-won|1";
  const virtualSteps = [
    { id: "advance-runtime", op: "clock.advance", byMs: 30 },
    {
      id: "check-env",
      op: "assert",
      target: { surface: "main", testId: "env-probe" },
      check: { property: "text", equals: "zgui-native" },
    },
    {
      id: "check-es2023",
      op: "assert",
      target: { surface: "main", testId: "es2023" },
      check: { property: "text", equals: "1,2,3/5/true" },
    },
    {
      id: "check-pre-fetch",
      op: "assert",
      target: { surface: "main", testId: "pre-fetch" },
      check: { property: "text", equals: "CANCELLED:Cancelled" },
    },
    {
      id: "check-inflight-fetch",
      op: "assert",
      target: { surface: "main", testId: "inflight-fetch" },
      check: { property: "text", equals: "CANCELLED:Cancelled" },
    },
    {
      id: "check-settled-fetch",
      op: "assert",
      target: { surface: "main", testId: "settled-fetch" },
      check: { property: "text", equals: "OK:settled-body" },
    },
    { id: "capture-final", op: "capture", captureId: "final" },
  ];

  const runVirtual = name =>
    runScenario({
      projectDir: work.dir,
      bundle,
      fixture: fixturePath,
      profile: functionalProfile,
      name,
      requiredCapabilities: ["virtual-time", "selectors.test-id", "tree.inspect"],
      steps: virtualSteps,
    });

  const runA = await runVirtual("virtual-a");
  const runB = await runVirtual("virtual-b");

  const treeA = await readTree(runA.out, "final");
  const treeB = await readTree(runB.out, "final");
  const uiA = JSON.parse(getNode(treeA, "ui-report").text);
  const uiB = JSON.parse(getNode(treeB, "ui-report").text);
  const workerA = JSON.parse(getNode(treeA, "worker-report").text);
  const workerB = JSON.parse(getNode(treeB, "worker-report").text);

  assert.equal(uiA.parity, expectedParity);
  assert.equal(workerA.parity, expectedParity);
  assert.equal(workerA.timeoutStatus, "NotSupportedError:9");
  assert.match(uiA.uuid, uuidV4Pattern);
  assert.match(workerA.uuid, uuidV4Pattern);
  assert.notEqual(uiA.uuid, workerA.uuid, "UI and worker must draw from distinct crypto streams");
  assert.deepEqual(uiA, uiB, "virtual-time UI crypto and Math.random must replay identically");
  assert.deepEqual(workerA, workerB, "virtual-time worker crypto must replay identically");

  const envA = JSON.parse(await readFile(path.join(runA.out, "environment.json"), "utf8"));
  assert.deepEqual(envA.crypto, { source: "splitmix64-v1", seed: 12345 });

  // Verify pre-aborted fetch never dispatched over the network fixture runtime.
  const serviceTrace = JSON.parse(await readFile(path.join(runA.out, "services.json"), "utf8"));
  const httpRequests = serviceTrace.records.filter(row => row.kind === "network.httpRequest");
  assert.deepEqual(
    httpRequests.map(row => row.detail.url),
    ["https://api.example.com/slow", "https://api.example.com/fast"],
    "pre-aborted fetch must not hit native network service",
  );
  const slowRequestId = httpRequests[0].detail.requestId;
  assert.ok(
    serviceTrace.records.some(
      row => row.kind === "network.cancel" && row.detail.requestId === slowRequestId,
    ),
    "in-flight AbortController.abort() must cancel the native HTTP request",
  );

  // Verify crypto calls never perturb Math.random().
  const mathRun = await runScenario({
    projectDir: work.dir,
    bundle: mathOnlyBundle,
    profile: functionalProfile,
    name: "math-only",
    requiredCapabilities: ["virtual-time", "selectors.test-id", "tree.inspect"],
    steps: [{ id: "capture-math", op: "capture", captureId: "math" }],
  });
  const mathTree = await readTree(mathRun.out, "math");
  assert.equal(
    getNode(mathTree, "math-pair").text,
    `${uiA.randBefore}|${uiA.randAfter}`,
    "crypto draws must never shift Math.random()",
  );

  // Verify wall-clock preview routes BOTH UI and LockstepWorker crypto to OS CSPRNG.
  const wallProfile = await writeDerivedProfile(work.dir, "wall.json", {
    clock: { mode: "wall" },
  });
  const wallAppSource = `
import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { spawnWorker } from "@hewel/zgui-services";
export const hostApiVersion = 1;
function App() {
  const uiUuid = crypto.randomUUID();
  const [workerUuid, setWorkerUuid] = createSignal("pending");
  const worker = spawnWorker("crypto", {
    onMessage: value => setWorkerUuid(String(value)),
  });
  worker.postMessage(null);
  return (
    <column>
      <text testId="ui-uuid">{uiUuid}</text>
      <text testId="worker-uuid">{workerUuid()}</text>
    </column>
  );
}
export function mount(root: NativeNode) { return renderApp(() => <App />, root); }
`;
  const wallBundle = await buildFixtureApp(
    path.join(work.dir, "wall-app"),
    "wall-app",
    wallAppSource,
    {
      rawSource: true,
      files: {
        "package.json": JSON.stringify({
          name: "wall-app",
          private: true,
          zgui: { workers: { crypto: "src/worker.ts" } },
        }),
        "src/worker.ts": `
declare function postMessage(value: string): void;
export function onMessage() { postMessage(crypto.randomUUID()); }
`,
      },
    },
  );
  const wallRun = name =>
    runScenario({
      projectDir: work.dir,
      bundle: wallBundle,
      profile: wallProfile,
      name,
      requiredCapabilities: ["selectors.test-id", "tree.inspect"],
      steps: [
        { id: "settle-wall", op: "settle" },
        { id: "capture-wall", op: "capture", captureId: "wall" },
      ],
    });
  const wallA = await wallRun("wall-a");
  const wallB = await wallRun("wall-b");
  const wallEnv = JSON.parse(await readFile(path.join(wallA.out, "environment.json"), "utf8"));
  assert.deepEqual(wallEnv.crypto, { source: "os-csprng" });
  const wallTreeA = await readTree(wallA.out, "wall");
  const wallTreeB = await readTree(wallB.out, "wall");
  const wallUiA = getNode(wallTreeA, "ui-uuid").text;
  const wallUiB = getNode(wallTreeB, "ui-uuid").text;
  const wallWorkerA = getNode(wallTreeA, "worker-uuid").text;
  const wallWorkerB = getNode(wallTreeB, "worker-uuid").text;
  assert.match(wallUiA, uuidV4Pattern);
  assert.match(wallUiB, uuidV4Pattern);
  assert.match(wallWorkerA, uuidV4Pattern);
  assert.match(wallWorkerB, uuidV4Pattern);
  assert.notEqual(wallUiA, wallUiB, "wall-clock UI crypto must draw from OS CSPRNG");
  assert.notEqual(
    wallWorkerA,
    wallWorkerB,
    "wall-clock LockstepWorker crypto must draw from OS CSPRNG",
  );
});

test("preview schedules setInterval and AbortSignal.timeout over virtual time, clamps 0ms, supports cross-cancellation, and retires keep-alive intervals cleanly", async t => {
  const work = await createTempWorkspace("preview-intervals-");
  t.after(() => work.cleanup());

  const intervalAppSource = `
import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { startKeepAlive } from "fake-fiber-runtime";

export const hostApiVersion = 1;

export function mount(root: NativeNode) {
  let retired = false;
  const startMs = Date.now();
  const [zeroTicks, setZeroTicks] = createSignal("");
  const [periodicTicks, setPeriodicTicks] = createSignal("");
  const [crossCount, setCrossCount] = createSignal(0);
  const [sameBatchCount, setSameBatchCount] = createSignal(0);
  const [timeoutStatus, setTimeoutStatus] = createSignal("pending");
  const [keepAliveTicks, setKeepAliveTicks] = createSignal(0);

  // Deliberately uncleaned keep-alive interval via bundled library: session retirement must stop it.
  startKeepAlive(() => {
    if (retired) throw new Error("retired-interval-fired");
    setKeepAliveTicks(n => n + 1);
  }, 25);

  // 0ms interval clamps to 1ms repeat cadence and self-cancels cleanly on tick 3.
  const zeroLog: number[] = [];
  const zeroId = setInterval(() => {
    zeroLog.push(Date.now() - startMs);
    setZeroTicks(zeroLog.join(","));
    if (zeroLog.length >= 3) clearInterval(zeroId);
  }, 0);

  // 20ms interval fires at exact virtual deadlines and self-cancels on tick 3.
  const periodicLog: number[] = [];
  const periodicId = setInterval(() => {
    periodicLog.push(Date.now() - startMs);
    setPeriodicTicks(periodicLog.join(","));
    if (periodicLog.length >= 3) clearInterval(periodicId);
  }, 20);

  // Cross-cancellation: clearTimeout cancels an interval created by setInterval.
  const crossId = setInterval(() => setCrossCount(n => n + 1), 15);
  clearTimeout(crossId);

  // Same-deadline batch cancellation: cancelling an interval while its tick is already ready stops it.
  let sameBatchId = 0;
  setTimeout(() => clearInterval(sameBatchId), 10);
  sameBatchId = setInterval(() => setSameBatchCount(n => n + 1), 10);

  // AbortSignal.timeout backed by host virtual timer.
  const deadline = AbortSignal.timeout(30);
  deadline.addEventListener("abort", () => {
    const name = deadline.reason instanceof DOMException ? deadline.reason.name : "NON_DOM";
    setTimeoutStatus(\`aborted:\${name}:\${Date.now() - startMs}\`);
  });

  const dispose = renderApp(
    () => (
      <column>
        <text testId="zero-ticks">{zeroTicks()}</text>
        <text testId="periodic-ticks">{periodicTicks()}</text>
        <text testId="cross-count">{String(crossCount())}</text>
        <text testId="same-batch-count">{String(sameBatchCount())}</text>
        <text testId="timeout-status">{timeoutStatus()}</text>
        <text testId="keepalive-ticks">{String(keepAliveTicks())}</text>
      </column>
    ),
    root,
  );
  return () => {
    retired = true;
    dispose();
  };
}
`;

  const bundle = await buildFixtureApp(
    path.join(work.dir, "app"),
    "interval-preview",
    intervalAppSource,
    {
      rawSource: true,
      files: {
        "node_modules/fake-fiber-runtime/package.json": fakeFiberPackageJson,
        "node_modules/fake-fiber-runtime/index.d.ts": fakeFiberDts,
        "node_modules/fake-fiber-runtime/index.mjs": fakeFiberMjs,
      },
    },
  );

  const assertText = (id, testId, equals) => ({
    id,
    op: "assert",
    target: { surface: "main", testId },
    check: { property: "text", equals },
  });

  const { out, result } = await runScenario({
    projectDir: work.dir,
    bundle,
    profile: functionalProfile,
    name: "interval-lifecycle",
    requiredCapabilities: ["virtual-time", "surface.recreate", "selectors.test-id", "tree.inspect"],
    steps: [
      { id: "initial-settle", op: "settle" },
      { id: "adv-5", op: "clock.advance", byMs: 5 },
      assertText("check-zero", "zero-ticks", "1,2,3"),
      assertText("check-timeout-pending-5", "timeout-status", "pending"),
      { id: "adv-15", op: "clock.advance", byMs: 15 },
      assertText("check-cross", "cross-count", "0"),
      assertText("check-same-batch", "same-batch-count", "0"),
      assertText("check-periodic-20", "periodic-ticks", "20"),
      assertText("check-timeout-pending-20", "timeout-status", "pending"),
      { id: "adv-15-more", op: "clock.advance", byMs: 15 },
      assertText("check-timeout-fired", "timeout-status", "aborted:TimeoutError:30"),
      assertText("check-keepalive-1", "keepalive-ticks", "1"),
      { id: "adv-40-more", op: "clock.advance", byMs: 40 },
      assertText("check-periodic-done", "periodic-ticks", "20,40,60"),
      { id: "recreate", op: "surface.recreate", surface: "main" },
      { id: "adv-after-recreate", op: "clock.advance", byMs: 80 },
      assertText("check-gen2-periodic", "periodic-ticks", "20,40,60"),
      assertText("check-gen2-timeout", "timeout-status", "aborted:TimeoutError:30"),
    ],
  });

  assert.equal(result.generation, 2);
  assert.equal(result.teardown.clean, true);
  assert.deepEqual(result.teardown.resources, emptyResources);

  const rows = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
    .trim()
    .split("\n")
    .map(JSON.parse);
  const initialSettle = rows.find(row => row.id === "initial-settle");
  assert.equal(initialSettle.result.currentWorkSettled, true);
  assert.equal(initialSettle.result.timeUs, 0);
  assert.equal(initialSettle.result.nextNativeDeadlineUs, 1000);

  const recreate = rows.find(row => row.op === "surface.recreate").result;
  assert.equal(recreate.retired.clean, true);
  assert.ok(
    recreate.retired.before.timers >= 1,
    "keep-alive interval should be live before retirement",
  );
  assert.equal(recreate.retired.resources.timers, 0);
  assert.deepEqual(recreate.retired.resources, emptyResources);
});

test("pure-shell preview (Scheduler::Shell) runs setInterval and AbortSignal.timeout with virtual-clock parity and clean retirement", async t => {
  const work = await createTempWorkspace("preview-shell-intervals-");
  t.after(() => work.cleanup());

  const shellProfile = await writeDerivedProfile(work.dir, "pure-shell.json", {
    pureShell: true,
  });

  const shellAppSource = `
import { For, LayerSurface, createSignal, renderShell, useMonitors } from "@hewel/zgui";

export const hostApiVersion = 1;

export function mount() {
  return renderShell(() => {
    const monitors = useMonitors();
    const startMs = Date.now();
    const [ticks, setTicks] = createSignal("none");
    const [timeoutText, setTimeoutText] = createSignal("pending");

    const log: number[] = [];
    const id = setInterval(() => {
      log.push(Date.now() - startMs);
      setTicks(log.join(","));
      if (log.length >= 3) clearInterval(id);
    }, 15);

    // Leave a parked keep-alive interval active through teardown.
    setInterval(() => {}, 100);

    const timeout = AbortSignal.timeout(25);
    timeout.addEventListener("abort", () => {
      const name = timeout.reason instanceof DOMException ? timeout.reason.name : "NON_DOM";
      setTimeoutText(\`\${name}:\${Date.now() - startMs}\`);
    });

    return (
      <For each={monitors()} keyed={monitor => monitor.id}>
        {monitor => (
          <LayerSurface
            name="bar"
            output={monitor().id}
            anchor={["top", "left", "right"]}
            height={80}
          >
            <column>
              <text testId="shell-ticks">{ticks()}</text>
              <text testId="shell-timeout">{timeoutText()}</text>
            </column>
          </LayerSurface>
        )}
      </For>
    );
  });
}
`;

  const bundle = await buildFixtureApp(
    path.join(work.dir, "shell-app"),
    "shell-intervals",
    shellAppSource,
    {
      rawSource: true,
      capabilities: { shellSurfaces: true },
    },
  );

  const leftMonitor = {
    id: "left",
    name: "Left",
    x: 0,
    y: 0,
    width: 240,
    height: 200,
    scale: 1,
    refreshRateMilliHz: 60000,
  };

  const { result } = await runScenario({
    projectDir: work.dir,
    bundle,
    profile: shellProfile,
    name: "shell-intervals",
    requiredCapabilities: ["virtual-time", "surface.multiple", "selectors.test-id", "tree.inspect"],
    steps: [
      { id: "plug", op: "monitors.set", monitors: [leftMonitor] },
      { id: "adv-50", op: "clock.advance", byMs: 50 },
      {
        id: "assert-ticks",
        op: "assert",
        target: { surface: "bar", testId: "shell-ticks" },
        check: { property: "text", equals: "15,30,45" },
      },
      {
        id: "assert-timeout",
        op: "assert",
        target: { surface: "bar", testId: "shell-timeout" },
        check: { property: "text", equals: "TimeoutError:25" },
      },
    ],
  });

  assert.equal(result.teardown.clean, true);
  assert.deepEqual(result.teardown.resources, emptyResources);
});
