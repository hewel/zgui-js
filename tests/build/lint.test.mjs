import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { workspaceRoot } from "../../packages/build/src/build.ts";
import { ensureSdkPackagesBuilt } from "../../packages/build/src/internal.ts";

await ensureSdkPackagesBuilt(workspaceRoot);

const execFileAsync = promisify(execFile);
const oxlintBin = path.join(workspaceRoot, "node_modules/oxlint/bin/oxlint");
const oxfmtBin = path.join(workspaceRoot, "node_modules/oxfmt/bin/oxfmt");
const configPath = path.join(workspaceRoot, ".oxlintrc.json");
const fmtConfigPath = path.join(workspaceRoot, ".oxfmtrc.json");

async function runOxlint(args) {
  try {
    const result = await execFileAsync(
      process.execPath,
      [oxlintBin, "--deny-warnings", "-c", configPath, ...args],
      {
        cwd: workspaceRoot,
        encoding: "utf8",
      },
    );
    return { status: 0, output: `${result.stdout}\n${result.stderr}` };
  } catch (error) {
    return {
      status: error.code ?? 1,
      output: `${error.stdout ?? ""}\n${error.stderr ?? ""}`,
    };
  }
}

// Repository-wide oxlint is enforced by `bun run lint`; these tests also cover
// custom rule diagnostics, standalone downstream presets, and oxfmt.
const negativeCases = [
  {
    name: "zgui/no-direct-bridge",
    file: "bridge.ts",
    code: 'export function leak() { return globalThis.__zgui.createElement("box"); }\n',
    expected: /zgui\(no-direct-bridge\)/,
    guidance: /mountStylesheet/,
  },
  {
    name: "zgui/no-raw-insert-or-provider (insert call)",
    file: "raw-insert.ts",
    code: 'import { insert } from "@hewel/zgui/renderer";\nexport function bad(p: unknown) { insert(p as never, "x"); }\n',
    expected: /zgui\(no-raw-insert-or-provider\)/,
    guidance: /append\(\) or slot\(\)/,
  },
  {
    name: "zgui/no-raw-insert-or-provider (Context.Provider call)",
    file: "raw-provider.ts",
    code: "declare const Ctx: { Provider(props: unknown): unknown };\nexport const x = Ctx.Provider({ value: 1 });\n",
    expected: /zgui\(no-raw-insert-or-provider\)/,
    guidance: /provide\(\)/,
  },
  {
    name: "zgui/no-raw-insert-or-provider (callable Context call)",
    file: "raw-callable-context.ts",
    code: "declare function MyContext(props: { value: number }): unknown;\nexport const x = MyContext({ value: 1 });\n",
    expected: /zgui\(no-raw-insert-or-provider\)/,
    guidance: /provide\(\)/,
  },
  {
    name: "zgui/no-raw-insert-or-provider (JSX Provider explicit children prop)",
    file: "jsx-provider.tsx",
    code: 'declare const Ctx: { Provider(props: { value: number; children: unknown }): unknown };\nexport const el = <Ctx.Provider value={1} children="x" />;\n',
    expected: /zgui\(no-raw-insert-or-provider\)/,
    guidance: /explicit children prop/,
  },
  {
    name: "zgui/no-raw-insert-or-provider (JSX callable Context explicit children prop)",
    file: "jsx-callable-context.tsx",
    code: 'declare function MyContext(props: { value: number; children: unknown }): unknown;\nexport const el = <MyContext value={1} children="x" />;\n',
    expected: /zgui\(no-raw-insert-or-provider\)/,
    guidance: /explicit children prop/,
  },
  {
    name: "zgui/no-unthemed-primitives-with-components",
    file: "mixed-ui.tsx",
    code: 'import { Button } from "@hewel/zgui";\nimport { Badge } from "@hewel/zgui/components";\nexport const View = () => <><Button>Raw</Button><Badge>Ok</Badge></>;\n',
    expected: /zgui\(no-unthemed-primitives-with-components\)/,
    guidance: /@hewel\/zgui\/components/,
  },
  {
    name: "zgui/no-internal-package-imports",
    file: "internal-import.ts",
    code: 'import { shared } from "../../packages/ui/src/components/shared.js";\nexport const x = shared;\n',
    expected: /zgui\(no-internal-package-imports\)/,
    guidance: /public package entry points/,
  },
  {
    name: "zgui/no-lint-suppression",
    file: "suppress.ts",
    code: `// ${"oxlint"}-disable-next-line no-unused-vars\nexport const ok = 1;\n`,
    expected: /zgui\(no-lint-suppression\)/,
    guidance: /inline disable comments/,
  },
  {
    name: "zgui/no-essay-comments",
    file: "essay.ts",
    code: "/*\n * 1\n * 2\n * 3\n * 4\n * 5\n * 6\n */\nexport const ok = 1;\n",
    expected: /zgui\(no-essay-comments\)/,
    guidance: /concise \(<= 6 lines\)/,
  },
  {
    name: "zgui/no-getter-object-spread (direct)",
    file: "getter-spread-direct.ts",
    code: "export const bad = { ...{ get ariaHidden() { return true; } } };\n",
    expected: /zgui\(no-getter-object-spread\)/,
    guidance: /mergeProps\(\.\.\.\) or Object\.defineProperty\(\.\.\.\)/,
  },
  {
    name: "zgui/no-getter-object-spread (conditional branch)",
    file: "getter-spread-cond.ts",
    code: 'export function bad(cond: boolean, open: () => boolean) { return { ...(cond ? { get ariaLabelledBy() { return open() ? "a" : "b"; } } : {}) }; }\n',
    expected: /zgui\(no-getter-object-spread\)/,
    guidance: /get ariaLabelledBy\(\)/,
  },
  {
    name: "zgui/no-cleanup-in-ref (observeGeometry in ref arrow)",
    file: "cleanup-in-ref.tsx",
    code: 'import { observeGeometry } from "@hewel/zgui";\nexport const V = () => <scroll ref={el => observeGeometry(el, "scrollPosition", () => {})} />;\n',
    expected: /zgui\(no-cleanup-in-ref\)/,
    guidance: /CLEANUP_IN_FORBIDDEN_SCOPE/,
  },
  {
    name: "zgui/no-cleanup-in-ref (spawnCommand in ref block)",
    file: "service-in-ref.tsx",
    code: 'import { spawnCommand } from "@hewel/zgui-services";\nexport const V = () => <box ref={() => { spawnCommand("/usr/bin/uname", ["-a"]); }} />;\n',
    expected: /zgui\(no-cleanup-in-ref\)/,
    guidance: /ref=\{setNode\}/,
  },
  {
    name: "zgui/no-cleanup-in-ref (spawnWorker in ref arrow)",
    file: "worker-in-ref.tsx",
    code: 'import { spawnWorker } from "@hewel/zgui-services";\nexport const V = () => <box ref={() => spawnWorker("compute")} />;\n',
    expected: /zgui\(no-cleanup-in-ref\)/,
    guidance: /ref=\{setNode\}/,
  },
  {
    name: "zgui/no-cleanup-in-ref (loadImageAsset in ref arrow)",
    file: "load-image-in-ref.tsx",
    code: 'import { loadImageAsset } from "@hewel/zgui-services";\nexport const V = () => <box ref={() => loadImageAsset("hero.png")} />;\n',
    expected: /zgui\(no-cleanup-in-ref\)/,
    guidance: /ref=\{setNode\}/,
  },
  {
    name: "zgui/no-top-level-service-call (named import)",
    file: "top-level-service.ts",
    code: 'import { spawnCommand } from "@hewel/zgui-services";\nexport const req = spawnCommand("/usr/bin/uname", ["-s"]);\n',
    expected: /zgui\(no-top-level-service-call\)/,
    guidance: /module top level before mount\(\)/,
  },
  {
    name: "zgui/no-top-level-service-call (namespace import)",
    file: "top-level-service-ns.ts",
    code: 'import * as svc from "@hewel/zgui-services";\nexport const caps = svc.getResolvedCapabilities();\n',
    expected: /zgui\(no-top-level-service-call\)/,
    guidance: /inside mount\(\)/,
  },
  {
    name: "zgui/no-top-level-service-call (spawnWorker)",
    file: "top-level-worker.ts",
    code: 'import { spawnWorker } from "@hewel/zgui-services";\nexport const w = spawnWorker("compute");\n',
    expected: /zgui\(no-top-level-service-call\)/,
    guidance: /module top level before mount\(\)/,
  },
  {
    name: "zgui/no-top-level-service-call (registerImageAsset)",
    file: "top-level-register-image.ts",
    code: 'import { registerImageAsset } from "@hewel/zgui-services";\nexport const img = registerImageAsset("hero.png");\n',
    expected: /zgui\(no-top-level-service-call\)/,
    guidance: /module top level before mount\(\)/,
  },
  {
    name: "zgui/no-solid-web-imports (solid-js/web)",
    file: "solid-web.ts",
    code: 'import { render } from "solid-js/web";\nexport const r = render;\n',
    expected: /zgui\(no-solid-web-imports\)/,
    guidance: /@hewel\/zgui/,
  },
  {
    name: "zgui/no-solid-web-imports (solid-js)",
    file: "solid-direct.ts",
    code: 'import { createSignal } from "solid-js";\nexport const s = createSignal;\n',
    expected: /zgui\(no-solid-web-imports\)/,
    guidance: /@hewel\/zgui/,
  },
  {
    name: "zgui/no-solid-web-imports (@solidjs/web)",
    file: "solidjs-web.ts",
    code: 'import { render } from "@solidjs/web";\nexport const r = render;\n',
    expected: /zgui\(no-solid-web-imports\)/,
    guidance: /@hewel\/zgui/,
  },
  {
    name: "zgui/no-solid-web-imports (@solidjs/signals)",
    file: "solidjs-signals.ts",
    code: 'import { createSignal } from "@solidjs/signals";\nexport const s = createSignal;\n',
    expected: /zgui\(no-solid-web-imports\)/,
    guidance: /@hewel\/zgui/,
  },
  {
    name: "solid/no-store-mutation-outside-setter (@hewel/zgui)",
    file: "store-mutation.ts",
    code: 'import { createStore } from "@hewel/zgui";\nexport function bad() { const [state] = createStore({ items: [1] }); state.items.push(2); return state; }\n',
    expected: /solid\(no-store-mutation-outside-setter\)/,
    guidance: /setter/,
  },
  {
    name: "solid/no-write-in-pure-computation (@hewel/zgui)",
    file: "write-in-memo.ts",
    code: 'import { createMemo, createSignal } from "@hewel/zgui";\nexport function bad() { const [count, setCount] = createSignal(0); return createMemo(() => { setCount(1); return count(); }); }\n',
    expected: /solid\(no-write-in-pure-computation\)/,
    guidance: /pure/,
  },
  {
    name: "solid/no-destructure (@hewel/zgui)",
    file: "destructure-props.tsx",
    code: "export function Bad({ label }: { label: string }) { return <text>{label}</text>; }\n",
    expected: /solid\(no-destructure\)/,
    guidance: /Destructuring component props/,
  },
  {
    name: "solid/no-accessor-as-prop (@hewel/zgui)",
    file: "accessor-as-prop.tsx",
    code: 'import { createSignal } from "@hewel/zgui";\nexport function Bad() { const [title, setTitle] = createSignal("hi"); return <box title={title} onClick={() => setTitle("next")} />; }\n',
    expected: /solid\(no-accessor-as-prop\)/,
    guidance: /signal accessor/,
  },
  {
    name: "solid/no-single-arg-create-effect (@hewel/zgui)",
    file: "single-arg-effect.ts",
    code: 'import { createEffect } from "@hewel/zgui";\nexport function bad() { createEffect(() => {}); }\n',
    expected: /solid\(no-single-arg-create-effect\)/,
    guidance: /compute and effect/,
  },
  {
    name: "no-restricted-globals (setTimeout)",
    file: "timer.ts",
    code: "export function delay() { return setTimeout(() => {}, 10); }\n",
    expected: /eslint\(no-restricted-globals\)/,
    guidance: /createDelay\(\)/,
  },
  {
    name: "no-restricted-globals (setInterval)",
    file: "interval.tsx",
    code: "export function poll() { return setInterval(() => {}, 10); }\n",
    expected: /eslint\(no-restricted-globals\)/,
    guidance: /createInterval\(\)/,
  },
  {
    name: "no-restricted-globals (clearInterval)",
    file: "clear-interval.tsx",
    code: "export function stop(id: number) { clearInterval(id); }\n",
    expected: /eslint\(no-restricted-globals\)/,
    guidance: /createInterval\(\)/,
  },
  {
    name: "no-restricted-globals (requestAnimationFrame)",
    file: "raf.ts",
    code: "export function tick() { return requestAnimationFrame(() => {}); }\n",
    expected: /eslint\(no-restricted-globals\)/,
    guidance: /createSpring\(\)/,
  },
  {
    name: "typescript/await-thenable (tsrs type-aware linting)",
    file: "await-non-promise.ts",
    code: "export async function check() { const value = 42; return await value; }\n",
    expected: /typescript\(await-thenable\)/,
    guidance: /not Promise-like|non-Promise/,
  },
  {
    name: "zgui/no-static-component-stylesheet (named inside component)",
    file: "static-sheet-named.tsx",
    code: 'import { mountStylesheet } from "@hewel/zgui";\nexport function App() { mountStylesheet("a", ".x { gap: 4px; }"); return <box />; }\n',
    expected: /zgui\(no-static-component-stylesheet\)/,
    guidance: /\*\.module\.css.*StyleDependencies.*Stylist/,
  },
  {
    name: "zgui/no-static-component-stylesheet (aliased + const binding)",
    file: "static-sheet-alias.tsx",
    code: 'import { mountStylesheet as install } from "@hewel/zgui";\nexport function App() { const css = `.x { gap: 4px; }`; install("a", css as string); return <box />; }\n',
    expected: /zgui\(no-static-component-stylesheet\)/,
    guidance: /src\/app\.css/,
  },
  {
    name: "zgui/no-static-component-stylesheet (namespace mountShellStylesheet)",
    file: "static-sheet-ns.tsx",
    code: 'import * as zgui from "@hewel/zgui";\nexport function App() { zgui.mountShellStylesheet("a", ":root { padding: 0; }"); return <box />; }\n',
    expected: /zgui\(no-static-component-stylesheet\)/,
    guidance: /Stylist/,
  },
];

