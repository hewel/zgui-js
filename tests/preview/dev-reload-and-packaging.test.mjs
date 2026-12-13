import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdir, readFile, realpath, writeFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { buildApplication, resolveApplication } from "../../packages/build/src/index.ts";
import {
  createTempWorkspace,
  getNode,
  nativeHostBinary,
  pixelAt,
  readMetrics,
  readPng,
  readTree,
  runScenario,
  workspaceRoot,
  writeJson,
} from "./harness.mjs";

let stepSeq = 0;
const sid = () => `s-${++stepSeq}`;
const click = testId => ({
  id: sid(),
  op: "pointer.click",
  target: { surface: "main", testId },
  button: "primary",
});
const clicks = (...ids) => ids.map(click);
const check = (testId, property, equals) => ({
  id: sid(),
  op: "assert",
  target: { surface: "main", testId },
  check: { property, equals },
});
const texts = map => Object.entries(map).map(([id, val]) => check(id, "text", val));
const advance = byMs => ({ id: sid(), op: "clock.advance", byMs });
const capture = (captureId, surface = "main") => ({ id: sid(), op: "capture", captureId, surface });
const reload = (bundle, expect = "accepted") => ({
  id: sid(),
  op: "lifecycle.reload",
  bundle,
  expect,
});

const SPLIT_CAPS = ["pixels", "virtual-time", "selectors.test-id", "input.pointer", "tree.inspect"];
const RELOAD_CAPS = [...SPLIT_CAPS, "lifecycle.reload"];

async function withTemp(t, prefix) {
  const temp = await createTempWorkspace(prefix);
  t.after(() => temp.cleanup());
  return temp.dir;
}

const readJsonLines = async file =>
  (await readFile(file, "utf8")).trim().split("\n").map(JSON.parse);

function assertTreeTexts(tree, expected) {
  for (const [id, text] of Object.entries(expected)) assert.equal(getNode(tree, id).text, text);
}

async function scaffoldApp(
  dir,
  name,
  { main, files = {}, zgui, include = ["src/**/*.ts", "src/**/*.tsx"] },
) {
  await mkdir(path.join(dir, "src"), { recursive: true });
  await writeFile(path.join(dir, "src/main.tsx"), main);
  for (const [relPath, content] of Object.entries(files)) {
    const dest = path.join(dir, relPath);
    await mkdir(path.dirname(dest), { recursive: true });
    await writeFile(dest, content);
  }
  await writeJson(path.join(dir, "package.json"), {
    name,
    private: true,
    type: "module",
    ...(zgui ? { zgui } : {}),
  });
  await writeJson(path.join(dir, "tsconfig.json"), {
    extends: path.join(workspaceRoot, "packages/ui/tsconfig.native.json"),
    include,
  });
  return dir;
}

async function buildApp(
  dir,
  name,
  { development = false, bytecode = false, hostExecutable, ...spec },
) {
  await scaffoldApp(dir, name, spec);
  return buildApplication(name, {
    appDirectory: dir,
    development,
    ...(bytecode ? { bytecode } : {}),
    ...(hostExecutable ? { hostExecutable } : {}),
  });
}

const COMPUTE_WORKER_SOURCE = `declare function postMessage(payload: unknown): void;
export function onMessage(msg: { values: number[]; tag?: string }) {
  const g = globalThis as Record<string, unknown>;
  const isolated = g.__zgui === undefined && g.__zguiServices === undefined && g.__zguiDevState === undefined && g.setTimeout === undefined;
  const total = msg.values.reduce((acc, n) => acc + n, 0);
  postMessage({ tag: msg.tag ?? "calc", total, isolated, now: Date.now(), rand: Math.floor(Math.random() * 100000) });
}\n`;

const LAZY_COMPUTE_ROUTE_SOURCE = `import { Button, createSignal } from "@hewel/zgui";
import { spawnWorker } from "@hewel/zgui-services";
export function ComputeRoutePanel() {
  const [result, setResult] = createSignal("worker:pending");
  const worker = spawnWorker("compute", {
    onMessage(payload) {
      const d = payload as { tag: string; total: number; isolated: boolean };
      setResult(\`worker:\${d.tag}=\${d.total}|isolated=\${String(d.isolated)}\`);
    },
    onError(err) { setResult(\`worker-err:\${err.code}:\${err.message}\`); },
  });
  worker.postMessage({ tag: "sum", values: [10, 20, 12] });
  let nonPlainErr = "plain:unexpected-allow";
  try { worker.postMessage({ fn: () => "nope" }); } catch { nonPlainErr = "plain:rejected"; }
  return (
    <column style={{ gap: "6px" }}>
      <label testId="lazy-worker-result">{result()}</label>
      <label testId="lazy-nonplain-check">{nonPlainErr}</label>
      <Button testId="btn-worker-inflight" onClick={() => { worker.postMessage({ tag: "late-job", values: [1, 2, 3] }); }}>Post Late Job</Button>
    </column>
  );
}\n`;

