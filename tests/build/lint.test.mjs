import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { workspaceRoot } from "../../packages/build/src/build.ts";
import {
  ensureSdkPackagesBuilt,
  listOxlintOutputFiles,
} from "../../packages/build/src/internal.ts";

await ensureSdkPackagesBuilt(workspaceRoot);
const catalogMod = await import("../../packages/ui/dist/oxlint/catalog.js");
const scopeMod = await import("../../packages/ui/dist/oxlint/scope.js");

const execFileAsync = promisify(execFile);
const oxlintBin = path.join(workspaceRoot, "node_modules/oxlint/bin/oxlint");
const configPath = path.join(workspaceRoot, ".oxlintrc.json");

async function runOxlint(args, { config = configPath, cwd = workspaceRoot } = {}) {
  try {
    const r = await execFileAsync(
      process.execPath,
      [oxlintBin, "--deny-warnings", "-c", config, ...args],
      {
        cwd,
        encoding: "utf8",
      },
    );
    return { status: 0, output: `${r.stdout}\n${r.stderr}` };
  } catch (error) {
    return { status: error.code ?? 1, output: `${error.stdout ?? ""}\n${error.stderr ?? ""}` };
  }
}

async function lintRuleLines(t, rule, source) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-rule-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = path.join(dir, "fixture.tsx");
  await writeFile(file, source);
  const { output } = await runOxlint(["--format=json", file]);
  const { diagnostics } = JSON.parse(output);
  assert.ok(
    diagnostics.every(d => d.code),
    output,
  );
  return diagnostics
    .filter(d => d.code === `zgui(${rule})`)
    .sort((a, b) => a.labels[0].span.line - b.labels[0].span.line);
}

const reportLines = source =>
  source.split("\n").flatMap((line, i) => (line.endsWith("// report") ? [i + 1] : []));

test("oxlint catalog seals runtime exports, JSX tags, build outputs, and scope caching", async () => {
  for (const [subpath, entries] of Object.entries(catalogMod.EXPORT_CATALOG)) {
    const runtimeMod = await import(subpath);
    assert.deepEqual(Object.keys(entries).sort(), Object.keys(runtimeMod).sort(), subpath);
  }

  const jsxSource = await readFile(
    path.join(workspaceRoot, "packages/ui/src/jsx-runtime.ts"),
    "utf8",
  );
  const match = jsxSource.match(/interface IntrinsicElements\s*\{([\s\S]*?)\}/);
  assert.ok(match, "IntrinsicElements block not found");
  const actualTags = [...match[1].matchAll(/^\s*([a-z][a-z0-9-]*)\s*:/gm)].map(m => m[1]).sort();
  assert.deepEqual([...catalogMod.NATIVE_JSX_TAGS].sort(), actualTags);

  const uiDir = path.join(workspaceRoot, "packages/ui");
  const discovered = [...listOxlintOutputFiles(uiDir)].sort();
  const distEntries = (await readdir(path.join(uiDir, "dist/oxlint")))
    .filter(name => name.endsWith(".js"))
    .map(name => `oxlint/${name}`)
    .sort();
  assert.ok(discovered.includes("oxlint/catalog.js") && discovered.includes("oxlint/memory.js"));
  assert.deepEqual(discovered, distEntries);

  const id = name => ({ type: "Identifier", name });
  const lit = value => ({ type: "Literal", value });
  const assign = (name, value) => ({
    type: "ExpressionStatement",
    expression: { type: "AssignmentExpression", left: id(name), right: lit(value) },
  });
  const letDecl = (lhs, init) => ({
    type: "VariableDeclaration",
    kind: "let",
    declarations: [{ type: "VariableDeclarator", id: lhs, init }],
  });
  const program = {
    type: "Program",
    body: [
      {
        type: "FunctionDeclaration",
        id: id("mutate"),
        params: [],
        body: { type: "BlockStatement", body: [assign("count", 1), assign("pair", 2)] },
      },
      letDecl(
        { type: "ArrayPattern", elements: [id("count"), id("setCount")] },
        { type: "CallExpression", callee: id("createSignal"), arguments: [] },
      ),
      letDecl(id("pair"), lit(0)),
    ],
    comments: [],
  };
  const first = scopeMod.getScopeIndex(program, "/repo/apps/demo/src/app.tsx");
  assert.equal(first, scopeMod.getScopeIndex(program, "/repo/apps/demo/src/app.tsx"));
  const rootScope = first.getScope(program);
  assert.equal(scopeMod.resolveBinding(rootScope, "count")?.mutated, true);
  assert.equal(scopeMod.resolveBinding(rootScope, "pair")?.mutated, true);
});