test("oxlint rules reject architectural violations with actionable teaching messages", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  for (const item of negativeCases) {
    const file = path.join(dir, item.file);
    await writeFile(file, item.code, "utf8");
    const result = await runOxlint([file]);
    assert.notEqual(result.status, 0, `${item.name} should fail lint`);
    assert.match(result.output, item.expected, item.name);
    assert.match(result.output, item.guidance, item.name);
  }
});

async function lintMemoryFixture(t, rule, source) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-memory-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "memory.tsx");
  await writeFile(file, source);
  const { output } = await runOxlint(["--format=json", file]);
  const { diagnostics } = JSON.parse(output);
  assert.ok(
    diagnostics.every(diagnostic => diagnostic.code),
    output,
  );
  return diagnostics
    .filter(diagnostic => diagnostic.code === `zgui(${rule})`)
    .sort((a, b) => a.labels[0].span.line - b.labels[0].span.line);
}

test("oxlint caps individual static payloads in UTF-8 bytes and array slots", async t => {
  const atLimit = "é".repeat(65536);
  const tooMany = "0,".repeat(2000) + "0";
  const messages = await lintMemoryFixture(
    t,
    "no-oversized-inline-literal",
    [
      `export const largeString = "${atLimit}x";`,
      `export const largeTemplate = \`${atLimit}x\`;`,
      `export const largeArray = [${tooMany}];`,
      `export const fitsString = "${atLimit}";`,
      `export const fitsTemplate = \`${atLimit}\`;`,
      `export const fitsArray = [${"0,".repeat(2000)}];`,
      `export const interpolated = (x: string) => \`${atLimit}x\${x}\`;`,
      `export const rawTemplate = String.raw\`${atLimit}\\unicode\`;`,
    ].join("\n"),
  );
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    [1, 2, 3, 8],
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /assets\/.*@hewel\/zgui-services/);
  }
});