// Unified RouterProvider + createDevState app shared across dev-reload, prod-reload, and staged-reload gate tests.
function makeReloadSource({
  banner,
  version = 1,
  throwInMount = false,
  sideEffectsOnThrow = false,
  openSse = false,
  hasLazyCompute = false,
}) {
  const serviceImports = [
    ...(sideEffectsOnThrow ? ["httpRequest", "spawnWorker"] : []),
    ...(openSse ? ["openEventStream"] : []),
  ];
  const computeView = hasLazyCompute
    ? `function ComputeHostView() {
         const [Panel, setPanel] = createSignal<(() => unknown) | null>(null);
         void import("./lazy-compute").then(mod => { setPanel(() => mod.ComputeRoutePanel); });
         return <column style={{ gap: "6px" }}><label testId="view-name">compute</label><Show when={Panel()}>{Comp => (Comp()() as unknown as NativeNode)}</Show></column>;
       }`
    : 'function ComputeHostView() { return <label testId="view-name">compute-placeholder</label>; }';
  const beforeMount = throwInMount
    ? `${
        sideEffectsOnThrow
          ? `void httpRequest({ url: "https://api.example.com/rejected-side-effect" }).promise.catch(() => {});
             spawnWorker("compute").postMessage({ tag: "must-not-run", values: [99] });`
          : ""
      }
       throw new Error("intentional candidate mount failure");`
    : "";
  return `import { Button, ${hasLazyCompute ? "Show, " : ""}createDevState, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { createRouter, Outlet, RouterProvider, useLocation, useRouter } from "@hewel/zgui/router";
${serviceImports.length ? `import { ${serviceImports.join(", ")} } from "@hewel/zgui-services";` : ""}
export const hostApiVersion = 1;
function Page(props: { name: string }) { return <label testId="route-page">{props.name}</label>; }
${computeView}
function Shell() {
  const router = useRouter(), loc = useLocation();
  const [count, setCount] = createDevState<number>("counter", 0, { version: ${version} });
  const [note, setNote] = createDevState<string>("note", "init", { version: ${version} });
  const [rejectMsg, setRejectMsg] = createDevState<string>("rejectMsg", "ok", { version: ${version} });
  const [clicks, setClicks] = createSignal(0);
  const [sseLog, setSseLog] = createSignal("sse:none");
  ${openSse ? 'const rx: string[] = []; openEventStream({ url: "https://api.example.com/stream" }, { onMessage(ev) { rx.push(ev.data); setSseLog(`sse:${rx.join(",")}`); } });' : ""}
  const tryBadState = () => {
    try { (setNote as unknown as (v: unknown) => void)({ fn: () => "closure" }); setRejectMsg("accepted-bad"); }
    catch {
      try { (setNote as unknown as (v: unknown) => void)(Promise.resolve(1)); setRejectMsg("accepted-promise"); }
      catch { setRejectMsg("rejected-non-plain"); }
    }
  };
  return (
    <column style={{ width: "100%", height: "100%", padding: "12px", gap: "6px" }}>
      <label testId="banner">${banner}</label>
      <label testId="counter-val">{\`count:\${count()}\`}</label>
      <label testId="note-val">{\`note:\${note()}\`}</label>
      <label testId="reject-val">{rejectMsg()}</label>
      <label testId="clicks-val">{\`clicks:\${clicks()}\`}</label>
      <label testId="sse-log">{sseLog()}</label>
      <label testId="router-loc">{\`\${loc().pathname}|\${router.canGoBack()}|\${router.canGoForward()}\`}</label>
      <Outlet />
      <row style={{ gap: "8px" }}>
        <Button testId="btn-inc" onClick={() => setCount(c => c + 1)}>Inc</Button>
        <Button testId="btn-note" onClick={() => setNote("saved-draft")}>Note</Button>
        <Button testId="btn-bad-state" onClick={tryBadState}>Bad</Button>
        <Button testId="btn-click" onClick={() => setClicks(c => c + 1)}>Ping</Button>
      </row>
      <row style={{ gap: "8px" }}>
        <Button testId="nav-docs" onClick={() => { void router.navigate("/docs/wave2"); }}>Docs</Button>
        <Button testId="nav-settings" onClick={() => { void router.navigate("/settings"); }}>Settings</Button>
        <Button testId="nav-compute" onClick={() => { void router.navigate("/compute"); }}>Compute</Button>
        <Button testId="nav-back" onClick={() => { void router.back(); }}>Back</Button>
        <Button testId="nav-forward" onClick={() => { void router.forward(); }}>Forward</Button>
      </row>
    </column>
  );
}
export function mount(root: NativeNode): () => void {
  ${beforeMount}
  const router = createRouter([
    { path: "/home", component: () => <Page name="Home" /> },
    { path: "/docs/:slug", component: () => <Page name="Docs" /> },
    { path: "/settings", component: () => <Page name="Settings" /> },
    { path: "/compute", component: ComputeHostView },
  ], { initialPath: "/home" });
  return renderApp(() => <RouterProvider router={router}><Shell /></RouterProvider>, root);
}\n`;
}