const negativeCases = [
  [
    "no-direct-bridge",
    "bridge.ts",
    'export const leak = () => globalThis.__zgui.createElement("box");\n',
    /zgui\(no-direct-bridge\)/,
    /mountStylesheet/,
  ],
  [
    "no-raw-insert",
    "raw-insert.ts",
    'import { insert } from "@hewel/zgui/renderer";\nexport const bad = (p: unknown) => insert(p as never, "x");\n',
    /zgui\(no-raw-insert-or-provider\)/,
    /append\(\) or slot\(\)/,
  ],
  [
    "no-raw-provider-call",
    "raw-provider.ts",
    "declare const Ctx: { Provider(p: unknown): unknown };\nexport const x = Ctx.Provider({ value: 1 });\n",
    /zgui\(no-raw-insert-or-provider\)/,
    /provide\(\)/,
  ],
  [
    "no-raw-provider-jsx",
    "jsx-provider.tsx",
    'declare const Ctx: { Provider(p: { value: number; children: unknown }): unknown };\nexport const el = <Ctx.Provider value={1} children="x" />;\n',
    /zgui\(no-raw-insert-or-provider\)/,
    /explicit children prop/,
  ],
  [
    "no-unthemed-primitives",
    "mixed-ui.tsx",
    'import { Button } from "@hewel/zgui";\nimport { Badge } from "@hewel/zgui/components";\nexport const V = () => <><Button>Raw</Button><Badge>Ok</Badge></>;\n',
    /zgui\(no-unthemed-primitives-with-components\)/,
    /@hewel\/zgui\/components/,
  ],
  [
    "no-internal-imports",
    "internal.ts",
    'import { shared } from "../../packages/ui/src/components/shared.js";\nexport const x = shared;\n',
    /zgui\(no-internal-package-imports\)/,
    /public package entry points/,
  ],
  [
    "no-lint-suppression",
    "suppress.ts",
    `// ${"oxlint"}-disable-next-line no-unused-vars\nexport const ok = 1;\n`,
    /zgui\(no-lint-suppression\)/,
    /inline disable comments/,
  ],
  [
    "no-essay-comments",
    "essay.ts",
    "/*\n * 1\n * 2\n * 3\n * 4\n * 5\n * 6\n */\nexport const ok = 1;\n",
    /zgui\(no-essay-comments\)/,
    /concise \(<= 6 lines\)/,
  ],
  [
    "no-getter-spread",
    "getter.ts",
    'export const bad = (c: boolean, open: () => boolean) => ({ ...(c ? { get ariaLabelledBy() { return open() ? "a" : "b"; } } : {}) });\n',
    /zgui\(no-getter-object-spread\)/,
    /get ariaLabelledBy\(\)/,
  ],
  [
    "no-cleanup-in-ref-ui",
    "cleanup-ref.tsx",
    'import { observeGeometry } from "@hewel/zgui";\nexport const V = () => <scroll ref={el => observeGeometry(el, "scrollPosition", () => {})} />;\n',
    /zgui\(no-cleanup-in-ref\)/,
    /CLEANUP_IN_FORBIDDEN_SCOPE/,
  ],
  [
    "no-cleanup-in-ref-svc",
    "svc-ref.tsx",
    'import { spawnWorker } from "@hewel/zgui-services";\nexport const V = () => <box ref={() => spawnWorker("compute")} />;\n',
    /zgui\(no-cleanup-in-ref\)/,
    /ref=\{setNode\}/,
  ],
  [
    "no-top-level-svc-named",
    "top-svc.ts",
    'import { spawnCommand } from "@hewel/zgui-services";\nexport const req = spawnCommand("/usr/bin/uname", ["-s"]);\n',
    /zgui\(no-top-level-service-call\)/,
    /module top level before mount\(\)/,
  ],
  [
    "no-top-level-svc-ns",
    "top-svc-ns.ts",
    'import * as svc from "@hewel/zgui-services";\nexport const caps = svc.getResolvedCapabilities();\n',
    /zgui\(no-top-level-service-call\)/,
    /inside mount\(\)/,
  ],
  [
    "no-solid-web",
    "solid-web.ts",
    'import { render } from "solid-js/web";\nexport const r = render;\n',
    /zgui\(no-solid-web-imports\)/,
    /@hewel\/zgui/,
  ],
  [
    "no-solid-direct",
    "solid-dir.ts",
    'import { createSignal } from "solid-js";\nexport const s = createSignal;\n',
    /zgui\(no-solid-web-imports\)/,
    /@hewel\/zgui/,
  ],
  [
    "no-store-mutation",
    "store-mut.ts",
    'import { createStore } from "@hewel/zgui";\nexport function bad() { const [s] = createStore({ items: [1] }); s.items.push(2); return s; }\n',
    /solid\(no-store-mutation-outside-setter\)/,
    /setter/,
  ],
  [
    "no-write-in-memo",
    "write-memo.ts",
    'import { createMemo, createSignal } from "@hewel/zgui";\nexport function bad() { const [c, setC] = createSignal(0); return createMemo(() => { setC(1); return c(); }); }\n',
    /solid\(no-write-in-pure-computation\)/,
    /pure/,
  ],
  [
    "no-destructure",
    "destr.tsx",
    "export function Bad({ label }: { label: string }) { return <text>{label}</text>; }\n",
    /solid\(no-destructure\)/,
    /Destructuring component props/,
  ],
  [
    "no-accessor-prop",
    "acc-prop.tsx",
    'import { createSignal } from "@hewel/zgui";\nexport function Bad() { const [t, setT] = createSignal("hi"); return <box title={t} onClick={() => setT("next")} />; }\n',
    /solid\(no-accessor-as-prop\)/,
    /signal accessor/,
  ],
  [
    "no-single-arg-effect",
    "one-effect.ts",
    'import { createEffect } from "@hewel/zgui";\nexport function bad() { createEffect(() => {}); }\n',
    /solid\(no-single-arg-create-effect\)/,
    /compute and effect/,
  ],
  [
    "restricted-setTimeout",
    "timer.ts",
    "export const delay = () => setTimeout(() => {}, 10);\n",
    /eslint\(no-restricted-globals\)/,
    /createDelay\(\)/,
  ],
  [
    "restricted-rAF",
    "raf.ts",
    "export const tick = () => requestAnimationFrame(() => {});\n",
    /eslint\(no-restricted-globals\)/,
    /createSpring\(\)/,
  ],
  [
    "await-thenable",
    "await-num.ts",
    "export async function check() { const v = 42; return await v; }\n",
    /typescript\(await-thenable\)/,
    /not Promise-like|non-Promise/,
  ],
  [
    "no-static-sheet",
    "sheet.tsx",
    'import { mountStylesheet } from "@hewel/zgui";\nexport function App() { mountStylesheet("a", ".x { gap: 4px; }"); return <box />; }\n',
    /zgui\(no-static-component-stylesheet\)/,
    /\*\.module\.css.*StyleDependencies.*Stylist/,
  ],
  [
    "no-static-sheet-alias",
    "sheet-alias.tsx",
    'import { mountStylesheet as install } from "@hewel/zgui";\nexport function App() { const css = `.x { gap: 4px; }`; install("a", css as string); return <box />; }\n',
    /zgui\(no-static-component-stylesheet\)/,
    /src\/app\.css/,
  ],
];