test("oxlint rejects discarding imported disposables only in known ownerless scopes", async t => {
  const messages = await lintMemoryFixture(
    t,
    "no-unowned-disposable-call",
    `import { createEffect as effect, observeGeometry } from "@hewel/zgui";
import * as solid from "#solid";
import { openDatabase as open, watchDirectory } from "@hewel/zgui-services";
import * as services from "@hewel/zgui-services";

export function setup() {
  observeGeometry();
  effect(() => 1, () => { observeGeometry(); });
  solid.createRenderEffect(() => 1, async () => { await open(); });
  effect(() => 1, () => watchDirectory());
  effect(() => 1, () => { const handle = watchDirectory(); handle.close(); });
  effect(() => 1, () => { solid.createRoot(() => { watchDirectory(); }); });
}
export async function run() {
  await open();
  services.openKvStore();
  await open();
  const handle = await open();
  use(handle);
}
export async function beforeYield() {
  const runLater = async () => { await wait(); };
  use(runLater);
  watchDirectory();
}
export function App() {
  return <control onClick={() => { services["connectUnixSocket"](); }}
    onPointerDown={() => { use(services.connectUnixSocket()); }} />;
}
export function Shadow(open: () => void, services: { connectUnixSocket(): void }) {
  return <control onClick={() => { open(); services.connectUnixSocket(); }} />;
}
export async function branches(ready: boolean) {
  if (ready) {
    await wait();
    watchDirectory();
  } else {
    watchDirectory();
  }
  watchDirectory();
}
`,
  );
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    [8, 9, 16, 17, 27, 36],
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /getOwner\(\) === null.*onCleanup.*retain.*(?:close|dispose)/i);
  }
});