test(
  "dev reload preserves createDevState + router stack, rolls back rejected candidates, and cold-starts on mismatch",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-dev-reload-");
    const buildVariant = (sub, opts, capabilities) =>
      buildApp(path.join(dir, sub), "dev-reload-app", {
        main: makeReloadSource(opts),
        development: true,
        ...(capabilities ? { zgui: { capabilities } } : {}),
      });

    const v1 = await buildVariant("v1", { banner: "v1" });
    const v2Bad = await buildVariant("v2-bad", { banner: "v2-bad", throwInMount: true });
    const v2Good = await buildVariant("v2-good", { banner: "v2-good" });
    const v3Ver = await buildVariant("v3-ver", { banner: "v3-ver", version: 2 });
    const v4Cap = await buildVariant(
      "v4-cap",
      { banner: "v4-cap", version: 2 },
      { clipboard: { read: true } },
    );

    const { result } = await runScenario({
      projectDir: dir,
      bundle: v1.dist,
      name: "dev-reload-flow",
      requiredCapabilities: RELOAD_CAPS,
      steps: [
        advance(40),
        ...texts({ banner: "v1", "counter-val": "count:0", "router-loc": "/home|false|false" }),
        ...clicks(
          "btn-inc",
          "btn-inc",
          "btn-inc",
          "btn-note",
          "btn-bad-state",
          "nav-docs",
          "nav-settings",
          "nav-back",
        ),
        advance(20),
        ...texts({
          "counter-val": "count:3",
          "note-val": "note:saved-draft",
          "reject-val": "rejected-non-plain",
          "router-loc": "/docs/wave2|true|true",
        }),
        // Rejected reload rolls back cleanly; predecessor stays mounted and interactive.
        reload(v2Bad.dist, "rejected"),
        advance(20),
        check("banner", "text", "v1"),
        click("btn-inc"),
        advance(20),
        ...texts({ "counter-val": "count:4", "router-loc": "/docs/wave2|true|true" }),
        // Accepted reload preserves counter, note, and router history stack.
        reload(v2Good.dist, "accepted"),
        advance(40),
        ...texts({
          banner: "v2-good",
          "counter-val": "count:4",
          "note-val": "note:saved-draft",
          "router-loc": "/docs/wave2|true|true",
        }),
        click("nav-forward"),
        advance(20),
        check("router-loc", "text", "/settings|true|false"),
        // Version bump resets createDevState slots while keeping router history.
        reload(v3Ver.dist, "accepted"),
        advance(40),
        ...texts({
          banner: "v3-ver",
          "counter-val": "count:0",
          "note-val": "note:init",
          "router-loc": "/settings|true|false",
        }),
        // Capability digest mismatch forces a full cold start.
        click("btn-inc"),
        advance(20),
        check("counter-val", "text", "count:1"),
        reload(v4Cap.dist, "accepted"),
        advance(40),
        ...texts({ banner: "v4-cap", "counter-val": "count:0", "router-loc": "/home|false|false" }),
      ],
    });
    assert.equal(result.teardown?.clean, true);
  },
);

test(
  "production build degrades createDevState and router dev preservation to plain no-ops",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-prod-reload-");
    const prodV1 = await buildApp(path.join(dir, "prod-v1"), "prod-reload-app", {
      main: makeReloadSource({ banner: "prod-v1" }),
    });
    const prodV2 = await buildApp(path.join(dir, "prod-v2"), "prod-reload-app", {
      main: makeReloadSource({ banner: "prod-v2" }),
    });
    const { result } = await runScenario({
      projectDir: dir,
      bundle: prodV1.dist,
      name: "prod-reload-noop",
      requiredCapabilities: RELOAD_CAPS,
      steps: [
        advance(40),
        ...clicks("btn-inc", "btn-inc", "nav-docs"),
        advance(20),
        ...texts({ "counter-val": "count:2", "router-loc": "/docs/wave2|true|false" }),
        reload(prodV2.dist, "accepted"),
        advance(40),
        ...texts({
          banner: "prod-v2",
          "counter-val": "count:0",
          "router-loc": "/home|false|false",
        }),
      ],
    });
    assert.equal(result.teardown?.clean, true);
  },
);

test(
  "CSS-only live reload hot-swaps Stylo stylesheets without restarting the JS session or losing local signals",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-css-live-reload-");
    const buildCssVariant = (sub, { label, rgb }) =>
      buildApp(path.join(dir, sub), "css-hot-app", {
        development: true,
        files: {
          "src/Swatch.module.css": `.swatch { width: 120px; height: 60px; background: ${rgb}; }\n`,
        },
        main: `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
        import styles from "./Swatch.module.css";
        export const hostApiVersion = 1;
        function App() {
          const [localCount, setLocalCount] = createSignal(0);
          return (<box style={{ display: "flex", "flex-direction": "column", gap: "12px", padding: "20px" }}>
            <text testId="build-label">${label}</text>
            <text testId="local-count">local:{localCount()}</text>
            <box testId="btn-inc" onClick={() => setLocalCount(n => n + 1)}><text>Inc</text></box>
            <box testId="swatch" class={styles.swatch} />
          </box>);
        }
        export function mount(root: NativeNode) { return renderApp(() => <App />, root); }\n`,
      });

    const v1Red = await buildCssVariant("v1-red", { label: "v1", rgb: "rgb(220, 40, 40)" });
    const v2Green = await buildCssVariant("v2-green", { label: "v1", rgb: "rgb(30, 185, 85)" });
    const v3Js = await buildCssVariant("v3-js", { label: "v3", rgb: "rgb(40, 100, 220)" });

    const { result, out } = await runScenario({
      projectDir: dir,
      bundle: v1Red.dist,
      name: "css-only-live-reload",
      width: 480,
      height: 320,
      scale: 1,
      requiredCapabilities: SPLIT_CAPS,
      steps: [
        advance(40),
        ...clicks("btn-inc", "btn-inc"),
        advance(20),
        check("local-count", "text", "local:2"),
        capture("before-css"),
        reload(v2Green.dist, "accepted"),
        advance(20),
        ...texts({ "local-count": "local:2", "build-label": "v1" }),
        capture("after-css"),
        reload(v3Js.dist, "accepted"),
        advance(40),
        ...texts({ "build-label": "v3", "local-count": "local:0" }),
      ],
    });
    assert.equal(result.teardown?.clean, true, JSON.stringify(result.teardown));

    const reloadSteps = (await readJsonLines(path.join(out, "steps.jsonl"))).filter(
      s => s.op === "lifecycle.reload",
    );
    assert.equal(reloadSteps.length, 2);
    assert.equal(reloadSteps[0].result?.generation, 1);
    assert.equal(reloadSteps[0].result?.cssOnly, true);
    assert.equal(reloadSteps[1].result?.generation, 2);
    assert.equal(reloadSteps[1].result?.cssOnly, undefined);

    const swatch = getNode(await readTree(out, "after-css"), "swatch");
    const cx = Math.round(swatch.boundsLogical.x + swatch.boundsLogical.width / 2);
    const cy = Math.round(swatch.boundsLogical.y + swatch.boundsLogical.height / 2);
    const beforePx = pixelAt(await readPng(path.join(out, "captures/before-css.png")), cx, cy);
    const afterPx = pixelAt(await readPng(path.join(out, "captures/after-css.png")), cx, cy);
    assert.ok(beforePx[0] > 180 && beforePx[1] < 80, `expected red, got rgba(${beforePx})`);
    assert.ok(afterPx[1] > 150 && afterPx[0] < 80, `expected green, got rgba(${afterPx})`);
  },
);