test("oxlint rules reject architectural violations with actionable teaching messages", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  for (const [name, file, code, expected, guidance] of negativeCases) {
    const target = path.join(dir, file);
    await writeFile(target, code, "utf8");
    const result = await runOxlint([target]);
    assert.notEqual(result.status, 0, `${name} should fail lint`);
    assert.match(result.output, expected, name);
    assert.match(result.output, guidance, name);
  }
});

test("oxlint caps individual static payloads in UTF-8 bytes and array slots", async t => {
  const atLimit = "é".repeat(65536);
  const messages = await lintRuleLines(
    t,
    "no-oversized-inline-literal",
    [
      `export const largeString = "${atLimit}x";`,
      `export const largeTemplate = \`${atLimit}x\`;`,
      `export const largeArray = [${"0,".repeat(2000)}0];`,
      `export const fitsString = "${atLimit}";`,
      `export const fitsTemplate = \`${atLimit}\`;`,
      `export const fitsArray = [${"0,".repeat(2000)}];`,
      `export const interpolated = (x: string) => \`${atLimit}x\${x}\`;`,
      `export const rawTemplate = String.raw\`${atLimit}\\unicode\`;`,
    ].join("\n"),
  );
  assert.deepEqual(
    messages.map(d => d.labels[0].span.line),
    [1, 2, 3, 8],
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /assets\/.*@hewel\/zgui-services/);
  }
});