test("oxlint follows event bindings, nested ownerless callbacks, and async continuations", async t => {
  const source = `import { createEffect, createRoot, renderApp, runWithOwner } from "@hewel/zgui";
import * as solid from "#solid";
import { watchDirectory } from "@hewel/zgui-services";
function handler() { watchDirectory(); } // report
const arrow = () => { watchDirectory(); }; // report
function ordinary() { watchDirectory(); }
export function App() {
  const local = () => { watchDirectory(); }; // report
  const props = {
    onClick() { watchDirectory(); }, // report
    onPointerDown: () => { watchDirectory(); }, // report
    onKeyDown: handler,
    other: () => { watchDirectory(); },
    once: () => { watchDirectory(); },
    only: () => { watchDirectory(); },
    online: () => { watchDirectory(); },
    onboarding: () => { watchDirectory(); },
  };
  use(props, ordinary);
  function shadowed() { watchDirectory(); } // report
  use(<control onClick={shadowed} />);
  return <control onClick={handler} onPointerDown={arrow} onKeyDown={local}
    on:click={() => {
      watchDirectory(); // report
    }}
    once={() => { watchDirectory(); }} />;
}
export function Shadow() {
  const handler = () => { watchDirectory(); };
  function shadowed() { watchDirectory(); }
  use(shadowed);
  return <control ref={handler} />;
}
export function Nested() {
  return <control onClick={() => {
    [1].forEach(() => { watchDirectory(); }); // report
    createRoot(() => { [1].forEach(() => { watchDirectory(); }); });
    runWithOwner(owner, () => { watchDirectory(); });
    renderApp(() => { watchDirectory(); return <text />; }, root);
    solid.createMemo(() => { watchDirectory(); return 1; });
    const later = () => { watchDirectory(); };
    use(later);
  }} />;
}
createEffect(() => 1, () => {
  [1].forEach(() => { watchDirectory(); }); // report
  createRoot(() => { watchDirectory(); });
});
export async function run() {
  watchDirectory();
  await wait();
  [1].forEach(() => { watchDirectory(); }); // report
  createRoot(() => { watchDirectory(); });
  runWithOwner(owner, () => { watchDirectory(); });
  renderApp(() => { watchDirectory(); return <text />; }, root);
  solid.renderShell(() => { watchDirectory(); return <text />; }, root);
  createEffect(() => { watchDirectory(); return 1; }, use);
  solid.createRenderEffect(() => { watchDirectory(); return 1; }, use);
  createRoot(async () => {
    await wait();
    watchDirectory(); // report
  });
}
export function ShadowOwner(runWithOwner) {
  return <control onClick={() => {
    runWithOwner(owner, () => { watchDirectory(); }); // report
  }} />;
}
export async function iterate(stream) {
  watchDirectory();
  for await (const item of stream) {
    use(item);
    watchDirectory(); // report
    [1].forEach(() => { watchDirectory(); }); // report
    createRoot(() => { watchDirectory(); });
  }
  watchDirectory(); // report
}
export const sequence = async () => (
  watchDirectory(),
  await wait(),
  watchDirectory(), // report
  0
);
export const retainedSequence = async () => (await wait(), watchDirectory());
export const beforeSequence = async () => (watchDirectory(), await wait());
export async function conditional(ready) {
  if (ready) await wait();
  watchDirectory();
  ready && (await wait(), watchDirectory(), 0); // report
}
`;
  const messages = await lintMemoryFixture(t, "no-unowned-disposable-call", source);
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    source.split("\n").flatMap((line, i) => (line.endsWith("// report") ? [i + 1] : [])),
  );
});

test("oxlint rejects unbounded effect appends only when the same effect tracks the signal", async t => {
  const source = `import { createEffect as effect, createSignal, untrack } from "@hewel/zgui";
import * as solid from "#solid";
export function setup() {
  const [items, replace] = createSignal<number[]>([]);
  const [other, replaceOther] = solid.createSignal<number[]>([]);
  effect(() => { replace([...items(), 1]); }); // report
  solid.createRenderEffect(() => items(), () => { replace(prev => [...prev, 1]); }); // report
  effect(() => items(), () => { replace(prev => { return [...prev, 1]; }); }); // report
  effect(() => items(), () => { replace([...items(), 1]); }); // report
  effect(() => { replace(prev => [...prev, 1]); items(); }); // report
  effect(() => items(), () => { replace(prev => [...prev, 1].slice(-20)); });
  effect(() => items(), () => { replace(prev => [...prev.slice(-20), 1]); });
  effect(() => { replace([...items(), 1].slice(-20)); });
  effect(() => items(), () => { replace(prev => [...prev]); });
  effect(() => other(), () => { replace(prev => [...prev, 1]); });
  effect(() => items(), () => { replaceOther(prev => [...prev, 1]); });
  effect(() => untrack(() => items()), () => { replace(prev => [...prev, 1]); });
  effect(() => () => items(), () => { replace(prev => [...prev, 1]); });
  effect(() => items(), () => { const later = () => replace(prev => [...prev, 1]); use(later); });
  effect(() => items(), () => { replace(prev => { { const prev = []; return [...prev, 1]; } }); });
  effect(() => { const items = () => []; replace([...items(), 1]); });
  effect(() => { const replace = (_value: number[]) => {}; replace([...items(), 1]); });
  { const effect = (run: () => void) => run(); effect(() => { replace([...items(), 1]); }); }
}
`;
  const messages = await lintMemoryFixture(t, "no-unbounded-effect-append", source);
  const reportedLines = source
    .split("\n")
    .flatMap((line, i) => (line.endsWith("// report") ? [i + 1] : []));
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    reportedLines,
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /items\(\).*\.slice\(/);
  }
});