test(
  "staged reload gate: SSE retirement, zero-send rollback, lazy chunk, lockstep worker, and clean teardown",
  { timeout: 90000 },
  async t => {
    const dir = await withTemp(t, "preview-wave2-gate-");
    const buildGate = (sub, opts) =>
      buildApp(path.join(dir, sub), "wave2-gate-app", {
        development: true,
        main: makeReloadSource(opts),
        files: {
          "src/workers/compute.ts": COMPUTE_WORKER_SOURCE,
          ...(opts.hasLazyCompute ? { "src/lazy-compute.tsx": LAZY_COMPUTE_ROUTE_SOURCE } : {}),
        },
        zgui: {
          id: "dev.test.wave2-gate",
          capabilities: { network: { origins: ["https://api.example.com"] } },
          workers: { compute: "src/workers/compute.ts" },
        },
      });

    const v1 = await buildGate("v1", { banner: "gen-1", openSse: true });
    const v2Rejected = await buildGate("v2-rejected", {
      banner: "gen-2-bad",
      throwInMount: true,
      sideEffectsOnThrow: true,
    });
    const v2Accepted = await buildGate("v2-accepted", { banner: "gen-2-ok", hasLazyCompute: true });
    const v3Final = await buildGate("v3-final", { banner: "gen-3-final" });

    assert.ok(Array.isArray(v2Accepted.manifest.chunks) && v2Accepted.manifest.chunks.length >= 1);
    assert.deepEqual(v2Accepted.manifest.workers, [
      { name: "compute", path: "workers/compute.mjs", sourceMap: "workers/compute.mjs.map" },
    ]);

    const fixturePath = path.join(dir, "fixture.json");
    await writeJson(fixturePath, {
      schemaVersion: 1,
      id: "wave2-gate-fixture",
      services: {
        network: {
          http: [],
          sse: [
            {
              url: "https://api.example.com/stream",
              atMs: 0,
              events: [
                { kind: "message", atMs: 10, data: "tick-1" },
                { kind: "message", atMs: 50, data: "tick-2" },
                { kind: "message", atMs: 120, data: "late-after-reload" },
              ],
            },
          ],
        },
      },
      events: [],
    });

    const { result, out } = await runScenario({
      projectDir: dir,
      bundle: v1.dist,
      fixture: fixturePath,
      name: "wave2-gate",
      requiredCapabilities: RELOAD_CAPS,
      steps: [
        advance(20),
        ...texts({ banner: "gen-1", "sse-log": "sse:tick-1" }),
        ...clicks("btn-note", "nav-docs"),
        advance(10),
        ...texts({ "note-val": "note:saved-draft", "router-loc": "/docs/wave2|true|false" }),
        // Rejected candidate fails mount; staged deferral prevents unscripted HTTP/worker sends.
        reload(v2Rejected.dist, "rejected"),
        click("btn-click"),
        advance(35),
        ...texts({ banner: "gen-1", "clicks-val": "clicks:1", "sse-log": "sse:tick-1,tick-2" }),
        // Accepted reload retires SSE stream, preserves devState/router, lazy-loads chunk + worker.
        reload(v2Accepted.dist, "accepted"),
        advance(80),
        ...texts({
          banner: "gen-2-ok",
          "note-val": "note:saved-draft",
          "router-loc": "/docs/wave2|true|false",
          "sse-log": "sse:none",
        }),
        click("nav-compute"),
        advance(40),
        ...texts({
          "router-loc": "/compute|true|false",
          "lazy-worker-result": "worker:sum=42|isolated=true",
          "lazy-nonplain-check": "plain:rejected",
        }),
        // In-flight worker job cannot mutate Gen 3 after immediate reload.
        click("btn-worker-inflight"),
        reload(v3Final.dist, "accepted"),
        advance(40),
        ...texts({ banner: "gen-3-final", "note-val": "note:saved-draft", "sse-log": "sse:none" }),
      ],
    });
    assert.equal(result.teardown?.clean, true, JSON.stringify(result.teardown));
    assert.equal(
      (await readFile(path.join(out, "services.json"), "utf8")).includes("rejected-side-effect"),
      false,
    );
  },
);