test("oxlint rejects discarding disposables in ownerless scopes, event bindings, and async continuations", async t => {
  const source = `import { createEffect as effect, createRoot, observeGeometry, renderApp, runWithOwner } from "@hewel/zgui";
import * as solid from "#solid";
import { openDatabase as open, watchDirectory } from "@hewel/zgui-services";
import * as services from "@hewel/zgui-services";
function handler() { watchDirectory(); } // report
const arrow = () => { watchDirectory(); }; // report
function ordinary() { watchDirectory(); }
export function setup() {
  observeGeometry();
  effect(() => 1, () => { observeGeometry(); }); // report
  solid.createRenderEffect(() => 1, async () => { await open(); }); // report
  effect(() => 1, () => watchDirectory());
  effect(() => 1, () => { const handle = watchDirectory(); handle.close(); });
  effect(() => 1, () => { solid.createRoot(() => { watchDirectory(); }); });
}
export function App() {
  const local = () => { watchDirectory(); }; // report
  const props = { onClick() { watchDirectory(); }, onKeyDown: handler, once: () => { watchDirectory(); } }; // report
  use(props, ordinary);
  return <control onClick={handler} onPointerDown={arrow} onKeyDown={local}
    on:click={() => { watchDirectory(); }} // report
    onMouseUp={() => { services["connectUnixSocket"](); }} // report
    onMouseDown={() => { use(services.connectUnixSocket()); }} />;
}
export function Shadow(open: () => void, runWithOwner: (o: unknown, fn: () => void) => void) {
  return <control onClick={() => { open(); runWithOwner(owner, () => { watchDirectory(); }); }} />; // report
}
export function Nested() {
  return <control onClick={() => {
    [1].forEach(() => { watchDirectory(); }); // report
    createRoot(() => { [1].forEach(() => { watchDirectory(); }); });
    runWithOwner(owner, () => { watchDirectory(); });
    renderApp(() => { watchDirectory(); return <text />; }, root);
  }} />;
}
export async function run(stream: AsyncIterable<unknown>) {
  watchDirectory();
  await open();
  services.openKvStore(); // report
  await open(); // report
  const handle = await open();
  use(handle);
  createRoot(async () => { await wait(); watchDirectory(); }); // report
  for await (const item of stream) {
    use(item);
    watchDirectory(); // report
    createRoot(() => { watchDirectory(); });
  }
}
export async function branches(ready: boolean) {
  if (ready) { await wait(); watchDirectory(); } else { watchDirectory(); } // report
  watchDirectory();
  ready && (await wait(), watchDirectory(), 0); // report
}
`;
  const messages = await lintRuleLines(t, "no-unowned-disposable-call", source);
  assert.deepEqual(
    messages.map(d => d.labels[0].span.line),
    reportLines(source),
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /getOwner\(\) === null.*onCleanup.*retain.*(?:close|dispose)/i);
  }
});