test("oxlint recognizes explicit effect dependencies and only genuine append bounds", async t => {
  const source = `import { createEffect, createRenderEffect, createSignal } from "@hewel/zgui";
export function setup(ready: boolean) {
  const [items, setItems] = createSignal<number[]>([]);
  const [other] = createSignal<number[]>([]);
  const LIMIT = 100;
  createEffect(items, () => { setItems(prev => [...prev, 1]); }); // report
  createRenderEffect([items, other], () => { setItems(prev => [...prev, 1]); }); // report
  createEffect(other, () => { setItems(prev => [...prev, 1]); });
  createEffect(() => items(), () => { if (items().length < LIMIT) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length >= LIMIT) return; setItems(prev => [...prev, 1]); });
  createEffect(items, () => { setItems(prev => prev.length < LIMIT ? [...prev, 1] : prev); });
  createEffect(items, () => { setItems(prev => { if (prev.length >= LIMIT) return prev; return [...prev, 1]; }); });
  createEffect(items, () => { setItems(prev => { if (LIMIT > prev.length) return [...prev, 1]; return prev; }); });
  createEffect(items, () => { setItems(prev => prev.length >= LIMIT ? prev : [...prev, 1]); });
  createEffect(items, () => { if (!(items().length >= LIMIT)) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length < LIMIT && ready) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length >= LIMIT || ready) return; setItems(prev => [...prev, 1]); });
  createEffect(items, () => { items().length < LIMIT && setItems(prev => [...prev, 1]); });
  createEffect(items, () => { const count = items().length; if (count < LIMIT) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { setItems(prev => { const count = prev.length; if (count >= LIMIT) return prev; return [...prev, 1]; }); });
  createEffect(items, () => { if (items()["length"] <= LIMIT) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (LIMIT < items().length) return; setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length !== LIMIT) return; setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length >= LIMIT) use(items()); else setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length < LIMIT || items().length === LIMIT) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { items().length >= LIMIT || setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length === LIMIT) setItems(prev => [...prev, 1]); });
  createEffect(items, () => { if (items().length > LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (other().length < LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length < LIMIT || ready) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length >= LIMIT && ready) return; setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length < LIMIT) return; setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { setItems(prev => prev.length > LIMIT ? [...prev, 1] : prev); }); // report
  createEffect(items, () => { if (ready) { if (items().length >= LIMIT) return; } setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (ready) use(items().length < LIMIT); setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length < LIMIT) use(items()); setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { setItems(prev => { { const prev = []; if (prev.length >= LIMIT) return prev; } return [...prev, 1]; }); }); // report
  createEffect(items, () => { const count = other().length; if (count < LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length !== LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length >= LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (LIMIT <= items().length) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (!(items().length < LIMIT)) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length < Infinity) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { setItems(prev => ready ? [...prev, 1] : [...prev, 2]); }); // report
  createEffect(items, () => { let count = items().length; count = 0; if (count < LIMIT) setItems(prev => [...prev, 1]); }); // report
  createEffect(items, () => { if (items().length ?? ready) setItems(prev => [...prev, 1]); }); // report
  { const items = () => []; createEffect(items, () => { setItems(prev => [...prev, 1]); }); }
  createEffect(items, () => { setItems(prev => ready ? [...prev, 1] : [...prev, 2].slice(-LIMIT)); }); // report
}
`;
  const messages = await lintMemoryFixture(t, "no-unbounded-effect-append", source);
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    source.split("\n").flatMap((line, i) => (line.endsWith("// report") ? [i + 1] : [])),
  );
});

const forbiddenCleanupRule = "zgui(no-cleanup-in-forbidden-scope)";

test("oxlint distinguishes tracked cleanup failures from ownerless effect apply callbacks", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-cleanup-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "cleanup.tsx");
  const source = `import { createEffect, createInterval, onCleanup, onSettled } from "@hewel/zgui";
import { createRenderEffect, createRoot, createTrackedEffect } from "#solid";
import { openSystemDirectory, readTextAsset, registerImageAsset, watchSystemDirectory, watchVolumes } from "@hewel/zgui-services";

export function setup() {
  onSettled(() => {
    watchVolumes(() => {});
    createRoot(dispose => {
      onCleanup(() => {});
      return dispose;
    });
    const later = () => watchVolumes(() => {});
    void <control onClick={later} onPointerDown={() => { watchVolumes(() => {}); }} />;
    void readTextAsset("notes.txt");
    registerImageAsset("hero.png").release();
  });
  createTrackedEffect((() => {
    (() => { openSystemDirectory("/media"); })();
    return () => {};
  }) as () => () => void);
  createEffect(() => 1, () => {
    onCleanup(() => {});
    createRoot(dispose => {
      onCleanup(() => {});
      return dispose;
    });
    return createInterval(() => {}, 100);
  });
  createRenderEffect(() => openSystemDirectory("/media"), directory => {
    onCleanup(() => {});
    return watchSystemDirectory(directory, undefined, () => {});
  });
}
`;
  await writeFile(file, source);
  const { status, output } = await runOxlint(["--format=json", file]);
  const { diagnostics } = JSON.parse(output);
  assert.notEqual(status, 0);
  const messages = diagnostics
    .filter(diagnostic => diagnostic.code === forbiddenCleanupRule)
    .sort((a, b) => a.labels[0].span.line - b.labels[0].span.line);
  assert.deepEqual(
    messages.map(diagnostic => diagnostic.labels[0].span.line),
    [7, 18, 22, 30],
  );
  assert.match(
    messages[0].message,
    /watchVolumes\(\) inside onSettled\(\).*CLEANUP_IN_FORBIDDEN_SCOPE/,
  );
  assert.match(
    messages[1].message,
    /openSystemDirectory\(\) inside createTrackedEffect\(\).*component body/,
  );
  assert.match(messages[2].message, /createEffect\(\) apply.*NO_OWNER_CLEANUP/);
  assert.match(
    messages[3].message,
    /createRenderEffect\(\) apply.*Return a cleanup function from apply/,
  );
});