test(
  "compute worker blocks UI/service imports, catches leaks on teardown, and rejects tampered workers",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-worker-guards-");
    const badDir = await scaffoldApp(path.join(dir, "bad-worker-app"), "bad-worker-app", {
      include: ["src/main.tsx"],
      files: {
        "src/workers/bad.ts":
          'import { readTextAsset } from "@hewel/zgui-services"; export function onMessage() { postMessage(Boolean(readTextAsset)); }\n',
      },
      main: 'import { renderApp, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { return renderApp(() => <label>ok</label>, root); }\n',
      zgui: { id: "dev.test.bad-worker", workers: { bad: "src/workers/bad.ts" } },
    });
    await assert.rejects(
      () => buildApplication("bad-worker-app", { appDirectory: badDir }),
      /Compute worker cannot import UI, Solid, or host service module/,
    );

    const leakBuild = await buildApp(path.join(dir, "leak-worker-app"), "leak-worker-app", {
      files: { "src/workers/compute.ts": COMPUTE_WORKER_SOURCE },
      zgui: { id: "dev.test.leak-worker", workers: { compute: "src/workers/compute.ts" } },
      main: `import { renderApp, type NativeNode } from "@hewel/zgui";
      import { spawnWorker } from "@hewel/zgui-services";
      export const hostApiVersion = 1;
      export function mount(root: NativeNode): () => void {
        spawnWorker("compute").postMessage({ tag: "leak", values: [1, 2] });
        return renderApp(() => <label testId="status">leaked</label>, root);
      }\n`,
    });
    const leakRun = await runScenario({
      projectDir: dir,
      bundle: leakBuild.dist,
      name: "worker-leak",
      allowFailure: true,
      requiredCapabilities: ["pixels", "virtual-time", "selectors.test-id", "tree.inspect"],
      steps: [advance(20)],
    });
    assert.equal(leakRun.result.teardown?.clean, false, "leaked worker must fail teardown");
    assert.equal(leakRun.result.teardown?.resources?.workers, 1);

    await writeFile(
      path.join(leakBuild.dist, "workers/compute.mjs"),
      "export function onMessage() {}\n",
    );
    const tamperedRun = await runScenario({
      projectDir: dir,
      bundle: leakBuild.dist,
      name: "worker-tampered",
      allowFailure: true,
      requiredCapabilities: ["pixels", "virtual-time"],
      steps: [advance(10)],
    });
    assert.equal(tamperedRun.result.firstError?.code, "E_BUNDLE");
  },
);

test(
  "sealed JS code-splitting merges CSS statically, lowers initial heap, lazy-loads chunks, and rejects tampering",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-code-split-");
    const sharedFiles = {
      "src/heavy-route.module.css":
        ".card { padding: 12px; background-color: #1e3a5f; color: #ffffff; }\n",
      "src/heavy-route.tsx": `import styles from "./heavy-route.module.css";
      const TABLE = Array.from({ length: 4000 }, (_, i) => \`lazy-row-\${i}-\${"x".repeat(48)}\`);
      export function HeavyPanel() {
        return <box testId="lazy-panel" class={styles.card}><label testId="lazy-panel-text">{\`Loaded \${TABLE.length} rows (\${TABLE[0]})\`}</label></box>;
      }\n`,
    };
    const splitMain = `import { Button, Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
    import { createRouter, Outlet, RouterProvider, useRouter } from "@hewel/zgui/router";
    export const hostApiVersion = 1;
    function HomeView() { return <label testId="home-label">Home Ready</label>; }
    function HeavyRouteView() {
      const [Panel, setPanel] = createSignal<(() => unknown) | null>(null);
      const [status, setStatus] = createSignal("loading");
      void import("./heavy-route").then(mod => { setPanel(() => mod.HeavyPanel); setStatus("loaded"); });
      return <column style={{ gap: "8px" }}><label testId="lazy-status">{status()}</label><Show when={Panel()}>{Comp => (Comp()() as unknown as NativeNode)}</Show></column>;
    }
    function AppShell() {
      const router = useRouter();
      return (<column style={{ width: "100%", height: "100%", padding: "16px", gap: "10px" }}>
        <row style={{ gap: "8px" }}><Button testId="go-heavy" onClick={() => { void router.navigate("/heavy"); }}>Open Heavy Route</Button></row>
        <Outlet />
      </column>);
    }
    export function mount(root: NativeNode): () => void {
      const router = createRouter([{ path: "/", component: HomeView }, { path: "/heavy", component: HeavyRouteView }], { initialPath: "/" });
      return renderApp(() => <RouterProvider router={router}><AppShell /></RouterProvider>, root);
    }\n`;
    const eagerMain = `import { renderApp, type NativeNode } from "@hewel/zgui";
    import { HeavyPanel } from "./heavy-route";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode): () => void {
      return renderApp(() => <column style={{ width: "100%", height: "100%", padding: "16px" }}><label testId="home-label">Eager Ready</label><HeavyPanel /></column>, root);
    }\n`;

    const splitBuild = await buildApp(path.join(dir, "split-app"), "split-app", {
      files: sharedFiles,
      main: splitMain,
    });
    const eagerBuild = await buildApp(path.join(dir, "eager-app"), "eager-app", {
      files: sharedFiles,
      main: eagerMain,
    });

    assert.ok(Array.isArray(splitBuild.manifest.chunks) && splitBuild.manifest.chunks.length >= 1);
    for (const chunk of splitBuild.manifest.chunks) {
      assert.ok(
        splitBuild.manifest.artifactDigests[chunk.path],
        `missing digest for ${chunk.path}`,
      );
      assert.ok(
        splitBuild.manifest.artifactDigests[chunk.sourceMap],
        `missing digest for ${chunk.sourceMap}`,
      );
    }
    assert.ok((await readFile(path.join(splitBuild.dist, "app.css"), "utf8")).includes("#1e3a5f"));
    assert.equal(eagerBuild.manifest.chunks, undefined);

    const splitIdle = await runScenario({
      projectDir: dir,
      bundle: splitBuild.dist,
      name: "split-idle",
      requiredCapabilities: SPLIT_CAPS,
      steps: [advance(20), check("home-label", "text", "Home Ready")],
    });
    const eagerIdle = await runScenario({
      projectDir: dir,
      bundle: eagerBuild.dist,
      name: "eager-idle",
      requiredCapabilities: SPLIT_CAPS,
      steps: [advance(20), check("home-label", "text", "Eager Ready")],
    });
    const splitHeap = (await readMetrics(splitIdle.out)).jsHeapBytes;
    const eagerHeap = (await readMetrics(eagerIdle.out)).jsHeapBytes;
    assert.ok(
      splitHeap < eagerHeap,
      `expected split initial JS heap (${splitHeap}) < eager (${eagerHeap})`,
    );

    const nav = await runScenario({
      projectDir: dir,
      bundle: splitBuild.dist,
      name: "split-nav",
      requiredCapabilities: SPLIT_CAPS,
      steps: [
        advance(20),
        click("go-heavy"),
        advance(40),
        check("lazy-status", "text", "loaded"),
        check("lazy-panel", "exists", true),
      ],
    });
    assert.equal(nav.result.teardown?.clean, true);

    await writeFile(
      path.join(splitBuild.dist, splitBuild.manifest.chunks[0].path),
      "export const tampered = true;\n",
    );
    const tampered = await runScenario({
      projectDir: dir,
      bundle: splitBuild.dist,
      name: "split-tampered",
      allowFailure: true,
      requiredCapabilities: SPLIT_CAPS,
      steps: [advance(20)],
    });
    assert.equal(tampered.result.firstError?.code, "E_BUNDLE");
  },
);

