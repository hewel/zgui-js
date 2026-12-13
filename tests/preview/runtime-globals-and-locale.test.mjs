import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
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

let temp;
let baseProfile;

const uuidV4Pattern = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const fakeFiberFiles = {
  "node_modules/fake-fiber-runtime/package.json": JSON.stringify({
    name: "fake-fiber-runtime",
    version: "1.0.0",
    type: "module",
    types: "./index.d.ts",
    exports: { ".": { types: "./index.d.ts", default: "./index.mjs" } },
  }),
  "node_modules/fake-fiber-runtime/index.d.ts": `export function probeHostEnvironment(): string; export function startKeepAlive(onTick: () => void, ms: number): () => void;`,
  "node_modules/fake-fiber-runtime/index.mjs": `
    export function probeHostEnvironment() {
      const hasNodeHrtime = typeof process === "object" && process !== null && "hrtime" in process && typeof process.hrtime === "function";
      return hasNodeHrtime ? "node" : ("function" === typeof setInterval && "function" === typeof clearInterval) ? "zgui-native" : "unknown";
    }
    export function startKeepAlive(onTick, ms) { const id = setInterval(onTick, ms); return () => clearInterval(id); }`,
};

const sharedRuntimeChecksTs = `
export interface RuntimeReport { parity: string; randBefore: string; randAfter: string; cryptoHex: string; uuid: string; }
export function runSharedRuntimeChecks(): RuntimeReport {
  const err = new DOMException("stop", "AbortError");
  if (!(err instanceof Error) || !(err instanceof DOMException) || err.name !== "AbortError" || err.code !== 20) throw new Error("DOMException mismatch");
  const target = new EventTarget(); const events: string[] = []; const ac = new AbortController();
  const onceFn = (ev: Event) => { events.push(\`once:\${ev.type}:\${(ev as CustomEvent<number>).detail}\`); };
  target.addEventListener("ping", onceFn, { once: true });
  target.addEventListener("ping", onceFn, { once: true });
  target.addEventListener("ping", ev => { events.push(\`sig:\${ev.type}\`); }, { signal: ac.signal });
  target.dispatchEvent(new CustomEvent("ping", { detail: 7 }));
  ac.abort("done");
  target.dispatchEvent(new CustomEvent("ping", { detail: 8 }));
  const preAny = AbortSignal.any([new AbortController().signal, AbortSignal.abort("pre-first"), AbortSignal.abort("pre-second")]);
  const liveA = new AbortController(); const liveB = new AbortController();
  const liveAny = AbortSignal.any([liveA.signal, liveB.signal]);
  let liveAbortCount = 0; liveAny.addEventListener("abort", () => { liveAbortCount += 1; });
  liveB.abort("b-won"); liveA.abort("a-late");
  const parity = [events.join(","), preAny.aborted, preAny.reason, liveAny.aborted, liveAny.reason, liveAbortCount].map(String).join("|");
  const randBefore = String(Math.random());
  const bytes = crypto.getRandomValues(new Uint8Array(8));
  let cryptoHex = ""; for (let i = 0; i < bytes.length; i++) cryptoHex += bytes[i]!.toString(16).padStart(2, "0");
  const uuid = crypto.randomUUID();
  return { parity, randBefore, randAfter: String(Math.random()), cryptoHex, uuid };
}`;

const assertText = (id, testId, equals, surface = "main") => ({
  id,
  op: "assert",
  target: { surface, testId },
  check: { property: "text", equals },
});
const advance = (id, byMs) => ({ id, op: "clock.advance", byMs });
const run = (name, bundle, steps, opts = {}) =>
  runScenario({
    projectDir: temp.dir,
    name,
    bundle,
    steps,
    profile: functionalProfile,
    requiredCapabilities: ["virtual-time", "selectors.test-id", "tree.inspect"],
    ...opts,
  });

async function writeDerivedProfile(filename, overrides) {
  const fontsDir = path.resolve(
    path.dirname(functionalProfile),
    path.dirname(baseProfile.fonts.manifest),
  );
  const profilesDir = path.join(temp.dir, "profiles");
  await mkdir(profilesDir, { recursive: true });
  const profilePath = path.join(profilesDir, filename);
  await writeJson(profilePath, {
    ...baseProfile,
    ...overrides,
    fonts: {
      ...baseProfile.fonts,
      manifest: path.relative(
        profilesDir,
        path.join(fontsDir, path.basename(baseProfile.fonts.manifest)),
      ),
    },
  });
  return profilePath;
}