test("oxlint reports no forbidden cleanup calls in workspace packages and apps", async () => {
  const { output } = await runOxlint(["--format=json", "packages", "apps"]);
  const { diagnostics, number_of_files: files } = JSON.parse(output);
  assert.ok(files > 0, output);
  assert.deepEqual(
    diagnostics.filter(diagnostic => diagnostic.code === forbiddenCleanupRule),
    [],
  );
});

test("exported @hewel/zgui/oxlint/recommended preset works standalone for downstream consumer apps", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-consumer-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const consumerConfig = path.join(dir, ".oxlintrc.json");
  await writeFile(
    consumerConfig,
    JSON.stringify({
      extends: [path.join(workspaceRoot, "packages/ui/oxlint/recommended.json")],
    }),
    "utf8",
  );

  // Positive fixture: Solid 2.0 idioms (store setter, keyed/unkeyed For, ownedWrite, onSettled, untrack, accessor ref) + @hewel/zgui imports.
  const goodFile = path.join(dir, "good.tsx");
  await writeFile(
    goodFile,
    `import {
  For,
  createDelay,
  createSignal,
  createStore,
  observeGeometry,
  onSettled,
  renderApp,
  untrack,
} from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { spawnCommand } from "@hewel/zgui-services";

export function makeExtra(cond: boolean) {
  return { ...(cond ? { role: "region" as const } : {}), get id() { return "s"; } };
}

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [scroller, setScroller] = createSignal<NativeNode | null>(null);
    const [rev, setRev] = createSignal(0, { ownedWrite: true });
    const [state, setState] = createStore({ items: [{ id: "a" }] });
    observeGeometry(scroller, "scrollPosition", () => {});
    onSettled(() => {
      setRev(untrack(rev) + 1);
      setState(draft => {
        draft.items.push({ id: "b" });
      });
    });
    const delay = createDelay();
    delay.schedule(50, () => { spawnCommand("/usr/bin/uname", ["-s"]); });
    void makeExtra(true);
    return (
      <scroll ref={setScroller}>
        <text>{rev()}</text>
        <For each={state.items}>{item => <text>{item.id}</text>}</For>
        <For each={state.items} keyed={false}>{item => <text>{item().id}</text>}</For>
      </scroll>
    );
  }, root);
}
`,
    "utf8",
  );
  const goodResult = await execFileAsync(
    process.execPath,
    [oxlintBin, "--deny-warnings", "--format=json", "-c", consumerConfig, goodFile],
    { cwd: dir, encoding: "utf8" },
  );
  const { diagnostics, number_of_files: files } = JSON.parse(goodResult.stdout);
  assert.deepEqual(diagnostics, []);
  assert.equal(files, 1);

  // Negative fixture: ref cleanup + top-level service + solid-js/web import + getter spread + Solid 2.0 violations caught by preset.
  const badFile = path.join(dir, "bad.tsx");
  await writeFile(
    badFile,
    `import { createSignal } from "solid-js";
import { createStore, observeGeometry } from "@hewel/zgui";
import { readClipboardSystemEntries } from "@hewel/zgui-services";
export const early = readClipboardSystemEntries();
export const badSpread = { ...(true ? { get x() { return 1; } } : {}) };
export const View = () => {
  const [x, setX] = createSignal(0);
  const [store] = createStore({ items: [1] });
  store.items.push(2);
  return <scroll ref={el => observeGeometry(el, "scrollPosition", () => {})} onClick={() => setX(v => v + 1)}><text>{x()}</text></scroll>;
};
`,
    "utf8",
  );
  let badOutput = "";
  let badStatus = 0;
  try {
    await execFileAsync(
      process.execPath,
      [oxlintBin, "--deny-warnings", "-c", consumerConfig, badFile],
      {
        cwd: dir,
        encoding: "utf8",
      },
    );
  } catch (error) {
    badStatus = error.code ?? 1;
    badOutput = `${error.stdout ?? ""}\n${error.stderr ?? ""}`;
  }
  assert.notEqual(badStatus, 0, "consumer preset must reject bad fixture");
  assert.match(badOutput, /zgui\(no-solid-web-imports\)/);
  assert.match(badOutput, /zgui\(no-top-level-service-call\)/);
  assert.match(badOutput, /zgui\(no-cleanup-in-ref\)/);
  assert.match(badOutput, /zgui\(no-getter-object-spread\)/);
  assert.match(badOutput, /solid\(no-store-mutation-outside-setter\)/);
});