test(
  "Ibex bytecode built with --host-root executes entry, lazy chunk, and worker and rejects tampering",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-bytecode-");
    const appDir = await scaffoldApp(path.join(dir, "app"), "bytecode-demo", {
      zgui: { workers: { calc: "src/workers/calc.ts" } },
      files: {
        "src/workers/calc.ts": COMPUTE_WORKER_SOURCE,
        "src/lazy-chunk.tsx":
          'export function LazyGreeting() { return <text testId="lazy-text">Lazy Bytecode Chunk OK</text>; }\n',
      },
      main: `import { Button, Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
      import { spawnWorker } from "@hewel/zgui-services";
      export const hostApiVersion = 1;
      function BytecodeApp() {
        const [LazyComp, setLazyComp] = createSignal<(() => unknown) | null>(null);
        const [workerResult, setWorkerResult] = createSignal("worker:idle");
        const worker = spawnWorker("calc", { onMessage(p) { setWorkerResult(\`worker:sum=\${(p as { total: number }).total}\`); } });
        return (<column style={{ width: "100%", height: "100%", padding: "16px", gap: "8px" }}>
          <text testId="entry-status">Bytecode Entry Ready</text>
          <text testId="worker-status">{workerResult()}</text>
          <Show when={LazyComp()}>{Comp => Comp()() as unknown as NativeNode}</Show>
          <row style={{ gap: "8px" }}>
            <Button testId="btn-lazy" onClick={() => { void import("./lazy-chunk").then(m => { setLazyComp(() => m.LazyGreeting); }); }}>Load Chunk</Button>
            <Button testId="btn-worker" onClick={() => { worker.postMessage({ values: [10, 20, 12] }); }}>Run Worker</Button>
          </row>
        </column>);
      }
      export function mount(root: NativeNode): () => void { return renderApp(() => <BytecodeApp />, root); }\n`,
    });

    execFileSync(
      process.execPath,
      [
        path.join(workspaceRoot, "packages/cli/src/cli.ts"),
        "build",
        appDir,
        "--bytecode",
        "--host-root",
        workspaceRoot,
      ],
      { cwd: dir, env: { ...process.env, CARGO_NET_OFFLINE: "true", ZGUI_JS_HOST_EXECUTABLE: "" } },
    );
    const dist = path.join(appDir, "dist");
    const manifest = JSON.parse(await readFile(path.join(dist, "manifest.json"), "utf8"));
    assert.equal(manifest.entry, "app.ibc");
    assert.equal(manifest.bytecodeFormat, "ibex-ibc-v1");
    const { engine, engineAbi, engineVersion } = JSON.parse(
      execFileSync(nativeHostBinary, ["--version", "--json"], { encoding: "utf8" }),
    );
    const revision = (
      await readFile(path.join(workspaceRoot, "vendor/ibex/REVISION"), "utf8")
    ).trim();
    assert.equal(engine, "Ibex");
    assert.equal(engineVersion, revision);
    assert.equal(manifest.engineAbi, engineAbi);
    assert.ok(manifest.chunks.length >= 1);
    assert.equal(manifest.workers.length, 1);
    for (const module of [
      { path: manifest.entry, sourceMap: manifest.sourceMap },
      ...manifest.chunks,
      ...manifest.workers,
    ]) {
      assert.ok(module.path.endsWith(".ibc"));
      assert.equal(module.sourceMap, module.path.replace(/\.ibc$/, ".mjs.map"));
      assert.ok(Object.hasOwn(manifest.artifactDigests, module.path));
      assert.ok(Object.hasOwn(manifest.artifactDigests, module.sourceMap));
      assert.equal(
        Object.hasOwn(manifest.artifactDigests, module.path.replace(/\.ibc$/, ".mjs")),
        false,
      );
    }

    const { out } = await runScenario({
      projectDir: dir,
      bundle: dist,
      name: "bytecode-exec",
      requiredCapabilities: ["pixels", "tree.inspect"],
      steps: [click("btn-lazy"), advance(30), click("btn-worker"), advance(60), capture("done")],
    });
    assertTreeTexts(await readTree(out, "done"), {
      "entry-status": "Bytecode Entry Ready",
      "lazy-text": "Lazy Bytecode Chunk OK",
      "worker-status": "worker:sum=42",
    });

    const realDist = await realpath(dist);
    const bcPath = path.join(realDist, manifest.entry);
    const bcBytes = await readFile(bcPath);
    bcBytes[0] ^= 0xff;
    await writeFile(bcPath, bcBytes);

    const tampered = await runScenario({
      projectDir: dir,
      bundle: dist,
      name: "bytecode-tampered",
      requiredCapabilities: ["pixels", "tree.inspect"],
      allowFailure: true,
      steps: [capture("never")],
    });
    assert.notEqual(tampered.result.exitCode, 0);
    assert.match(tampered.result.firstError?.message ?? "", /integrity mismatch/i);
  },
);