function buildWorkerApp(name, source, { workers, capabilities, files = {} } = {}) {
  return buildFixtureApp(path.join(temp.dir, name), name, source, {
    rawSource: true,
    files: {
      "package.json": JSON.stringify({
        name,
        private: true,
        zgui: { ...(workers ? { workers } : {}), ...(capabilities ? { capabilities } : {}) },
      }),
      ...files,
    },
  });
}

before(async () => {
  temp = await createTempWorkspace("preview-runtime-globals-locale-");
  baseProfile = JSON.parse(await readFile(functionalProfile, "utf8"));
});

after(async () => {
  await temp?.cleanup();
});

test("locale date/time formatting, standalone calendar labels, and 10,000-item natural collation", async () => {
  const bundle = await buildFixtureApp(
    path.join(temp.dir, "locale-format-sort"),
    "locale-format-sort",
    `import { renderApp, type NativeNode } from "@hewel/zgui";
     import { collatorSortIndices, compareStrings, formatDateTime, getCalendarLabels } from "@hewel/zgui-services";
     export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       const epoch = Date.UTC(2026, 0, 5, 19, 24, 7);
       const en = formatDateTime(epoch, { locale: "en-US", timeZone: "UTC", dateStyle: "full", timeStyle: "short", hourCycle: "h12" });
       const zh = formatDateTime(epoch, { locale: "zh-CN", timeZone: "UTC", dateStyle: "full" });
       const de = formatDateTime(epoch, { locale: "de-DE", timeZone: "UTC", dateStyle: "full", timeStyle: "long", hourCycle: "h23" });
       if (!en.includes("Monday") || !en.includes("January") || !en.includes("7:24") || !en.includes("PM")) throw Error(en);
       if (!zh.includes("2026年1月5日") || !zh.includes("星期一")) throw Error(zh);
       if (!de.includes("Montag") || !de.includes("Januar") || !de.includes("19:24:07") || !de.includes("UTC")) throw Error(de);
       const enL = getCalendarLabels({ locale: "en-US" }); const zhL = getCalendarLabels({ locale: "zh-CN" }); const deL = getCalendarLabels({ locale: "DE-de" });
       const narrow = getCalendarLabels({ locale: "en-US", width: "narrow" }); const short = getCalendarLabels({ locale: "en-US", width: "short" });
       const labels = [enL.months[0], enL.months[11], enL.weekdays[0], enL.weekdays[6], enL.firstDayOfWeek, zhL.months[0], zhL.weekdays[0], zhL.firstDayOfWeek, deL.locale, deL.months[2], deL.weekdays[0], deL.firstDayOfWeek, narrow.months[0], narrow.weekdays[0], short.months[0], short.weekdays[0]];
       if (JSON.stringify(labels) !== JSON.stringify(["January", "December", "Monday", "Sunday", 7, "一月", "星期一", 1, "de-DE", "März", "Montag", 1, "J", "M", "Jan", "Mon"])) throw Error(JSON.stringify(labels));
       const values = Array.from({ length: 10000 }, (_, i) => "boot-" + ((i * 7919) % 10000));
       const indices = collatorSortIndices(values);
       if (!(indices instanceof Uint32Array) || indices.length !== values.length) throw Error("bad length");
       for (let i = 0; i < indices.length; i++) if (values[indices[i]!] !== "boot-" + i) throw Error("bad order at " + i);
       if (String(collatorSortIndices(["boot-2", "BOOT-02", "boot-1"], { sensitivity: "base" })) !== "2,0,1") throw Error("tie order");
       if (compareStrings("boot-2", "boot-10", { numeric: false }) <= 0 || compareStrings("启动2", "启动10", { locale: "zh-CN" }) >= 0 || compareStrings("a", "á", { sensitivity: "case" }) !== 0 || compareStrings("a", "A", { sensitivity: "case" }) === 0 || compareStrings("a", "á", { sensitivity: "accent" }) === 0) throw Error("collator options");
       return renderApp(() => <column><text testId="formatted">formatted</text><text testId="order">{values[indices[2]!]} &lt; {values[indices[10]!]}</text></column>, root);
     }`,
    { rawSource: true },
  );
  const { result } = await run(
    "locale-format-sort",
    bundle,
    [
      assertText("localized", "formatted", "formatted"),
      assertText("natural-order", "order", "boot-2 < boot-10"),
    ],
    {
      requiredCapabilities: ["selectors.test-id", "tree.inspect"],
    },
  );
  assert.equal(result.teardown.clean, true);
});