test("exported @hewel/zgui/oxlint/strict preset enforces prefer-stylesheet without false positives", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-strict-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const strictConfig = path.join(dir, ".oxlintrc.json");
  await writeFile(
    strictConfig,
    JSON.stringify({
      extends: [path.join(workspaceRoot, "packages/ui/oxlint/strict.json")],
    }),
    "utf8",
  );

  // Positive fixture: dynamic motion, ratios, progress, custom props, and non-zgui components pass.
  const goodFile = path.join(dir, "good-strict.tsx");
  await writeFile(
    goodFile,
    `import { createSignal, mountShellStylesheet, mountStylesheet, untrack } from "@hewel/zgui";
import * as zguiNs from "@hewel/zgui";
import { Button as ZButton } from "@hewel/zgui/components";

mountStylesheet("app-static", ".card { padding: 8px; }");
mountShellStylesheet("shell-static", ":root { margin: 0; }");
zguiNs.mountStylesheet("ns-static", ".ns { gap: 4px; }");

function Bar(props: { style?: string }) {
  return <box data-kind={props.style} />;
}

export function GoodView(props: {
  style?: Record<string, string>;
  display?: string;
  spring: () => string;
  ratio: () => number;
  pct: () => number;
  canvasW: () => number;
  canvasH: () => number;
  measured: () => number;
  ready: () => boolean;
  hidden: () => boolean;
  tone: () => string;
}) {
  const [color, setColor] = createSignal("#fff");
  const mountDynamic = () => {
    mountStylesheet("dyn", \`.dyn { color: \${color()}; }\`);
  };
  const shadowedFn = (mountStylesheet: (n: string, c: string) => void) => {
    mountStylesheet("local", ".x { gap: 4px; }");
  };
  const shadowedNs = (zguiNs: { mountStylesheet: (n: string, c: string) => void }) => {
    zguiNs.mountStylesheet("local", ".y { gap: 4px; }");
  };
  const Button = (p: { style?: string }) => <box data-s={p.style} />;
  const mutated = { width: "100px" };
  mutated.width = \`\${untrack(() => props.canvasW())}px\`;
  function mutateAhead() {
    preHoistMutated.width = \`\${untrack(() => props.canvasW())}px\`;
  }
  const preHoistMutated = { width: "100px" };
  mutateAhead();
  let mutableStr = "gap: 4px";
  mutableStr = "gap: 8px";
  void mountDynamic;
  void shadowedFn;
  void shadowedNs;

  return (
    <column style={props.style}>
      <box style={{ transform: props.spring(), opacity: props.ratio() }} />
      <box style={{ flexGrow: props.ratio(), width: \`\${props.pct()}%\` }} />
      <box style={{ width: \`\${props.canvasW()}px\`, height: \`\${props.canvasH()}px\` }} />
      <box style={{ "--progress": props.pct(), "--tone": props.tone() }} />
      <box style={{ "--tone": "accent", "--progress": props.pct() }} />
      <box style={{ width: props.ready() ? \`\${props.measured()}px\` : "0px" }} />
      <box style={{ display: props.hidden() ? "none" : props.display }} />
      <box style={null} />
      <box style={{ width: null, height: undefined }} />
      <box style={{ width: undefined, transform: props.spring() }} />
      <box style={{ ...props.style }} />
      <box style={mutated} />
      <box style={preHoistMutated} />
      <box style={mutableStr} />
      <Bar style="floating" />
      <Button style="width: 120px" />
      <ZButton style={{ transform: props.spring() }} onClick={() => setColor("#000")}>Go</ZButton>
    </column>
  );
}
`,
    "utf8",
  );
  const goodResult = await execFileAsync(
    process.execPath,
    [oxlintBin, "--deny-warnings", "--format=json", "-c", strictConfig, goodFile],
    { cwd: dir, encoding: "utf8" },
  );
  const { diagnostics, number_of_files: files } = JSON.parse(goodResult.stdout);
  assert.deepEqual(diagnostics, []);
  assert.equal(files, 1);

  // Negative cases: each strict violation triggers prefer-stylesheet or no-static-component-stylesheet.
  const strictNegativeCases = [
    {
      name: "static string literal",
      file: "neg-str.tsx",
      code: 'export const V = () => <box style="width: 220px" />;\n',
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /\*\.module\.css/,
    },
    {
      name: "static template and const string",
      file: "neg-const-str.tsx",
      code: "const css = `gap: 8px`;\nexport const V = () => <row style={css} />;\n",
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /src\/app\.css/,
    },
    {
      name: "purely static object with spread and unary minus",
      file: "neg-obj.tsx",
      code: 'const base = { padding: "8px" };\nexport const V = () => <box style={{ ...base, zIndex: -1 }} />;\n',
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /padding, zIndex/,
    },
    {
      name: "top-level conditional static object",
      file: "neg-top-cond.tsx",
      code: 'export const V = (open: () => boolean) => <box style={open() ? { display: "flex" } : null} />;\n',
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /display/,
    },
    {
      name: "zgui component named, aliased, primitive, and namespace imports",
      file: "neg-imports.tsx",
      code: `import { WindowSurface as Win } from "@hewel/zgui";
import * as UI from "@hewel/zgui/components";
import { Trigger } from "@hewel/zgui/primitives";
export const V = () => (
  <>
    <Win style="gap: 4px" />
    <UI.Button style={{ width: "100px" }} />
    <Trigger style={{ padding: "4px" }} />
  </>
);
`,
      expected: /zgui\(prefer-stylesheet\)/,
      count: 3,
    },
    {
      name: "mixed object reports static ordinary and --zgui-* properties only",
      file: "neg-mixed.tsx",
      code: 'export const V = (spring: () => string) => <box style={{ gap: "8px", "--zgui-ring": "2px", "--tone": "ok", transform: spring() }} />;\n',
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /gap, --zgui-ring/,
    },
    {
      name: "finite static conditional on ordinary CSS property",
      file: "neg-cond-prop.tsx",
      code: 'export const V = (active: () => boolean) => <text style={{ color: active() ? "var(--a)" : "var(--b)" }}>hi</text>;\n',
      expected: /zgui\(prefer-stylesheet\)/,
      guidance: /class=\{cx\(\.\.\.\)\} or \[data-\*\]/,
    },
    {
      name: "static stylesheet in component via strict preset",
      file: "neg-sheet.tsx",
      code: 'import { mountStylesheet } from "@hewel/zgui";\nexport const V = () => { mountStylesheet("s", ".a{}"); return <box />; };\n',
      expected: /zgui\(no-static-component-stylesheet\)/,
      guidance: /StyleDependencies/,
    },
  ];

  for (const item of strictNegativeCases) {
    const file = path.join(dir, item.file);
    await writeFile(file, item.code, "utf8");
    let output = "";
    let status = 0;
    try {
      await execFileAsync(
        process.execPath,
        [oxlintBin, "--deny-warnings", "-c", strictConfig, file],
        {
          cwd: dir,
          encoding: "utf8",
        },
      );
    } catch (error) {
      status = error.code ?? 1;
      output = `${error.stdout ?? ""}\n${error.stderr ?? ""}`;
    }
    assert.notEqual(status, 0, `${item.name} should fail strict lint`);
    assert.match(output, item.expected, item.name);
    if (item.guidance) assert.match(output, item.guidance, item.name);
    if (item.count) assert.equal(output.match(/zgui\(prefer-stylesheet\)/g)?.length, item.count);
  }
});