test(
  "bytecode and JS compiler packages preserve authored TSX sourcemap diagnostic remapping",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-sourcemap-remap-");

    // 1. Bytecode sidecar .mjs.map remapping (line 7 throws).
    const bc = await buildApp(path.join(dir, "crash-app"), "bytecode-crash", {
      bytecode: true,
      hostExecutable: nativeHostBinary,
      main: [
        "",
        'import { renderApp, type NativeNode } from "@hewel/zgui";',
        "",
        "export const hostApiVersion = 1;",
        "",
        "function explode(): string {",
        '  throw new Error("bytecode-mapped-crash");',
        "}",
        "",
        "export function mount(root: NativeNode): () => void {",
        "  return renderApp(() => <text>{explode()}</text>, root);",
        "}",
        "",
      ].join("\n"),
    });
    const bcRun = await runScenario({
      projectDir: dir,
      bundle: bc.dist,
      name: "bytecode-crash",
      requiredCapabilities: ["pixels", "tree.inspect"],
      allowFailure: true,
      steps: [capture("never")],
    });
    assert.notEqual(bcRun.result.exitCode, 0);
    const bcDiag = await readFile(path.join(bcRun.out, "diagnostics.jsonl"), "utf8");
    assert.match(bcDiag, /bytecode-mapped-crash/);
    assert.match(bcDiag, /app\/src\/main\.tsx:7:/);

    // 2. ES module diagnostics recover the exact line/col for a compiled JSX getter throw.
    const js = await buildApp(path.join(dir, "app"), "source-map", {
      include: ["src"],
      main: [
        'import { renderApp } from "@hewel/zgui";',
        'import type { NativeNode } from "@hewel/zgui";',
        "export const hostApiVersion = 1;",
        "function App() {",
        "  return (",
        "    <text>{(() => {",
        '      throw new Error("jsx-getter-boom");',
        "    })()}</text>",
        "  );",
        "}",
        "export function mount(root: NativeNode): () => void {",
        "  return renderApp(() => <App />, root);",
        "}",
        "",
      ].join("\n"),
    });
    const jsRun = await runScenario({
      projectDir: dir,
      bundle: js.dist,
      name: "compiler-sourcemap",
      width: 320,
      height: 200,
      scale: 1,
      allowFailure: true,
      requiredCapabilities: ["virtual-time"],
      steps: [advance(10)],
    });
    assert.equal(jsRun.result.exitCode, 3);
    assert.equal(jsRun.result.firstError?.code, "E_JS_EXCEPTION");
    assert.equal(jsRun.result.teardown?.clean, true, JSON.stringify(jsRun.result.teardown));

    const entry = (await readJsonLines(path.join(jsRun.out, "diagnostics.jsonl"))).find(
      item => item.diagnostic?.message === "jsx-getter-boom",
    );
    assert.ok(entry, "expected remapped exception diagnostic in diagnostics.jsonl");
    assert.equal(entry.diagnostic.mappingApplied, true);
    // The first frame points at the original `new Error(...)` expression.
    assert.match(entry.diagnostic.mappedStack, /app\/src\/main\.tsx:7:13\b/);
    assert.match(entry.diagnostic.mappedStack, /App \(app\/src\/main\.tsx:6:11\)/);
    assert.ok(!entry.diagnostic.mappedStack.includes(dir));
    assert.ok(!entry.diagnostic.mappedStack.includes(workspaceRoot));
  },
);