test(
  "pinned locale/zone defaults, fixture overrides, invalid E_SCHEMA, DST, and URL/TextEncoder UI+worker parity",
  { timeout: 60000 },
  async () => {
    const bundle = await buildWorkerApp(
      "locale-defaults",
      `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
     import { addZonedDuration, fromZonedDateTime, getSystemLocale, getSystemTimeZone, spawnWorker, toZonedDateTime } from "@hewel/zgui-services";
     import { webGlobals } from "./web";
     export const hostApiVersion = 1;
     function App() {
       const zone = getSystemTimeZone();
       const locale = getSystemLocale();
       const hour = toZonedDateTime(0).hour;
       const ui = webGlobals();
       const [msg, setMsg] = createSignal("pending");
       const worker = spawnWorker("web", { onMessage: v => setMsg(String(v)), onError: e => setMsg(e.code + ": " + e.message) });
       worker.postMessage(null);
       const tz = "America/New_York"; const fold = { year: 2026, month: 11, day: 1, hour: 1, minute: 30 };
       const early = fromZonedDateTime(fold, tz, { disambiguation: "earlier" });
       const late = fromZonedDateTime(fold, tz, { disambiguation: "later" });
       const gap = addZonedDuration(fromZonedDateTime({ year: 2026, month: 3, day: 7, hour: 2, minute: 30 }, tz), { days: 1 }, { timeZone: tz, disambiguation: "later" });
       let rejected = false;
       try { fromZonedDateTime(fold, tz, { disambiguation: "reject" }); } catch (e) { if (!(e instanceof RangeError)) throw e; rejected = true; }
       if (late - early !== 3600000 || toZonedDateTime(gap, tz).hour !== 3 || !rejected) throw Error("bad DST");
       return <column>
         <text testId="defaults">{zone + "/" + locale + "/" + hour}</text>
         <text testId="ui-globals">{ui}</text><text testId="worker-globals">{msg()}</text>
       </column>;
     }
     export function mount(root: NativeNode) { return renderApp(() => <App />, root); }`,
      {
        workers: { web: "src/worker.ts" },
        files: {
          "src/worker.ts": `import { webGlobals } from "./web"; declare function postMessage(v: string): void; export function onMessage() { postMessage(webGlobals()); }`,
          "src/web.ts": `
          export function webGlobals(): string {
            const fmt = new Intl.DateTimeFormat("en-GB", { timeZone: "Asia/Shanghai", timeStyle: "short" });
            const clock = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
            if (fmt.format(0) !== "08:00" || clock.format() !== clock.format(Date.now())) throw Error("Intl clock");
            if (clock.resolvedOptions().timeZone !== "UTC" || clock.resolvedOptions().locale !== "en-US") throw Error("Intl defaults");
            if (new Intl.NumberFormat("de-DE").format(1.5) !== "1,5") throw Error("Intl decimal");
            const url = new URL("/p?q=one", "https://EXAMPLE.test");
            const params = new URLSearchParams(url.searchParams);
            params.set("q", "a + b"); url.search = params.toString(); url.searchParams.append("page", "2");
            const bytes = new TextEncoder().encode("中文"); const dec = new TextDecoder("utf8", { fatal: true });
            return url.href + " | " + dec.decode(bytes.subarray(0, 2), { stream: true }) + dec.decode(bytes.subarray(2, 4), { stream: true }) + dec.decode(bytes.subarray(4));
          }`,
        },
      },
    );
    const baseFx = { schemaVersion: 1, id: "locale-fixture", services: {}, events: [] };
    const env = { TZ: "Pacific/Honolulu", LANG: "fr_FR.UTF-8", LC_ALL: "fr_FR.UTF-8" };
    const webExpected = "https://example.test/p?q=a+%2B+b&page=2 | 中文";

    for (const [name, fields, expected] of [
      ["ambient-ignored", {}, "UTC/en-US/0"],
      [
        "explicit-override",
        { locale: "ZH-cn", timeZone: "Asia/Shanghai" },
        "Asia/Shanghai/zh-CN/8",
      ],
    ]) {
      const fixture = path.join(temp.dir, `${name}.fixture.json`);
      await writeJson(fixture, { ...baseFx, ...fields });
      await run(
        name,
        bundle,
        [
          advance("worker-turn", 16),
          assertText("defaults", "defaults", expected),
          assertText("ui", "ui-globals", webExpected),
          assertText("wk", "worker-globals", webExpected),
        ],
        { fixture, env },
      );
    }
    for (const [name, key, value, pattern] of [
      ["bad-locale", "locale", "fr_FR.UTF-8", /locale/i],
      ["bad-zone", "timeZone", "Not/AZone", /time zone/i],
    ]) {
      const fixture = path.join(temp.dir, `${name}.fixture.json`);
      await writeJson(fixture, { ...baseFx, [key]: value });
      const { result } = await run(name, bundle, [{ id: "settle", op: "settle" }], {
        fixture,
        env,
        allowFailure: true,
      });
      assert.equal(result.firstError?.code, "E_SCHEMA");
      assert.match(result.firstError?.message, pattern);
    }
  },
);