test("catalog-driven rules enforce provenance, preflight, required owner cleanup, and expanded disposables", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-catalog-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));

  const cleanFile = path.join(dir, "clean.tsx");
  await writeFile(
    cleanFile,
    `import { createTimeout, startInternalDrag } from "@hewel/zgui";
import { createScopedFetch, httpRequest, spawnCommand } from "@hewel/zgui-services";

export const apiFetch = createScopedFetch({ baseUrl: "https://example.com" });
function insert(list: string[], item: string) {
  list.push(item);
}
function Group(props: { label: string }) {
  return <text>{props.label}</text>;
}
function Internal(props: { label: string }) {
  return <text>{props.label}</text>;
}
export function View() {
  const items: string[] = [];
  insert(items, "ok");
  return (
    <box
      onClick={() => {
        createTimeout(() => {}, 10);
        httpRequest({ url: "https://example.com" });
        spawnCommand("/usr/bin/true", []);
        startInternalDrag(null as never, { types: ["text/plain"], payload: "x" });
      }}
    >
      <Group label="ok" />
      <Internal label="ok" />
    </box>
  );
}
`,
    "utf8",
  );
  const cleanResult = await runOxlint(["--format=json", cleanFile]);
  assert.equal(cleanResult.status, 0, cleanResult.output);

  const badFile = path.join(dir, "bad.tsx");
  await writeFile(
    badFile,
    `import { createContext, createEffect, createInterval, useWindowState } from "@hewel/zgui";
import { createDismissLayer, createPresence } from "@hewel/zgui/primitives";
import { useBeforeLeave } from "@hewel/zgui/router";
import { getOverlayStatus, requestSessionLock } from "@hewel/zgui/shell-host";
import { captureNodePng, createHostQuery, onControlMessage, openAuthorizedDirectory } from "@hewel/zgui-services";

export const earlyCapture = captureNodePng(null as never); // top-level
export const earlyOverlay = getOverlayStatus(); // top-level
export const earlyQuery = createHostQuery(() => "a", () => null as never); // top-level

const Custom = createContext<number>(0);
export const badCtx = Custom({ value: 1 }); // context-provider

export function View() {
  createEffect(
    () => 1,
    () => {
      useWindowState(); // forbidden-apply
      createHostQuery(() => "a", () => null as never); // forbidden-apply
      createPresence(() => true); // forbidden-apply
    },
  );
  return (
    <box
      onClick={() => {
        onControlMessage(() => undefined); // disposable
        openAuthorizedDirectory("/tmp"); // disposable
        createInterval(() => {}, 100); // disposable
        createDismissLayer(null as never, () => {}); // disposable
        useBeforeLeave(() => {}); // disposable
        requestSessionLock(); // disposable
      }}
    />
  );
}
`,
    "utf8",
  );
  const badResult = await runOxlint(["--format=json", badFile]);
  assert.notEqual(badResult.status, 0);
  const { diagnostics } = JSON.parse(badResult.output);
  const codes = new Map();
  for (const d of diagnostics) {
    codes.set(d.code, (codes.get(d.code) ?? 0) + 1);
  }
  assert.equal(codes.get("zgui(no-top-level-service-call)"), 3, badResult.output);
  assert.equal(codes.get("zgui(no-raw-insert-or-provider)"), 1, badResult.output);
  assert.equal(codes.get("zgui(no-cleanup-in-forbidden-scope)"), 3, badResult.output);
  assert.equal(codes.get("zgui(no-unowned-disposable-call)"), 6, badResult.output);

  const strictConfig = path.join(dir, ".strict.oxlintrc.json");
  await writeFile(
    strictConfig,
    JSON.stringify({ extends: [path.join(workspaceRoot, "packages/ui/oxlint/strict.json")] }),
    "utf8",
  );
  const iconsRouterFile = path.join(dir, "icons-router.tsx");
  await writeFile(
    iconsRouterFile,
    `import { CHECK, Icon } from "@hewel/zgui/icons";
import { Link } from "@hewel/zgui/router";
export const Nav = () => (
  <>
    <Icon icon={CHECK} style={{ width: "16px" }} />
    <Link to="/home" style="padding: 4px">Home</Link>
  </>
);
`,
    "utf8",
  );
  let strictOutput = "";
  let strictStatus = 0;
  try {
    await execFileAsync(
      process.execPath,
      [oxlintBin, "--deny-warnings", "-c", strictConfig, iconsRouterFile],
      { cwd: dir, encoding: "utf8" },
    );
  } catch (error) {
    strictStatus = error.code ?? 1;
    strictOutput = `${error.stdout ?? ""}\n${error.stderr ?? ""}`;
  }
  assert.notEqual(strictStatus, 0);
  assert.equal(strictOutput.match(/zgui\(prefer-stylesheet\)/g)?.length, 2, strictOutput);
});

test("oxfmt checks and formats files with repository configuration", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-fmt-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "sample.ts");
  await writeFile(file, "export const add=(x:number)=>x+1\n", "utf8");
  await assert.rejects(
    execFileAsync(process.execPath, [oxfmtBin, "--check", "-c", fmtConfigPath, file], {
      cwd: workspaceRoot,
    }),
  );
  await execFileAsync(process.execPath, [oxfmtBin, "-c", fmtConfigPath, file], {
    cwd: workspaceRoot,
  });
  await execFileAsync(process.execPath, [oxfmtBin, "--check", "-c", fmtConfigPath, file], {
    cwd: workspaceRoot,
  });
});