const INSPECTOR_SOCK = "/zgui-preview-only/dev-inspect.sock";
const edges = (top, right = top, bottom = top, left = right) => ({ top, right, bottom, left });
const makeInspectorNode = (base, borderBox, contentBox, padding, border, margin, style) => ({
  ...base,
  boxModel: { borderBox, contentBox, padding, border, margin },
  computedStyle: { visibility: "Visible", opacity: 1, ...style },
});
const INSPECTOR_SNAPSHOT = {
  readOnly: true,
  picker: {
    active: false,
    hovered: null,
    selected: { surface: "main", token: "node-2", source: "app/src/main.tsx:42:7" },
  },
  session: { generation: 3, resources: { nodes: 14, callbacks: 4, timers: 0, unixSockets: 0 } },
  telemetry: {
    maxEntryDurationUs: 310,
    jsHeapBytes: 2_621_440,
    jsHeapLiveBytes: 2_097_152,
    jsMemoryLimitBytes: 134_217_728,
    jsStackLimitBytes: 1_048_576,
  },
  profiler: {
    frameCount: 1,
    frames: [{ ordinal: 7, styleUs: 120, layoutUs: 240, paintUs: 410, totalUs: 770 }],
  },
  surfaces: [
    {
      surface: "main",
      coherent: true,
      coherenceStatus: "coherent",
      excluded: false,
      frame: {
        frameOrdinal: 7,
        phases: { styleUs: 120, layoutUs: 240, paintUs: 410, totalUs: 770 },
      },
      nodes: [
        makeInspectorNode(
          {
            token: "node-1",
            parent: null,
            kind: "box",
            testId: "root-box",
            classes: ["app-root"],
            source: "app/src/main.tsx:10:5",
            role: "Generic",
            redacted: false,
          },
          { x: 0, y: 0, width: 800, height: 600 },
          { x: 16, y: 16, width: 768, height: 568 },
          edges(16),
          edges(0),
          edges(0),
          { display: "Flex", position: "Static", fontSize: 14 },
        ),
        makeInspectorNode(
          {
            token: "node-2",
            parent: "node-1",
            kind: "input",
            testId: "secret-field",
            classes: ["password-input"],
            source: "app/src/main.tsx:42:7",
            role: "TextInput",
            text: "",
            redacted: true,
          },
          { x: 24, y: 80, width: 260, height: 36 },
          { x: 32, y: 86, width: 244, height: 24 },
          edges(6, 8),
          edges(1),
          edges(4, 0),
          { display: "Block", position: "Relative", fontSize: 13 },
        ),
      ],
    },
  ],
};

async function runInspectorUiCase(t, { development }) {
  const dir = await withTemp(
    t,
    development ? "preview-inspector-ui-dev-" : "preview-inspector-ui-",
  );
  const toggleReply = {
    ok: true,
    picker: { active: true, hovered: null, selected: INSPECTOR_SNAPSHOT.picker.selected },
  };
  const fixturePath = path.join(dir, "fixture.json");
  await writeJson(fixturePath, {
    schemaVersion: 1,
    id: "inspector-ui-fixture",
    events: [],
    services: {
      sockets: [
        {
          path: INSPECTOR_SOCK,
          framing: "line",
          send: [JSON.stringify({ op: "snapshot" })],
          events: [{ atMs: 1, kind: "message", text: JSON.stringify(INSPECTOR_SNAPSHOT) }],
        },
        {
          path: INSPECTOR_SOCK,
          framing: "line",
          send: [JSON.stringify({ op: "pick", action: "toggle" })],
          events: [{ atMs: 1, kind: "message", text: JSON.stringify(toggleReply) }],
        },
      ],
    },
  });

  const resolved = await resolveApplication(path.join(workspaceRoot, "apps/devtools/inspector"));
  const built = await buildApplication(resolved.app, {
    ...resolved,
    development,
    extraCapabilities: { unixSockets: [INSPECTOR_SOCK] },
  });

  const viewportHeight = 780;
  const { out } = await runScenario({
    projectDir: dir,
    bundle: built.dist,
    fixture: fixturePath,
    name: development ? "inspector-ui-dev" : "inspector-ui",
    width: 1240,
    height: viewportHeight,
    forbidJsDiagnostics: development,
    requiredCapabilities: ["services.fixtures", "pixels", "tree.inspect"],
    steps: [
      advance(20),
      capture("loaded"),
      click("inspector-pick-toggle"),
      advance(20),
      capture("picked"),
    ],
  });

  const loadedTree = await readTree(out, "loaded");
  assertTreeTexts(loadedTree, {
    "inspector-status": "Connected",
    "inspector-node-count": "2 nodes",
    "inspector-node-source": "app/src/main.tsx:42:7",
    "inspector-frame-phases": "120us / 240us / 410us",
    "inspector-frame-total": "770us",
    "inspector-session-stats": "gen 3 | 14 nodes",
    "inspector-js-memory": "2 MiB / 128 MiB",
  });
  assert.match(getNode(loadedTree, "inspector-node-redacted").text, /REDACTED/);

  const toolbar = getNode(loadedTree, "inspector-toolbar").boundsLogical;
  const workspaceTop = toolbar.y + toolbar.height;
  for (const id of ["inspector-tree-pane", "inspector-details-pane", "inspector-divider"]) {
    const { y, height } = getNode(loadedTree, id).boundsLogical;
    assert.ok(Math.abs(y - workspaceTop) < 1, `${id} starts at ${y}, expected ${workspaceTop}`);
    assert.ok(
      Math.abs(y + height - viewportHeight) < 1,
      `${id} ends at ${y + height}, expected ${viewportHeight}`,
    );
  }
  assert.equal(getNode(await readTree(out, "picked"), "inspector-status").text, "Picker active");
}

test(
  "self-hosted Inspector UI renders tree, source tag, box model, timings, redaction, and pick toggle",
  { timeout: 60000 },
  t => runInspectorUiCase(t, { development: false }),
);

test(
  "self-hosted Inspector UI runs cleanly under development: true without Solid reactive diagnostics",
  { timeout: 60000 },
  t => runInspectorUiCase(t, { development: true }),
);