test(
  "UI/worker EventTarget/AbortController/crypto parity (virtual & wall), bundled dep probe, and fetch abort",
  { timeout: 60000 },
  async () => {
    const [parityBundle, mathOnlyBundle, wallBundle] = await Promise.all([
      buildWorkerApp(
        "web-runtime",
        `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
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
         const [workerJson, setWorkerJson] = createSignal("pending"); const [preFetch, setPreFetch] = createSignal("pending");
         const [inFlightFetch, setInFlightFetch] = createSignal("pending"); const [settledFetch, setSettledFetch] = createSignal("pending");
         const worker = spawnWorker("runtime", { onMessage: v => setWorkerJson(String(v)), onError: e => setWorkerJson(\`ERR:\${e.code}:\${e.message}\`) });
         worker.postMessage("run");
         const scopedFetch = createScopedFetch({ baseUrl: "https://api.example.com" });
         const ec = (e: unknown) => (e instanceof Error && "code" in e ? String(e.code) : "UNKNOWN");
         const preAc = new AbortController(); preAc.abort("pre-cancelled");
         void scopedFetch("/never-sent", { signal: preAc.signal }).then(() => setPreFetch("OK"), e => setPreFetch(\`CANCELLED:\${ec(e)}\`));
         const inAc = new AbortController();
         void scopedFetch("/slow", { signal: inAc.signal }).then(() => setInFlightFetch("OK"), e => setInFlightFetch(\`CANCELLED:\${ec(e)}\`));
         setTimeout(() => inAc.abort("stop-in-flight"), 10);
         const okAc = new AbortController();
         void (async () => { const r = await scopedFetch("/fast", { signal: okAc.signal }); const t = await r.text(); okAc.abort("after"); setSettledFetch(\`OK:\${t}\`); })();
         return <column>
           <text testId="env-probe">{envProbe}</text>
           <text testId="es2023">{\`\${sorted.join(",")}/\${String(found)}/\${String(perfOk)}\`}</text>
           <text testId="ui-report">{JSON.stringify(uiReport)}</text>
           <text testId="worker-report">{workerJson()}</text>
           <text testId="pre-fetch">{preFetch()}</text><text testId="inflight-fetch">{inFlightFetch()}</text><text testId="settled-fetch">{settledFetch()}</text>
         </column>;
       }
       export function mount(root: NativeNode) { return renderApp(() => <App />, root); }`,
        {
          workers: { runtime: "src/worker.ts" },
          capabilities: { network: { origins: ["https://api.example.com"] } },
          files: {
            ...fakeFiberFiles,
            "src/runtime-checks.ts": sharedRuntimeChecksTs,
            "src/worker.ts": `import { runSharedRuntimeChecks } from "./runtime-checks"; declare function postMessage(v: string): void;
            export function onMessage() {
              const report = runSharedRuntimeChecks(); let timeoutStatus = "UNEXPECTED_OK";
              try { AbortSignal.timeout(10); } catch (e) { timeoutStatus = e instanceof DOMException ? \`\${e.name}:\${e.code}\` : "NON_DOM"; }
              postMessage(JSON.stringify({ ...report, timeoutStatus }));
            }`,
          },
        },
      ),
      buildFixtureApp(
        path.join(temp.dir, "math-only"),
        "math-only",
        `import { renderApp, type NativeNode } from "@hewel/zgui"; export const hostApiVersion = 1; export function mount(root: NativeNode) { const first = String(Math.random()); const second = String(Math.random()); return renderApp(() => <text testId="math-pair">{\`\${first}|\${second}\`}</text>, root); }`,
        { rawSource: true },
      ),
      buildWorkerApp(
        "wall-app",
        `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui"; import { spawnWorker } from "@hewel/zgui-services"; export const hostApiVersion = 1;
       function App() {
         const uiUuid = crypto.randomUUID();
         const [w, setW] = createSignal("pending");
         spawnWorker("crypto", { onMessage: v => setW(String(v)) }).postMessage(null);
         return <column><text testId="ui-uuid">{uiUuid}</text><text testId="worker-uuid">{w()}</text></column>;
       }
       export function mount(root: NativeNode) { return renderApp(() => <App />, root); }`,
        {
          workers: { crypto: "src/worker.ts" },
          files: {
            "src/worker.ts": `declare function postMessage(v: string): void; export function onMessage() { postMessage(crypto.randomUUID()); }`,
          },
        },
      ),
    ]);

    const fixturePath = path.join(temp.dir, "network.fixture.json");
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
    const virtualSteps = [
      advance("adv", 30),
      assertText("env", "env-probe", "zgui-native"),
      assertText("es2023", "es2023", "1,2,3/5/true"),
      assertText("pre", "pre-fetch", "CANCELLED:Cancelled"),
      assertText("inflight", "inflight-fetch", "CANCELLED:Cancelled"),
      assertText("settled", "settled-fetch", "OK:settled-body"),
      { id: "cap", op: "capture", captureId: "final" },
    ];
    const runA = await run("virtual-a", parityBundle, virtualSteps, { fixture: fixturePath });
    const runB = await run("virtual-b", parityBundle, virtualSteps, { fixture: fixturePath });
    const [treeA, treeB] = await Promise.all([
      readTree(runA.out, "final"),
      readTree(runB.out, "final"),
    ]);
    const [uiA, wkA, uiB, wkB] = [treeA, treeB].flatMap(t => [
      JSON.parse(getNode(t, "ui-report").text),
      JSON.parse(getNode(t, "worker-report").text),
    ]);
    const expectedParity = "once:ping:7,sig:ping|true|pre-first|true|b-won|1";
    assert.deepEqual(
      [uiA.parity, wkA.parity, wkA.timeoutStatus],
      [expectedParity, expectedParity, "NotSupportedError:9"],
    );
    assert.match(uiA.uuid, uuidV4Pattern);
    assert.match(wkA.uuid, uuidV4Pattern);
    assert.notEqual(uiA.uuid, wkA.uuid);
    assert.deepEqual(uiA, uiB);
    assert.deepEqual(wkA, wkB);
    assert.deepEqual(
      JSON.parse(await readFile(path.join(runA.out, "environment.json"), "utf8")).crypto,
      { source: "splitmix64-v1", seed: 12345 },
    );

    const trace = JSON.parse(await readFile(path.join(runA.out, "services.json"), "utf8"));
    const httpReqs = trace.records.filter(r => r.kind === "network.httpRequest");
    assert.deepEqual(
      httpReqs.map(r => r.detail.url),
      ["https://api.example.com/slow", "https://api.example.com/fast"],
    );
    assert.ok(
      trace.records.some(
        r => r.kind === "network.cancel" && r.detail.requestId === httpReqs[0].detail.requestId,
      ),
    );

    const mathRun = await run("math-only", mathOnlyBundle, [
      { id: "cap-math", op: "capture", captureId: "math" },
    ]);
    assert.equal(
      getNode(await readTree(mathRun.out, "math"), "math-pair").text,
      `${uiA.randBefore}|${uiA.randAfter}`,
    );

    // Wall-clock preview routes UI & worker crypto to OS CSPRNG.
    const wallProfile = await writeDerivedProfile("wall.json", { clock: { mode: "wall" } });
    const wallSteps = [
      { id: "settle-wall", op: "settle" },
      { id: "capture-wall", op: "capture", captureId: "wall" },
    ];
    const wallOpts = {
      profile: wallProfile,
      requiredCapabilities: ["selectors.test-id", "tree.inspect"],
    };
    const wallA = await run("wall-a", wallBundle, wallSteps, wallOpts);
    const wallB = await run("wall-b", wallBundle, wallSteps, wallOpts);
    assert.deepEqual(
      JSON.parse(await readFile(path.join(wallA.out, "environment.json"), "utf8")).crypto,
      { source: "os-csprng" },
    );
    const [wtA, wtB] = await Promise.all([
      readTree(wallA.out, "wall"),
      readTree(wallB.out, "wall"),
    ]);
    for (const id of ["ui-uuid", "worker-uuid"]) {
      const [a, b] = [getNode(wtA, id).text, getNode(wtB, id).text];
      assert.match(a, uuidV4Pattern, id);
      assert.match(b, uuidV4Pattern, id);
      assert.notEqual(a, b, id);
    }
  },
);