test("oxlint rejects unbounded effect appends and recognizes genuine bounds and shadowing", async t => {
  const source = `import { createEffect as effect, createRenderEffect, createSignal, untrack } from "@hewel/zgui";
import * as solid from "#solid";
export function setup(ready: boolean) {
  const [items, setItems] = createSignal<number[]>([]);
  const [other, setOther] = solid.createSignal<number[]>([]);
  const LIMIT = 100;
  effect(() => { setItems([...items(), 1]); }); // report
  solid.createRenderEffect(() => items(), () => { setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { setItems(prev => [...prev, 1]); }); // report
  createRenderEffect([items, other], () => { setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { setItems(prev => [...prev, 1].slice(-LIMIT)); });
  effect(items, () => { setItems(prev => [...prev.slice(-LIMIT), 1]); });
  effect(other, () => { setItems(prev => [...prev, 1]); });
  effect(() => items(), () => { setOther(prev => [...prev, 1]); });
  effect(() => untrack(() => items()), () => { setItems(prev => [...prev, 1]); });
  effect(() => items(), () => { const later = () => setItems(prev => [...prev, 1]); use(later); });
  effect(items, () => { if (items().length < LIMIT) setItems(prev => [...prev, 1]); });
  effect(items, () => { if (items().length >= LIMIT) return; setItems(prev => [...prev, 1]); });
  effect(items, () => { setItems(prev => (prev.length < LIMIT ? [...prev, 1] : prev)); });
  effect(items, () => { const count = items().length; if (count < LIMIT) setItems(prev => [...prev, 1]); });
  effect(items, () => { if (items().length >= LIMIT) use(items()); else setItems(prev => [...prev, 1]); });
  effect(items, () => { if (items().length > LIMIT) setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { if (other().length < LIMIT) setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { if (items().length < LIMIT || ready) setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { if (items().length >= LIMIT && ready) return; setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { if (items().length < Infinity) setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { let count = items().length; count = 0; if (count < LIMIT) setItems(prev => [...prev, 1]); }); // report
  effect(items, () => { setItems(prev => (ready ? [...prev, 1] : [...prev, 2].slice(-LIMIT))); }); // report
  { const items = () => []; effect(items, () => { setItems(prev => [...prev, 1]); }); }
}
`;
  const messages = await lintRuleLines(t, "no-unbounded-effect-append", source);
  assert.deepEqual(
    messages.map(d => d.labels[0].span.line),
    reportLines(source),
  );
  for (const { message, severity } of messages) {
    assert.equal(severity, "error");
    assert.match(message, /items\(\).*\.slice\(/);
  }
});

test("oxlint distinguishes tracked cleanup failures from ownerless effect apply callbacks", async t => {
  const source = `import { createEffect, createInterval, onCleanup, onSettled } from "@hewel/zgui";
import { createRenderEffect, createRoot, createTrackedEffect } from "#solid";
import { openSystemDirectory, readTextAsset, registerImageAsset, watchSystemDirectory, watchVolumes } from "@hewel/zgui-services";
export function setup() {
  onSettled(() => {
    watchVolumes(() => {});
    createRoot(dispose => { onCleanup(() => {}); return dispose; });
    const later = () => watchVolumes(() => {});
    void <control onClick={later} onPointerDown={() => { watchVolumes(() => {}); }} />;
    void readTextAsset("notes.txt");
    registerImageAsset("hero.png").release();
  });
  createTrackedEffect((() => { (() => { openSystemDirectory("/media"); })(); return () => {}; }) as () => () => void);
  createEffect(() => 1, () => {
    onCleanup(() => {});
    createRoot(dispose => { onCleanup(() => {}); return dispose; });
    return createInterval(() => {}, 100);
  });
  createRenderEffect(() => openSystemDirectory("/media"), directory => {
    onCleanup(() => {});
    return watchSystemDirectory(directory, undefined, () => {});
  });
}
`;
  const messages = await lintRuleLines(t, "no-cleanup-in-forbidden-scope", source);
  assert.deepEqual(
    messages.map(d => d.labels[0].span.line),
    [6, 13, 15, 20],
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

test("exported recommended and strict presets work standalone for downstream consumers", async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "zgui-presets-lint-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const [recConfig, strictConfig] = [
    path.join(dir, ".rec.oxlintrc.json"),
    path.join(dir, ".strict.oxlintrc.json"),
  ];
  await writeFile(
    recConfig,
    JSON.stringify({ extends: [path.join(workspaceRoot, "packages/ui/oxlint/recommended.json")] }),
  );
  await writeFile(
    strictConfig,
    JSON.stringify({ extends: [path.join(workspaceRoot, "packages/ui/oxlint/strict.json")] }),
  );

  const recGood = path.join(dir, "rec-good.tsx");
  await writeFile(
    recGood,
    `import { For, createDelay, createSignal, createStore, observeGeometry, onSettled, renderApp, untrack } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { spawnCommand } from "@hewel/zgui-services";
export const mount = (root: NativeNode) => renderApp(() => {
  const [scroller, setScroller] = createSignal<NativeNode | null>(null);
  const [rev, setRev] = createSignal(0, { ownedWrite: true });
  const [state, setState] = createStore({ items: [{ id: "a" }] });
  observeGeometry(scroller, "scrollPosition", () => {});
  onSettled(() => { setRev(untrack(rev) + 1); setState(draft => { draft.items.push({ id: "b" }); }); });
  createDelay().schedule(50, () => { spawnCommand("/usr/bin/uname", ["-s"]); });
  return <scroll ref={setScroller}><text>{rev()}</text><For each={state.items}>{it => <text>{it.id}</text>}</For><For each={state.items} keyed={false}>{it => <text>{it().id}</text>}</For></scroll>;
}, root);
`,
  );
  const recGoodRes = await runOxlint(["--format=json", recGood], { config: recConfig, cwd: dir });
  assert.equal(recGoodRes.status, 0, recGoodRes.output);
  assert.deepEqual(JSON.parse(recGoodRes.output).diagnostics, []);

  const recBad = path.join(dir, "rec-bad.tsx");
  await writeFile(
    recBad,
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
  );
  const recBadRes = await runOxlint([recBad], { config: recConfig, cwd: dir });
  assert.notEqual(recBadRes.status, 0);
  for (const code of [
    /zgui\(no-solid-web-imports\)/,
    /zgui\(no-top-level-service-call\)/,
    /zgui\(no-cleanup-in-ref\)/,
    /zgui\(no-getter-object-spread\)/,
    /solid\(no-store-mutation-outside-setter\)/,
  ])
    assert.match(recBadRes.output, code);

  const strictGood = path.join(dir, "strict-good.tsx");
  await writeFile(
    strictGood,
    `import { createSignal, mountShellStylesheet, mountStylesheet, untrack } from "@hewel/zgui";
import { Button as ZButton } from "@hewel/zgui/components";
mountStylesheet("app-static", ".card { padding: 8px; }");
mountShellStylesheet("shell-static", ":root { margin: 0; }");
function Bar(props: { style?: string }) { return <box data-kind={props.style} />; }
export function GoodView(props: { style?: Record<string, string>; spring: () => string; ratio: () => number; pct: () => number; canvasW: () => number; ready: () => boolean; hidden: () => boolean; display?: string }) {
  const [color, setColor] = createSignal("#fff");
  const mountDynamic = () => mountStylesheet("dyn", \`.dyn { color: \${color()}; }\`);
  const mutated = { width: "100px" };
  mutated.width = \`\${untrack(() => props.canvasW())}px\`;
  void mountDynamic;
  return (
    <column style={props.style}>
      <box style={{ transform: props.spring(), opacity: props.ratio() }} />
      <box style={{ "--progress": props.pct(), "--tone": "accent" }} />
      <box style={{ width: props.ready() ? \`\${props.canvasW()}px\` : "0px", display: props.hidden() ? "none" : props.display }} />
      <box style={null} />
      <box style={mutated} />
      <Bar style="floating" />
      <ZButton style={{ transform: props.spring() }} onClick={() => setColor("#000")}>Go</ZButton>
    </column>
  );
}
`,
  );
  const strictGoodRes = await runOxlint(["--format=json", strictGood], {
    config: strictConfig,
    cwd: dir,
  });
  assert.equal(strictGoodRes.status, 0, strictGoodRes.output);
  assert.deepEqual(JSON.parse(strictGoodRes.output).diagnostics, []);

  const strictBad = path.join(dir, "strict-bad.tsx");
  await writeFile(
    strictBad,
    `import { WindowSurface as Win, mountStylesheet } from "@hewel/zgui";
import * as UI from "@hewel/zgui/components";
import { Trigger } from "@hewel/zgui/primitives";
import { CHECK, Icon } from "@hewel/zgui/icons";
import { Link } from "@hewel/zgui/router";
const base = { padding: "8px" };
export const V = (open: () => boolean, spring: () => string) => {
  mountStylesheet("s", ".a{}");
  return <>
    <box style="width: 220px" />
    <box style={{ ...base, zIndex: -1 }} />
    <box style={open() ? { display: "flex" } : null} />
    <box style={{ gap: "8px", "--zgui-ring": "2px", "--tone": "ok", transform: spring() }} />
    <text style={{ color: open() ? "var(--a)" : "var(--b)" }}>hi</text>
    <Win style="gap: 4px" />
    <UI.Button style={{ width: "100px" }} />
    <Trigger style={{ padding: "4px" }} />
    <Icon icon={CHECK} style={{ width: "16px" }} />
    <Link to="/home" style="padding: 4px">Home</Link>
  </>;
};
`,
  );
  const strictBadRes = await runOxlint(["--format=json", strictBad], {
    config: strictConfig,
    cwd: dir,
  });
  assert.notEqual(strictBadRes.status, 0);
  const strictDiags = JSON.parse(strictBadRes.output).diagnostics;
  assert.equal(
    strictDiags.filter(d => d.code === "zgui(prefer-stylesheet)").length,
    10,
    strictBadRes.output,
  );
  assert.equal(
    strictDiags.filter(d => d.code === "zgui(no-static-component-stylesheet)").length,
    1,
    strictBadRes.output,
  );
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
function insert(list: string[], item: string) { list.push(item); }
function Group(props: { label: string }) { return <text>{props.label}</text>; }
export function View() {
  const items: string[] = [];
  insert(items, "ok");
  return <box onClick={() => { createTimeout(() => {}, 10); httpRequest({ url: "https://example.com" }); spawnCommand("/usr/bin/true", []); startInternalDrag(null as never, { types: ["text/plain"], payload: "x" }); }}><Group label="ok" /></box>;
}
`,
  );
  assert.equal((await runOxlint(["--format=json", cleanFile])).status, 0);

  const badFile = path.join(dir, "bad.tsx");
  await writeFile(
    badFile,
    `import { createContext, createEffect, createInterval, useWindowState } from "@hewel/zgui";
import { createDismissLayer, createPresence } from "@hewel/zgui/primitives";
import { useBeforeLeave } from "@hewel/zgui/router";
import { getOverlayStatus, requestSessionLock } from "@hewel/zgui/shell-host";
import { captureNodePng, createHostQuery, onControlMessage, openAuthorizedDirectory } from "@hewel/zgui-services";
export const earlyCapture = captureNodePng(null as never);
export const earlyOverlay = getOverlayStatus();
export const earlyQuery = createHostQuery(() => "a", () => null as never);
const Custom = createContext<number>(0);
export const badCtx = Custom({ value: 1 });
export function View() {
  createEffect(() => 1, () => { useWindowState(); createHostQuery(() => "a", () => null as never); createPresence(() => true); });
  return <box onClick={() => { onControlMessage(() => undefined); openAuthorizedDirectory("/tmp"); createInterval(() => {}, 100); createDismissLayer(null as never, () => {}); useBeforeLeave(() => {}); requestSessionLock(); }} />;
}
`,
  );
  const badResult = await runOxlint(["--format=json", badFile]);
  assert.notEqual(badResult.status, 0);
  const codes = new Map();
  for (const d of JSON.parse(badResult.output).diagnostics)
    codes.set(d.code, (codes.get(d.code) ?? 0) + 1);
  assert.deepEqual(
    [
      "no-top-level-service-call",
      "no-raw-insert-or-provider",
      "no-cleanup-in-forbidden-scope",
      "no-unowned-disposable-call",
    ].map(r => codes.get(`zgui(${r})`)),
    [3, 1, 3, 6],
    badResult.output,
  );
});