test(
  "setInterval and AbortSignal.timeout over virtual time in renderApp and pure-shell with clean retirement",
  { timeout: 60000 },
  async () => {
    const intervalBundle = await buildFixtureApp(
      path.join(temp.dir, "interval-preview"),
      "interval-preview",
      `import { createSignal, renderApp, type NativeNode } from "@hewel/zgui"; import { startKeepAlive } from "fake-fiber-runtime"; export const hostApiVersion = 1;
     export function mount(root: NativeNode) {
       let retired = false; const startMs = Date.now();
       const [zeroTicks, setZeroTicks] = createSignal(""); const [periodicTicks, setPeriodicTicks] = createSignal("");
       const [crossCount, setCrossCount] = createSignal(0); const [sameBatchCount, setSameBatchCount] = createSignal(0);
       const [timeoutStatus, setTimeoutStatus] = createSignal("pending"); const [keepAliveTicks, setKeepAliveTicks] = createSignal(0);
       startKeepAlive(() => { if (retired) throw new Error("retired-interval-fired"); setKeepAliveTicks(n => n + 1); }, 25);
       const zLog: number[] = []; const zId = setInterval(() => { zLog.push(Date.now() - startMs); setZeroTicks(zLog.join(",")); if (zLog.length >= 3) clearInterval(zId); }, 0);
       const pLog: number[] = []; const pId = setInterval(() => { pLog.push(Date.now() - startMs); setPeriodicTicks(pLog.join(",")); if (pLog.length >= 3) clearInterval(pId); }, 20);
       clearTimeout(setInterval(() => setCrossCount(n => n + 1), 15));
       let sbId = 0; setTimeout(() => clearInterval(sbId), 10); sbId = setInterval(() => setSameBatchCount(n => n + 1), 10);
       const dl = AbortSignal.timeout(30);
       dl.addEventListener("abort", () => { setTimeoutStatus(\`aborted:\${dl.reason instanceof DOMException ? dl.reason.name : "NON_DOM"}:\${Date.now() - startMs}\`); });
       const dispose = renderApp(() => <column>
         <text testId="zero-ticks">{zeroTicks()}</text><text testId="periodic-ticks">{periodicTicks()}</text>
         <text testId="cross-count">{String(crossCount())}</text><text testId="same-batch-count">{String(sameBatchCount())}</text>
         <text testId="timeout-status">{timeoutStatus()}</text><text testId="keepalive-ticks">{String(keepAliveTicks())}</text>
       </column>, root);
       return () => { retired = true; dispose(); };
     }`,
      { rawSource: true, files: fakeFiberFiles },
    );
    const { out, result } = await run(
      "interval-lifecycle",
      intervalBundle,
      [
        { id: "initial-settle", op: "settle" },
        advance("a5", 5),
        assertText("c-zero", "zero-ticks", "1,2,3"),
        assertText("c-t5", "timeout-status", "pending"),
        advance("a15", 15),
        assertText("c-cross", "cross-count", "0"),
        assertText("c-sb", "same-batch-count", "0"),
        assertText("c-p20", "periodic-ticks", "20"),
        assertText("c-t20", "timeout-status", "pending"),
        advance("a35", 15),
        assertText("c-tf", "timeout-status", "aborted:TimeoutError:30"),
        assertText("c-ka", "keepalive-ticks", "1"),
        advance("a75", 40),
        assertText("c-pd", "periodic-ticks", "20,40,60"),
        { id: "recreate", op: "surface.recreate", surface: "main" },
        advance("a-rec", 80),
        assertText("c-g2p", "periodic-ticks", "20,40,60"),
        assertText("c-g2t", "timeout-status", "aborted:TimeoutError:30"),
      ],
      {
        requiredCapabilities: [
          "virtual-time",
          "surface.recreate",
          "selectors.test-id",
          "tree.inspect",
        ],
      },
    );
    assert.deepEqual(
      [result.generation, result.teardown.clean, result.teardown.resources],
      [2, true, emptyResources],
    );
    const rows = (await readFile(path.join(out, "steps.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map(JSON.parse);
    const s0 = rows.find(r => r.id === "initial-settle").result;
    assert.deepEqual([s0.currentWorkSettled, s0.timeUs, s0.nextNativeDeadlineUs], [true, 0, 1000]);
    const rec = rows.find(r => r.op === "surface.recreate").result;
    assert.equal(rec.retired.clean, true);
    assert.ok(rec.retired.before.timers >= 1);
    assert.deepEqual(rec.retired.resources, emptyResources);

    // Pure-shell Scheduler::Shell intervals, parked keep-alive, and AbortSignal.timeout.
    const [shellProfile, shellBundle] = await Promise.all([
      writeDerivedProfile("pure-shell.json", { pureShell: true }),
      buildFixtureApp(
        path.join(temp.dir, "shell-intervals"),
        "shell-intervals",
        `import { For, LayerSurface, createSignal, renderShell, useMonitors } from "@hewel/zgui"; export const hostApiVersion = 1;
       export function mount() {
         return renderShell(() => {
           const monitors = useMonitors(); const startMs = Date.now();
           const [ticks, setTicks] = createSignal("none"); const [timeoutText, setTimeoutText] = createSignal("pending");
           const log: number[] = []; const id = setInterval(() => { log.push(Date.now() - startMs); setTicks(log.join(",")); if (log.length >= 3) clearInterval(id); }, 15);
           setInterval(() => {}, 100);
           const t = AbortSignal.timeout(25);
           t.addEventListener("abort", () => { setTimeoutText(\`\${t.reason instanceof DOMException ? t.reason.name : "NON_DOM"}:\${Date.now() - startMs}\`); });
           return <For each={monitors()} keyed={m => m.id}>{m => <LayerSurface name="bar" output={m().id} anchor={["top", "left", "right"]} height={80}><column><text testId="shell-ticks">{ticks()}</text><text testId="shell-timeout">{timeoutText()}</text></column></LayerSurface>}</For>;
         });
       }`,
        { rawSource: true, capabilities: { shellSurfaces: true } },
      ),
    ]);
    const { result: shRes } = await run(
      "shell-intervals",
      shellBundle,
      [
        {
          id: "plug",
          op: "monitors.set",
          monitors: [
            {
              id: "left",
              name: "Left",
              x: 0,
              y: 0,
              width: 240,
              height: 200,
              scale: 1,
              refreshRateMilliHz: 60000,
            },
          ],
        },
        advance("adv-50", 50),
        assertText("assert-ticks", "shell-ticks", "15,30,45", "bar"),
        assertText("assert-timeout", "shell-timeout", "TimeoutError:25", "bar"),
      ],
      {
        profile: shellProfile,
        requiredCapabilities: [
          "virtual-time",
          "surface.multiple",
          "selectors.test-id",
          "tree.inspect",
        ],
      },
    );
    assert.deepEqual([shRes.teardown.clean, shRes.teardown.resources], [true, emptyResources]);
  },
);

test(
  "concurrent requestAnimationFrame loops (createSpring + independent global rAF, plus pure-shell) pace to refresh without dt=0 spin",
  { timeout: 60000 },
  async () => {
    const primaryBundle = await buildFixtureApp(
      path.join(temp.dir, "multi-raf-primary"),
      "multi-raf-primary",
      `import { createSignal, createSpring, onCleanup, renderApp, type NativeNode } from "@hewel/zgui";
       export const hostApiVersion = 1;
       function App() {
         const [target, setTarget] = createSignal(100);
         const spring = createSpring(target, { initial: 0, stiffness: 120, damping: 20 });
         const [aCount, setACount] = createSignal(0);
         const [bCount, setBCount] = createSignal(0);
         const [stamps, setStamps] = createSignal("");
         const logA: number[] = [];
         const logB: number[] = [];
         let idA = 0;
         let idB = 0;
         const tickA = (ts: number) => {
           logA.push(Math.round(ts));
           setACount(logA.length);
           idA = requestAnimationFrame(tickA);
         };
         const tickB = (ts: number) => {
           logB.push(Math.round(ts));
           setBCount(logB.length);
           const same = logA.length === logB.length && logA.every((v, i) => v === logB[i]);
           const mono = logB.every((v, i) => i === 0 || v > logB[i - 1]!);
           setStamps(\`\${logA.length}:\${logB.length}:\${same}:\${mono}\`);
           idB = requestAnimationFrame(tickB);
         };
         idA = requestAnimationFrame(tickA);
         idB = requestAnimationFrame(tickB);
         onCleanup(() => {
           cancelAnimationFrame(idA);
           cancelAnimationFrame(idB);
           setTarget(0);
         });
         return <column>
           <text testId="counts">{\`\${aCount()}:\${bCount()}\`}</text>
           <text testId="stamps">{stamps()}</text>
           <text testId="spring">{String(Math.round(spring()))}</text>
         </column>;
       }
       export function mount(root: NativeNode) { return renderApp(() => <App />, root); }`,
      { rawSource: true },
    );

    const { result } = await run("multi-raf-primary", primaryBundle, [
      { id: "settle-0a", op: "settle" },
      { id: "settle-0b", op: "settle" },
      assertText("counts-0", "counts", "1:1"),
      assertText("stamps-0", "stamps", "1:1:true:true"),
      advance("adv-1", 17),
      assertText("counts-1", "counts", "2:2"),
      assertText("stamps-1", "stamps", "2:2:true:true"),
      advance("adv-2", 17),
      advance("adv-3", 17),
      assertText("counts-3", "counts", "4:4"),
      assertText("stamps-3", "stamps", "4:4:true:true"),
    ]);
    assert.deepEqual([result.teardown.clean, result.teardown.resources], [true, emptyResources]);

    const [shellProfile, shellBundle] = await Promise.all([
      writeDerivedProfile("pure-shell-raf.json", { pureShell: true }),
      buildFixtureApp(
        path.join(temp.dir, "multi-raf-shell"),
        "multi-raf-shell",
        `import { For, LayerSurface, createSignal, createSpring, onCleanup, renderShell, useMonitors } from "@hewel/zgui";
         export const hostApiVersion = 1;
         function Bar() {
           const [target] = createSignal(100);
           const spring = createSpring(target, { initial: 0, stiffness: 120, damping: 20 });
           const [a, setA] = createSignal(0);
           const [b, setB] = createSignal(0);
           const [ok, setOk] = createSignal("pending");
           const logA: number[] = [];
           const logB: number[] = [];
           let idA = 0;
           let idB = 0;
           const tickA = (ts: number) => {
             logA.push(Math.round(ts));
             setA(logA.length);
             idA = requestAnimationFrame(tickA);
           };
           const tickB = (ts: number) => {
             logB.push(Math.round(ts));
             setB(logB.length);
             const same = logA.length === logB.length && logA.every((v, i) => v === logB[i]);
             const mono = logB.every((v, i) => i === 0 || v > logB[i - 1]!);
             setOk(\`\${logA.length}:\${logB.length}:\${same}:\${mono}\`);
             idB = requestAnimationFrame(tickB);
           };
           idA = requestAnimationFrame(tickA);
           idB = requestAnimationFrame(tickB);
           onCleanup(() => {
             cancelAnimationFrame(idA);
             cancelAnimationFrame(idB);
           });
           return <column>
             <text testId="counts">{\`\${a()}:\${b()}\`}</text>
             <text testId="stamps">{ok()}</text>
             <text testId="spring">{String(Math.round(spring()))}</text>
           </column>;
         }
         export function mount() {
           return renderShell(() => {
             const monitors = useMonitors();
             return <For each={monitors()} keyed={m => m.id}>{m => (
               <LayerSurface name="bar" output={m().id} anchor={["top", "left", "right"]} height={80}>
                 <Bar />
               </LayerSurface>
             )}</For>;
           });
         }`,
        { rawSource: true, capabilities: { shellSurfaces: true } },
      ),
    ]);
    const { result: shRes } = await run(
      "multi-raf-shell",
      shellBundle,
      [
        {
          id: "plug",
          op: "monitors.set",
          monitors: [
            {
              id: "left",
              name: "Left",
              x: 0,
              y: 0,
              width: 240,
              height: 200,
              scale: 1,
              refreshRateMilliHz: 60000,
            },
          ],
        },
        { id: "settle-0a", op: "settle" },
        { id: "settle-0b", op: "settle" },
        assertText("sh-counts-0", "counts", "1:1", "bar"),
        assertText("sh-stamps-0", "stamps", "1:1:true:true", "bar"),
        advance("sh-adv-1", 17),
        assertText("sh-counts-1", "counts", "2:2", "bar"),
        assertText("sh-stamps-1", "stamps", "2:2:true:true", "bar"),
        advance("sh-adv-2", 17),
        assertText("sh-counts-2", "counts", "3:3", "bar"),
        assertText("sh-stamps-2", "stamps", "3:3:true:true", "bar"),
      ],
      {
        profile: shellProfile,
        requiredCapabilities: [
          "virtual-time",
          "surface.multiple",
          "selectors.test-id",
          "tree.inspect",
        ],
      },
    );
    assert.deepEqual([shRes.teardown.clean, shRes.teardown.resources], [true, emptyResources]);
  },
);
