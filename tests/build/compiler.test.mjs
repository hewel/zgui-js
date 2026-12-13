import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync } from "node:fs";
import {
  mkdtemp,
  mkdir,
  writeFile,
  readFile,
  readlink,
  realpath,
  rm,
  readdir,
  symlink,
} from "node:fs/promises";
import { createRequire } from "node:module";
import { createHash } from "node:crypto";
import { pathToFileURL } from "node:url";
import path from "node:path";
import {
  DEFAULT_RETAIN_GENERATIONS,
  bundle,
  contentDigest,
  pruneGenerations,
  publishApplication,
  publishGeneration,
  workspaceRoot,
} from "../../packages/build/src/build.ts";
import { buildApplication } from "../../packages/build/src/index.ts";
import { validateModule } from "../../packages/build/src/validate.ts";
import { rebuildQueue, watchApplication } from "../../packages/build/src/watch.ts";
import { typecheckProject, typecheckProjectAsync } from "../../packages/build/src/typecheck.ts";
import { compileBundle, watchBundle } from "../../packages/build/src/compiler.ts";
import { publishBuildStatus } from "../../packages/build/src/publication.ts";

const require = createRequire(new URL("../../packages/build/package.json", import.meta.url));
const { TraceMap, originalPositionFor } = require("@jridgewell/trace-mapping");
const readJson = async p => JSON.parse(await readFile(p, "utf8"));
const sha256 = bytes => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
const entry = "export const hostApiVersion = 1; export function mount(root) { return () => {}; }";
const validEntry = `import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
function App() {
  const [count] = createSignal(0);
  if (count() < 0) throw new Error("mapped failure");
  return <text>Count: {count()}</text>;
}
export function mount(root: NativeNode): () => void {
  return renderApp(() => <App />, root);
}
`;

async function fixture(t) {
  const dir = await mkdtemp(path.join(workspaceRoot, "tests/build/.fixture-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await mkdir(path.join(dir, "src"));
  await writeFile(path.join(dir, "package.json"), '{"type":"module"}\n');
  await writeFile(
    path.join(dir, "tsconfig.json"),
    JSON.stringify({
      compilerOptions: {
        target: "ES2022",
        module: "ESNext",
        moduleResolution: "Bundler",
        lib: ["ES2022"],
        types: [],
        strict: true,
        noEmit: true,
        jsx: "preserve",
        jsxImportSource: "@hewel/zgui",
      },
      include: ["src"],
    }),
  );
  await writeFile(path.join(dir, "src/main.tsx"), validEntry);
  return dir;
}

function makeTake() {
  let next = Promise.withResolvers();
  return {
    resolve: v => next.resolve(v),
    reject: e => next.reject(e),
    take: async () => {
      const r = await next.promise;
      next = Promise.withResolvers();
      return r;
    },
  };
}

function positionOf(code, needle) {
  const idx = code.indexOf(needle);
  assert.ok(idx >= 0, `missing ${needle}`);
  const prefix = code.slice(0, idx);
  return { line: prefix.split("\n").length, column: prefix.length - prefix.lastIndexOf("\n") - 1 };
}

test("app and worker bundles reject JSON sources over 128 KiB and accept the exact byte limit", async t => {
  const dir = await fixture(t);
  const [main, worker, payload, tsconfig] = [
    "src/main.tsx",
    "src/worker.mjs",
    "src/payload.json",
    "tsconfig.json",
  ].map(p => path.join(dir, p));
  const build = () => buildApplication("fixture", { appDirectory: dir });
  const cfg = await readJson(tsconfig);
  cfg.compilerOptions.resolveJsonModule = true;
  await writeFile(tsconfig, JSON.stringify(cfg));
  const jsonImport = 'import payload from "./payload.json"; export { payload };';
  await writeFile(main, `${validEntry}\n${jsonImport}`);
  const atLimit = `"${"é".repeat(65535)}"`;
  await writeFile(payload, `${atLimit}\n`);
  const guidance = /payload\.json.*128 KiB.*assets\/.*@hewel\/zgui-services/s;
  await assert.rejects(build(), guidance);

  await writeFile(main, validEntry);
  await writeFile(worker, jsonImport);
  await writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({ zgui: { workers: { compute: "src/worker.mjs" } } }),
  );
  await assert.rejects(build(), guidance);
  await writeFile(payload, atLimit);
  const { dist, manifest } = await build();
  const compiled = await import(pathToFileURL(path.join(dist, manifest.workers[0].path)));
  assert.equal(compiled.payload.length, 65535);
});

test("published app, lazy, and worker modules use the selected profile's byte budget before bytecode", async t => {
  const dir = await fixture(t);
  const [pkg, main, large] = ["package.json", "src/main.tsx", "src/large.mjs"].map(p =>
    path.join(dir, p),
  );
  const warnings = [];
  t.mock.method(console, "warn", msg => warnings.push(msg));
  const build = opts => buildApplication("fixture", { appDirectory: dir, ...opts });
  const setProfile = resourceProfile =>
    writeFile(
      pkg,
      JSON.stringify({ zgui: { resourceProfile, workers: { compute: "src/worker.mjs" } } }),
    );
  const writePayload = (file, mib) =>
    writeFile(file, `export const payload = "${"é".repeat(mib * 512 * 1024)}";`);

  await writeFile(path.join(dir, "src/large.d.mts"), "export const payload: string;");
  await writeFile(main, `${validEntry}\nexport { payload } from "./large.mjs";`);
  await writePayload(large, 2);
  await build();
  assert.equal(warnings.length, 1);
  assert.match(warnings.pop(), /app\.mjs.*standard.*2 MiB/i);

  await writePayload(large, 6);
  await assert.rejects(
    build({ bytecode: true, hostExecutable: path.join(dir, "not-a-host") }),
    /app\.mjs.*standard.*6 MiB.*assets\/.*extended/is,
  );
  assert.deepEqual(warnings, []);

  await writeFile(main, `${validEntry}\nexport const load = () => import("./large.mjs");`);
  await writePayload(path.join(dir, "src/worker.mjs"), 2);
  await writePayload(large, 2);
  await setProfile("standard");
  const { manifest } = await build();
  assert.ok(
    warnings.some(m => m.includes(manifest.chunks[0].path)) &&
      warnings.some(m => m.includes(manifest.workers[0].path)) &&
      warnings.length === 2,
  );
  warnings.length = 0;

  await setProfile("extended");
  await writePayload(large, 6);
  const extended = await build();
  assert.equal(extended.manifest.resourceProfile, "extended");
  assert.equal(warnings.length, 1);
  assert.match(warnings.pop(), /extended.*6 MiB/i);

  await writePayload(path.join(dir, "src/worker.mjs"), 16);
  await assert.rejects(build(), /workers\/compute\.mjs.*extended.*16 MiB/is);
});

test("local TypeScript CLI checks project paths literally, never emits, and preserves diagnostics", async t => {
  const dir = await mkdtemp(path.join(workspaceRoot, "tests/build/.fixture-cli ; "));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await mkdir(path.join(dir, "src"));
  const [config, source] = [path.join(dir, "tsconfig.json"), path.join(dir, "src/main.ts")];
  await writeFile(
    config,
    JSON.stringify({
      compilerOptions: {
        target: "ES2022",
        module: "ESNext",
        lib: ["ES2022"],
        types: [],
        strict: true,
        noEmit: false,
        outDir: "dist",
      },
      include: ["src"],
    }),
  );
  await writeFile(source, "export const value: number = 1;\n");
  assert.equal(typecheckProject(config), undefined);
  assert.ok(!(await readdir(dir)).includes("dist"));

  await writeFile(source, 'export const value: number = "wrong";\n');
  assert.throws(
    () => typecheckProject(config),
    /main\.ts\(1,\d+\): error TS2322:.*not assignable to type 'number'/s,
  );
  assert.ok(!(await readdir(dir)).includes("dist"));
  assert.throws(
    () => typecheckProject(path.join(dir, "missing.json")),
    /error TS5058:.*missing\.json/,
  );
});

test("AST validation distinguishes nested async work, host exports, dynamic imports, and forbidden globals", () => {
  for (const ok of [
    `${entry}\nasync function work() { await Promise.resolve(); for await (const x of []) {} }`,
    `${entry}\nconst message = 'import("node:fs") and await';`,
    `${entry}\nfunction lazy() { return import('./chunks/lazy.mjs'); }`,
    `${entry}\nfunction merge() { return (() => arguments[0])(); }`,
    "const version=1; const start=() => () => {}; export {version as hostApiVersion, start as mount};",
  ]) {
    validateModule(ok, {
      bundled: true,
      entry: true,
      allowedChunks: new Set(["app.mjs", "chunks/lazy.mjs"]),
    });
  }
  for (const [code, opts, pattern] of [
    [`${entry}\nawait Promise.resolve();`, {}, /Top-level await/],
    [`${entry}\nfor await (const x of []) {}`, {}, /Top-level await/],
    [`${entry}\nclass C { [await Promise.resolve()]() {} }`, {}, /Top-level await/],
    [`${entry}\nfunction lazy(p) { return import(p); }`, {}, /static string literal/],
    [
      `${entry}\nfunction lazy() { return import('./missing.mjs'); }`,
      { bundled: true, allowedChunks: new Set(["app.mjs"]) },
      /unresolved dynamic import/,
    ],
    [`${entry}\nimport 'unresolved';`, { bundled: true }, /unresolved runtime import/],
    [`${entry}\nexport * from 'external';`, { bundled: true }, /external re-export/],
    [`${entry}\nconsole.log(document);`, { bundled: true }, /Unsupported runtime global: document/],
    [`${entry}\nrequire('fs');`, { bundled: true }, /Runtime require/],
    [
      `${entry}\nconst args = arguments;`,
      { bundled: true },
      /Unsupported runtime global: arguments/,
    ],
    [
      `${entry}\nconst args = () => arguments;`,
      { bundled: true },
      /Unsupported runtime global: arguments/,
    ],
    [
      `${entry}\nclass C { [arguments[0]]() {} }`,
      { bundled: true },
      /Unsupported runtime global: arguments/,
    ],
    [
      "export const hostApiVersion=2; export function mount() {}",
      { bundled: true, entry: true },
      /Entry must export/,
    ],
    [
      "export let hostApiVersion=1; hostApiVersion=2; export function mount() {}",
      { bundled: true, entry: true },
      /Entry must export/,
    ],
    ["export const hostApiVersion=1;", { bundled: true, entry: true }, /Entry must export/],
    [
      "export const hostApiVersion=1; export async function mount() {}",
      { bundled: true, entry: true },
      /Entry must export/,
    ],
    [
      "export const hostApiVersion=1; export const mount=42;",
      { bundled: true, entry: true },
      /Entry must export/,
    ],
  ]) {
    assert.throws(() => validateModule(code, opts), pattern, code);
  }
});

test("real TSX bundles have one reactive runtime, composed maps, resources, and verifiable identity", async t => {
  const dir = await fixture(t);
  await writeFile(path.join(dir, "src/app.css"), "text { color: #123456; }\n");
  await mkdir(path.join(dir, "assets/icons"), { recursive: true });
  await writeFile(path.join(dir, "assets/icons/mark.bin"), Buffer.from([0, 255, 1, 42]));
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  assert.deepEqual(
    [manifest.hostApiVersion, manifest.schemaVersion, manifest.styles, manifest.assets],
    [1, 2, ["app.css"], ["assets/icons/mark.bin"]],
  );

  const root = await realpath(dist);
  const names = Object.keys(manifest.artifactDigests).sort();
  const files = new Map(
    await Promise.all(names.map(async n => [n, await readFile(path.join(root, n))])),
  );
  for (const name of names) assert.equal(manifest.artifactDigests[name], sha256(files.get(name)));

  const sort = v =>
    Array.isArray(v)
      ? v.map(sort)
      : v && typeof v === "object"
        ? Object.fromEntries(
            Object.keys(v)
              .sort()
              .map(k => [k, sort(v[k])]),
          )
        : v;
  const { buildId, ...identity } = manifest;
  assert.equal(buildId, sha256(JSON.stringify(sort(identity))));
  assert.deepEqual(
    [names.includes("style-origins.json"), names.includes("build-info.json")],
    [false, true],
  );

  const mod = await import(pathToFileURL(path.join(root, manifest.entry)));
  assert.deepEqual([mod.hostApiVersion, typeof mod.mount], [1, "function"]);
  const code = files.get("app.mjs").toString();
  const mapJson = JSON.parse(files.get("app.mjs.map"));
  const original = originalPositionFor(
    new TraceMap(mapJson),
    positionOf(code, 'throw new Error("mapped failure")'),
  );
  assert.ok(original.source.endsWith("src/main.tsx") && original.line === 6);
  assert.ok(mapJson.sourcesContent.includes(validEntry));

  const info = await readJson(path.join(root, "build-info.json"));
  assert.equal(info.bun, Bun.version);
  assert.ok(!Object.hasOwn(info, "node"));
  for (const pkg of ["solid-js", "@solidjs/universal", "@solidjs/compiler", "tsrs", "rolldown"])
    assert.match(info.packages[pkg], /^\d+\.\d+\.\d+/, pkg);
  assert.equal(
    Object.keys(info.packages).some(n => n.includes("babel")),
    false,
  );
  assert.deepEqual(info.engine, {
    name: "Ibex",
    revision: "268e3c896c5f43aaaef7de769fb6caf51cadbe67",
  });
  assert.equal(
    info.cargoLock.digest,
    sha256(await readFile(path.join(workspaceRoot, "Cargo.lock"))),
  );
  assert.deepEqual(
    [
      info.graph.chunks.length,
      info.graph.chunks[0].imports,
      info.graph.chunks[0].dynamicImports,
      info.lockfile.path,
    ],
    [1, [], [], "bun.lock"],
  );
  assert.equal(info.lockfile.digest, sha256(await readFile(path.join(workspaceRoot, "bun.lock"))));
  assert.equal(contentDigest(files, manifest), manifest.buildId);
  assert.throws(
    () =>
      contentDigest(new Map([...files, ["build-info.json", Buffer.from("tampered")]]), manifest),
    /Artifact digest mismatch/,
  );

  const firstTarget = await readlink(dist);
  const second = await buildApplication("fixture", { appDirectory: dir });
  assert.equal(second.manifest.buildId, manifest.buildId);
  assert.notEqual(await readlink(dist), firstTarget);
  assert.equal(await readFile(path.join(root, "app.mjs"), "utf8"), code);
});

test("publication does not seal build provenance with an abbreviated Ibex revision", async t => {
  const appDirectory = await fixture(t);
  const root = path.join(appDirectory, "checkout");
  await mkdir(path.join(root, "vendor/ibex"), { recursive: true });
  await writeFile(path.join(root, "vendor/ibex/REVISION"), "268e3c8\n");
  const compiled = await bundle(path.join(appDirectory, "src/main.tsx"), { appDirectory });
  await assert.rejects(
    publishApplication("fixture", compiled, { appDirectory, root }),
    /must contain a full Ibex Git revision/,
  );
});

test("Lightning CSS Modules compile scoped rules, flatten nesting, preserve --zui-* tokens, and merge deterministically", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/card.module.css"),
    `.root {
  color: var(--zui-color-foreground); background: oklch(0.62 0.12 240); font-size: 23px;
  box-shadow: 0 2px 4px black; text-shadow: 1px 1px black; filter: brightness(0.5);
  backdrop-filter: blur(4px); mix-blend-mode: multiply; isolation: isolate;
  font-variation-settings: "wght" 650; white-space: pre-wrap; text-overflow: ellipsis;
  pointer-events: none; user-select: none; translate: 10px 20%; rotate: 15deg; scale: 1.25;
  &:hover { opacity: 0.9; }
}\n`,
  );
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import styles from "./card.module.css";\n${validEntry.replace("<text>", "<text class={styles.root}>")}`,
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  assert.deepEqual(
    [
      manifest.schemaVersion,
      manifest.styleSystem.name,
      manifest.styleSystem.profile,
      manifest.styles,
    ],
    [2, "lightningcss", "lightningcss-v1", ["app.css"]],
  );
  const css = await readFile(path.join(dist, "app.css"), "utf8");
  for (const re of [
    /var\(--zui-color-foreground\)/,
    /oklch\(/,
    /:hover\s*\{[^}]*opacity:\s*\.?9/,
    /font-variation-settings:\s*["']wght["'] 650/,
  ])
    assert.match(css, re);
  assert.doesNotMatch(css, /-webkit-|-moz-|@layer/);
});

test("missing Solid compiler maps and missing CSS output cannot publish a candidate", async t => {
  const dir = await fixture(t);
  const source = path.join(dir, "src/main.tsx");
  await assert.rejects(
    compileBundle(source, {
      root: workspaceRoot,
      appDirectory: dir,
      jsxTransform: async () => ({ code: entry, map: null }),
    }),
    /no code or source map/,
  );
  let pluginRan = false;
  const result = await compileBundle(source, {
    root: workspaceRoot,
    appDirectory: dir,
    plugins: [
      {
        name: "test-plugin-hook",
        buildStart() {
          pluginRan = true;
        },
      },
    ],
  });
  assert.equal(pluginRan, true);
  const withoutCss = new Map([...result.files].filter(([n]) => n !== "app.css"));
  await assert.rejects(
    publishApplication(
      "fixture",
      { ...result, files: withoutCss },
      { root: workspaceRoot, appDirectory: dir },
    ),
    /Missing Lightning CSS compilation output/,
  );
});

test("manifest v2 fonts seal into build identity without leaking paths and reject missing assets", async t => {
  const dir = await fixture(t);
  await mkdir(path.join(dir, "assets"));
  await writeFile(path.join(dir, "assets/font.ttf"), Buffer.from([0, 1, 2, 3]));
  await writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({
      name: "fonts-fixture",
      type: "module",
      zgui: { fonts: [{ family: "Fixture Font", path: "assets/font.ttf" }] },
    }),
  );
  const built = await buildApplication("fixture", { appDirectory: dir });
  assert.deepEqual(built.manifest.fonts, [{ family: "Fixture Font", path: "assets/font.ttf" }]);
  assert.match(built.manifest.styleSystem.configDigest, /^sha256:[a-f0-9]{64}$/);
  assert.deepEqual(
    (await readJson(path.join(built.dist, "build-info.json"))).styleSystem,
    built.manifest.styleSystem,
  );
  for (const name of ["build-info.json", "app.mjs.map"]) {
    const bytes = await readFile(path.join(built.dist, name), "utf8");
    assert.ok(!bytes.includes(dir) && !bytes.includes(workspaceRoot), `leaked path in ${name}`);
  }
  await writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({ zgui: { fonts: [{ family: "Missing", path: "assets/missing.ttf" }] } }),
  );
  const prev = await readlink(built.dist);
  await assert.rejects(
    buildApplication("fixture", { appDirectory: dir }),
    /Font path must be a declared asset/,
  );
  assert.equal(await readlink(built.dist), prev);
});

test(
  "CSS Modules watch updates changed rules, syncs .d.ts on class rename, and prunes deleted modules",
  { timeout: 30000 },
  async t => {
    const dir = await fixture(t);
    const [cssFile, main] = [
      path.join(dir, "src/extra.module.css"),
      path.join(dir, "src/main.tsx"),
    ];
    const makeMain = cls =>
      `import styles from "./extra.module.css";\n${validEntry.replace("<text>", `<text class={styles.${cls}}>`)}`;
    await writeFile(cssFile, ".alpha { opacity: 0.123; }\n");
    await writeFile(main, makeMain("alpha"));
    const q = makeTake();
    const watcher = watchApplication("fixture", {
      appDirectory: dir,
      onSuccess: q.resolve,
      onError: q.reject,
    });
    const css = async r => readFile(path.join(r.dist, "app.css"), "utf8");
    try {
      assert.match(await css(await q.take()), /opacity:\s*0?\.123/);
      await writeFile(cssFile, ".beta { opacity: 0.456; }\n");
      await writeFile(main, makeMain("beta"));
      let renamed;
      do renamed = await css(await q.take());
      while (!/opacity:\s*0?\.456/.test(renamed));
      assert.doesNotMatch(renamed, /opacity:\s*0?\.123/);
      const dts = await readFile(`${cssFile}.d.ts`, "utf8");
      assert.match(dts, /readonly beta: string;/);
      assert.doesNotMatch(dts, /readonly alpha: string;/);
      await rm(cssFile);
      await writeFile(main, validEntry);
      let detached;
      do detached = await css(await q.take());
      while (detached !== "");
      await assert.rejects(() => readFile(`${cssFile}.d.ts`, "utf8"), { code: "ENOENT" });
    } finally {
      await watcher.close();
    }
  },
);

test("native services bundle lazily with one Solid runtime and declared text assets", async t => {
  const dir = await fixture(t);
  const source =
    'import { readTextAsset } from "@hewel/zgui-services";\n' +
    validEntry.replace(
      "return renderApp(() => <App />, root);",
      'const request = readTextAsset("assets/message.txt"); request.cancel(); return renderApp(() => <App />, root);',
    );
  await writeFile(path.join(dir, "src/main.tsx"), source);
  await mkdir(path.join(dir, "assets"));
  await writeFile(path.join(dir, "assets/message.txt"), "Native text asset\n");
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  assert.deepEqual(manifest.assets, ["assets/message.txt"]);
  assert.equal(await readFile(path.join(dist, manifest.assets[0]), "utf8"), "Native text asset\n");
  const info = await readJson(path.join(dist, "build-info.json"));
  assert.equal(
    info.graph.modules.filter(i => /\/solid-js\/dist\/(?:solid|dev)\.js$/.test(i)).length,
    1,
  );
  const code = await readFile(path.join(dist, manifest.entry), "utf8");
  assert.match(code, /globalThis\.__zguiServices/);
  assert.match(code, /\.readTextAsset\(/);
  validateModule(code, { bundled: true, entry: true });
  assert.equal(globalThis.__zguiServices, undefined);
  const mod = await import(pathToFileURL(path.join(await realpath(dist), manifest.entry)));
  assert.equal(typeof mod.mount, "function");
});

test("type errors, bad imports, asset symlinks, and failed publication preserve the last complete generation", async t => {
  const dir = await fixture(t);
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const target = await readlink(dist);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `${validEntry}\nconst wrong: number = "not a number";\n`,
  );
  await assert.rejects(buildApplication("fixture", { appDirectory: dir }), /not assignable/);
  assert.equal(await readlink(dist), target);

  for (const spec of [
    "solid-js/web",
    "solid-js/web/dist/server.js",
    "solid-js/dist/server.js",
    "node:fs",
    "fs",
    "./app.css",
  ]) {
    await writeFile(
      path.join(dir, "src/main.tsx"),
      `import ${JSON.stringify(spec)};\n${validEntry}`,
    );
    await assert.rejects(
      bundle(path.join(dir, "src/main.tsx")),
      /Incompatible runtime import|Runtime resource imports/,
    );
  }
  await assert.rejects(
    publishGeneration(
      dir,
      new Map([
        ["app.mjs", Buffer.from("partial")],
        ["../escaped", Buffer.from("bad")],
      ]),
    ),
    /Non-canonical resource/,
  );
  assert.equal(await readlink(dist), target);
  assert.equal((await readJson(path.join(dist, "manifest.json"))).buildId, manifest.buildId);
  assert.ok(
    (await readdir(path.join(dir, ".zgui-generations"))).every(n => !n.startsWith(".building-")),
  );

  const symDir = await fixture(t);
  await mkdir(path.join(symDir, "assets"));
  await symlink("../src/main.tsx", path.join(symDir, "assets/link"));
  await assert.rejects(buildApplication("fixture", { appDirectory: symDir }), /regular files/);
  await assert.rejects(readlink(path.join(symDir, "dist")), { code: "ENOENT" });
});

test("app-local dependencies resolve browser/production exports without external imports", async t => {
  const dir = await fixture(t);
  const dep = path.join(dir, "node_modules/native-fixture");
  await mkdir(dep, { recursive: true });
  await writeFile(
    path.join(dep, "package.json"),
    JSON.stringify({
      name: "native-fixture",
      type: "module",
      exports: {
        browser: { production: "./native.js", default: "./wrong.js" },
        default: "./wrong.js",
      },
    }),
  );
  await writeFile(
    path.join(dep, "native.js"),
    'export const message = "browser-production-branch";',
  );
  await writeFile(path.join(dep, "wrong.js"), 'throw new Error("wrong-resolution-branch");');
  const source = path.join(dir, "src/main.tsx");
  await writeFile(
    source,
    `import { message } from "native-fixture";\n${validEntry.replace("Count:", "{message}")}`,
  );
  const result = await bundle(source, { appDirectory: dir });
  assert.match(result.files.get("app.mjs").toString(), /browser-production-branch/);
  assert.deepEqual(
    [
      result.graph.modules.includes(path.join(dep, "native.js")),
      result.graph.modules.includes(path.join(dep, "wrong.js")),
      result.graph.chunks[0].imports,
    ],
    [true, false, []],
  );
});

test("watch rebuild queue coalesces bursts and serializes edits arriving during a build", async () => {
  const [firstStarted, releaseFirst, secondFinished] = [
    Promise.withResolvers(),
    Promise.withResolvers(),
    Promise.withResolvers(),
  ];
  let calls = 0;
  let active = 0;
  const queue = rebuildQueue(
    async () => {
      assert.equal(++active, 1);
      calls++;
      if (calls === 1) {
        firstStarted.resolve();
        await releaseFirst.promise;
      }
      active--;
      return calls;
    },
    {
      delay: 0,
      onSuccess: r => {
        if (r === 2) secondFinished.resolve();
      },
    },
  );
  try {
    queue.request();
    queue.request();
    queue.request();
    await firstStarted.promise;
    queue.request();
    queue.request();
    releaseFirst.resolve();
    await secondFinished.promise;
    assert.equal(calls, 2);
  } finally {
    await queue.close();
  }
});

test(
  "development watcher retains good generation on errors, ignores native status files, and publishes recovery",
  { timeout: 30000 },
  async t => {
    const dir = await fixture(t);
    const statusPath = path.join(dir, ".zgui-build-status.json");
    const readStatus = () => {
      const bytes = readFileSync(statusPath);
      assert.ok(bytes.length <= 16 * 1024);
      return JSON.parse(bytes);
    };
    const [initial, failed, recovered] = [
      Promise.withResolvers(),
      Promise.withResolvers(),
      Promise.withResolvers(),
    ];
    let firstBuildId;
    let successes = 0;
    const watcher = watchApplication("fixture", {
      appDirectory: dir,
      onSuccess(result) {
        successes += 1;
        if (!firstBuildId) {
          firstBuildId = result.manifest.buildId;
          initial.resolve({ result, status: readStatus() });
        } else if (result.manifest.buildId !== firstBuildId)
          recovered.resolve({ result, status: readStatus() });
      },
      onError: error => failed.resolve({ error, status: readStatus() }),
    });
    try {
      const {
        result: { dist },
        status: published,
      } = await initial.promise;
      const [target, previousDirectory] = [await readlink(dist), await realpath(dist)];
      assert.match(
        published.attemptId,
        /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
      );
      assert.deepEqual(published, {
        schemaVersion: 1,
        attemptId: published.attemptId,
        app: "fixture",
        status: "published",
        previousDirectory: null,
        publicationDirectory: previousDirectory,
        buildId: firstBuildId,
        error: null,
      });

      // Native acceptance status files must not trigger another publication.
      await writeFile(path.join(dir, ".zgui-native-status.json"), "{}\n");
      await writeFile(path.join(dir, ".zgui-native-status.json.123.tmp"), "{}\n");
      await Bun.sleep(250);
      assert.equal(successes, 1);

      const invalidDecls = Array.from(
        { length: 64 },
        (_, i) => `const invalid${i}: number = "bad";`,
      ).join("\n");
      await writeFile(path.join(dir, "src/main.tsx"), `${validEntry}\n${invalidDecls}\n`);
      const { error, status: failure } = await failed.promise;
      assert.match(error.message, /not assignable/);
      assert.ok(error.message.length > 2048);
      assert.notEqual(failure.attemptId, published.attemptId);
      assert.deepEqual(failure, {
        schemaVersion: 1,
        attemptId: failure.attemptId,
        app: "fixture",
        status: "failed",
        previousDirectory,
        publicationDirectory: null,
        buildId: null,
        error: { code: "E_BUILD", message: error.message.slice(0, 2048) },
      });
      assert.equal(await readlink(dist), target);

      await writeFile(path.join(dir, "src/main.tsx"), validEntry.replace("Count:", "Total:"));
      const { result, status: recovery } = await recovered.promise;
      assert.notEqual(result.manifest.buildId, firstBuildId);
      assert.notEqual(await readlink(dist), target);
      assert.deepEqual(recovery, {
        schemaVersion: 1,
        attemptId: recovery.attemptId,
        app: "fixture",
        status: "published",
        previousDirectory,
        publicationDirectory: await realpath(dist),
        buildId: result.manifest.buildId,
        error: null,
      });
      assert.deepEqual(
        (await readdir(dir)).filter(n => n.startsWith(".zgui-build-status.json.")),
        [],
      );
    } finally {
      await watcher.close();
    }
  },
);

test(
  "persistent compiler caches real Solid JSX transforms, bypasses plain TS, prunes modules, and recovers after syntax errors",
  { timeout: 30000 },
  async t => {
    const dir = await fixture(t);
    const [source, jsxDep, tsDep] = ["src/main.tsx", "src/badge.tsx", "src/message.ts"].map(p =>
      path.join(dir, p),
    );
    const mainSource = suffix =>
      `import { Badge } from "./badge";\nimport { message } from "./message";\n${validEntry.replace("<text>Count: {count()}</text>", `<box><Badge /><text>{message}${suffix}</text></box>`)}`;
    await writeFile(jsxDep, "export function Badge() { return <text>badge-one</text>; }\n");
    await writeFile(tsDep, 'export const message: string = "incremental-one";\n');
    await writeFile(source, mainSource("first"));
    const { transform: solidTransform } = require("@solidjs/compiler");
    let [jsxTransforms, tsTransforms] = [0, 0];
    const q = makeTake();
    const start = () =>
      watchBundle(source, {
        root: workspaceRoot,
        appDirectory: dir,
        temporaryDirectory: path.join(dir, "compiler-output"),
        buildDelay: 20,
        jsxTransform(code, options) {
          if (options.filename === jsxDep) jsxTransforms++;
          if (options.filename === tsDep) tsTransforms++;
          return solidTransform(code, options);
        },
        onCompile: result => q.resolve({ result }),
        onError: error => q.resolve({ error }),
      });
    let compiler = start();
    try {
      assert.ok((await q.take()).result);
      assert.deepEqual([jsxTransforms, tsTransforms], [1, 0]);
      await writeFile(source, mainSource("second"));
      assert.match((await q.take()).result.files.get("app.mjs").toString(), /second/);
      assert.equal(jsxTransforms, 1);
      await writeFile(tsDep, 'export const message: string = "incremental-two";\n');
      assert.match((await q.take()).result.files.get("app.mjs").toString(), /incremental-two/);
      assert.equal(tsTransforms, 0);
      await writeFile(jsxDep, "export function Badge() { return <text>badge-two</text>; }\n");
      assert.match((await q.take()).result.files.get("app.mjs").toString(), /badge-two/);
      assert.equal(jsxTransforms, 2);
      await writeFile(source, "export const broken = ;");
      assert.ok((await q.take()).error);
      await writeFile(source, mainSource("recovered"));
      assert.match((await q.take()).result.files.get("app.mjs").toString(), /recovered/);
      const beforePruning = jsxTransforms;
      await writeFile(source, validEntry.replace("Count:", "detached"));
      assert.ok(!(await q.take()).result.graph.modules.includes(jsxDep));
      await writeFile(source, mainSource("reattached"));
      assert.match((await q.take()).result.files.get("app.mjs").toString(), /reattached/);
      assert.equal(jsxTransforms, beforePruning + 1);
      await compiler.close();
      const beforeRestart = jsxTransforms;
      compiler = start();
      assert.ok((await q.take()).result);
      assert.equal(jsxTransforms, beforeRestart + 1);
    } finally {
      await compiler.close();
    }
  },
);

test("watchApplication orchestrates deterministic status transitions and errors through its adapter seam", async t => {
  const dir = await fixture(t);
  const [statuses, successes, errors] = [[], [], []];
  let handlers;
  let rejectTypecheck = false;
  let publishCount = 0;
  const driverReady = Promise.withResolvers();
  const fakePublish = async (app, result, { appDirectory }) => {
    publishCount += 1;
    return {
      dist: await publishGeneration(appDirectory, result.files),
      manifest: { buildId: `sha256:${String(publishCount).padStart(64, "0")}`, app },
    };
  };
  const watcher = watchApplication(
    "fixture",
    { appDirectory: dir, onSuccess: v => successes.push(v), onError: e => errors.push(e) },
    {
      watchBundle: (_e, opts) => (
        (handlers = opts),
        driverReady.resolve(),
        { close: async () => {} }
      ),
      typecheck: async () => {
        if (rejectTypecheck) throw new Error("synthetic TS2322 type failure");
      },
      publish: fakePublish,
      publishStatus: async (appDir, v) => (statuses.push(v), publishBuildStatus(appDir, v)),
    },
  );
  const runCycle = async res => {
    try {
      await handlers.onAttempt();
      await handlers.onCompile(res);
    } catch (e) {
      await handlers.onError(e);
    }
  };
  try {
    await driverReady.promise;
    const compiled = {
      files: new Map([["app.mjs", Buffer.from("export const hostApiVersion = 1;")]]),
      graph: { modules: [path.join(dir, "src/main.tsx")], chunks: [] },
    };
    await runCycle(compiled);
    const firstDist = await realpath(path.join(dir, "dist"));
    assert.equal(successes.length, 1);
    assert.deepEqual(
      statuses.map(e => [e.status, e.previousDirectory]),
      [
        ["building", null],
        ["published", null],
      ],
    );

    rejectTypecheck = true;
    await runCycle(compiled);
    assert.deepEqual(
      [
        successes.length,
        publishCount,
        errors.at(-1)?.message,
        await realpath(path.join(dir, "dist")),
      ],
      [1, 1, "synthetic TS2322 type failure", firstDist],
    );
    assert.deepEqual(
      statuses.slice(2).map(e => [e.status, e.previousDirectory]),
      [
        ["building", firstDist],
        ["failed", firstDist],
      ],
    );

    rejectTypecheck = false;
    await runCycle({
      ...compiled,
      files: new Map([["app.mjs", Buffer.from("export const hostApiVersion = 1; // v2")]]),
    });
    assert.notEqual(await realpath(path.join(dir, "dist")), firstDist);
    assert.deepEqual(
      [successes.length, statuses.at(-1).status, statuses.at(-1).previousDirectory],
      [2, "published", firstDist],
    );

    await rm(path.join(dir, ".zgui-build-status.json"), { force: true });
    await mkdir(path.join(dir, ".zgui-build-status.json"));
    await runCycle(compiled);
    assert.deepEqual([successes.length, errors.at(-1)?.syscall], [2, "rename"]);
  } finally {
    await watcher.close();
  }
});

test(
  "development watcher publishes added resources and external dependency changes",
  { timeout: 30000 },
  async t => {
    const dir = await fixture(t);
    const external = await mkdtemp(path.join(workspaceRoot, "tests/build/.dependency-"));
    t.after(() => rm(external, { recursive: true, force: true }));
    const dep = path.join(external, "message.ts");
    await writeFile(dep, 'export const message = "external-one";');
    const spec = path.relative(path.join(dir, "src"), dep).replace(/\.ts$/, "");
    await writeFile(
      path.join(dir, "src/main.tsx"),
      `import { message } from ${JSON.stringify(spec)};\n${validEntry.replace("Count:", "{message}")}`,
    );
    const q = makeTake();
    const watcher = watchApplication("fixture", {
      appDirectory: dir,
      onSuccess: q.resolve,
      onError: q.reject,
    });
    try {
      assert.match(
        await readFile(path.join((await q.take()).dist, "app.mjs"), "utf8"),
        /external-one/,
      );
      await writeFile(dep, 'export const message = "external-two";');
      assert.match(
        await readFile(path.join((await q.take()).dist, "app.mjs"), "utf8"),
        /external-two/,
      );
      await mkdir(path.join(dir, "assets"));
      await writeFile(path.join(dir, "assets/new.txt"), "new resource");
      let res;
      do res = await q.take();
      while (!res.manifest.assets.includes("assets/new.txt"));
      assert.equal(await readFile(path.join(res.dist, "assets/new.txt"), "utf8"), "new resource");
      await writeFile(path.join(dir, "src/app.css"), "text { color: red; }");
      let styled;
      do styled = await q.take();
      while (!(await readFile(path.join(styled.dist, "app.css"), "utf8")).includes("red"));
      assert.deepEqual(styled.manifest.styles, ["app.css"]);
      assert.match(
        await readFile(path.join(styled.dist, "app.css"), "utf8"),
        /text\s*\{\s*color:\s*red;?\s*\}/,
      );
    } finally {
      await watcher.close();
    }
    await watcher.close();
  },
);

test("async development typechecking preserves diagnostics and reaps cancellation", async t => {
  const dir = await fixture(t);
  const config = path.join(dir, "tsconfig.json");
  await typecheckProjectAsync(config);
  await writeFile(path.join(dir, "src/main.tsx"), `${validEntry}\nconst wrong: number = "bad";`);
  await assert.rejects(typecheckProjectAsync(config), /not assignable/);
  const controller = new AbortController();
  const checking = typecheckProjectAsync(config, { signal: controller.signal });
  controller.abort();
  await assert.rejects(checking, { name: "AbortError" });
});

test("hostEntry: false keeps component styles inline while packaged builds tree-shake unused styles", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    'import { renderApp, type NativeNode } from "@hewel/zgui";\nimport { Button, ThemeProvider } from "@hewel/zgui/components";\nexport const hostApiVersion = 1;\nexport const mount = (root: NativeNode) => renderApp(() => <ThemeProvider><Button>Save</Button></ThemeProvider>, root);\n',
  );
  const published = await buildApplication("hoisted-components", { appDirectory: dir });
  const componentsCss = await readFile(path.join(published.dist, "components.css"), "utf8");
  assert.match(componentsCss, /--zui-button-ring/);
  assert.doesNotMatch(componentsCss, /\.zui-calendar/);

  const nonHost = await bundle(path.join(dir, "src/main.tsx"), {
    appDirectory: dir,
    hostEntry: false,
  });
  assert.equal(nonHost.files.has("components.css"), false);
  assert.match(nonHost.files.get("app.mjs").toString(), /--zui-button-ring:/);
});

test("UI and worker validation reject dynamic code but allow Function reflection and local bindings", () => {
  for (const options of [
    { filename: "app.ts" },
    { bundled: true },
    { bundled: true, worker: true },
  ]) {
    for (const code of [
      'eval("1+1")',
      "const run = eval;",
      '(0, eval)("1+1")',
      'new Function("return 1")',
      'Function("return 1")',
    ]) {
      assert.throws(
        () => validateModule(code, options),
        /dynamic code generation is disabled in zgui-js/i,
        code,
      );
    }
    validateModule(
      `const fn = () => 1;
       void (fn instanceof Function);
       void Function.prototype.bind;
       function local(Function) { return Function(); }`,
      options,
    );
  }
  assert.throws(
    () => validateModule('new (Function as any)("return 1")', { filename: "app.ts" }),
    /Function constructor/,
  );
  assert.throws(
    () => validateModule("export const root = Function('return this')();", { filename: "app.ts" }),
    /Function constructor/,
  );
});

test("node_modules dependency lowering folds Function('return this')() to globalThis while rejecting other Function calls", async () => {
  const { validateAndLowerDependencyModule } = await import("../../packages/build/src/validate.ts");
  const lowered = validateAndLowerDependencyModule(
    "const freeGlobal = false;\nvar root = freeGlobal || Function('return this')();\nexport const other = new Function(' return this; ')();\nexport { root };\n",
    "/repo/node_modules/legacy-pkg/index.js",
  );
  assert.ok(lowered);
  assert.equal(
    lowered.code,
    "const freeGlobal = false;\nvar root = freeGlobal || globalThis;\nexport const other = globalThis;\nexport { root };\n",
  );
  validateModule(lowered.code, { filename: "chunk.mjs", bundled: true });
  assert.throws(
    () =>
      validateAndLowerDependencyModule(
        "export const bad = Function('return 1')();",
        "/repo/node_modules/legacy-pkg/index.js",
      ),
    /Function constructor/,
  );
  const shadowed = validateAndLowerDependencyModule(
    "function wrap(Function) { return Function('return this')(); }\nexport { wrap };",
    "/repo/node_modules/legacy-pkg/index.js",
  );
  assert.equal(shadowed, null);
});

test("Stage 1 TS-aware validation, Stage 2 scope/typeof narrowing, and UI/worker global allowlists enforce sound boundaries", () => {
  validateModule(
    'import type { Stats } from "node:fs";\nexport type { Stats } from "node:fs";\nexport type * from "node:path";\nexport const x: Stats | null = null;\n',
    { filename: "src/types.ts" },
  );
  assert.throws(
    () =>
      validateModule(
        'import { type Stats } from "node:fs";\nexport const x: Stats | null = null;\n',
        { filename: "src/bad.ts" },
      ),
    /Incompatible runtime import: node:fs/,
  );

  validateModule(
    `${entry}
    export function load(require) { return require("ok"); }
    function probe() {
      const a = typeof unknownOpt !== "undefined" ? unknownOpt.value : 0;
      const b = typeof unknownOpt === "undefined" || unknownOpt.ok;
      if (typeof unknownOpt !== "undefined") void unknownOpt;
      const c = typeof process === "object" && process !== null && "hrtime" in process && process.hrtime();
      const d = "function" === typeof customHook && customHook();
      const e = typeof envStr === "string" ? envStr.length : 0;
      const f = typeof envNum === "number" && envNum > 0;
      const g = typeof envBool === "boolean" && envBool;
      const h = typeof envSym === "symbol" && String(envSym);
      const i = typeof envBig === "bigint" && envBig;
      const j = (typeof envEither === "object" || typeof envEither === "function") && envEither;
      const k = !(typeof envNeg === "undefined") && envNeg.ok;
      let l = null; if (typeof process === "object" && process !== null) l = process.version;
      let m = null; if (typeof maybeHost === "undefined") m = 0; else m = maybeHost.id;
      const id = setInterval(() => {}, 10); clearInterval(id);
      return [a, b, c, d, e, f, g, h, i, j, k, l, m, hoisted(), new DOMException("x", "AbortError"), new CustomEvent("ping", { detail: 1 }), new EventTarget(), AbortSignal.any([new AbortController().signal]), crypto.randomUUID(), performance.now()];
    }
    function hoisted() { const document = { shadowed: true }; try { return document.shadowed; } catch (caught) { return caught; } }
    void probe;`,
    { bundled: true, entry: true },
  );
  validateModule(
    'export function onMessage() { postMessage([new DOMException("x", "NotSupportedError").name, new CustomEvent("ping", { detail: 1 }).type, Boolean(new EventTarget()), AbortSignal.any([new AbortController().signal]).aborted, crypto.randomUUID()]); }',
    { bundled: true, worker: true },
  );
  assert.throws(
    () =>
      validateModule(`${entry}\nexport function load() { return require("fs"); }`, {
        filename: "src/req.ts",
      }),
    /Runtime require is unsupported/,
  );

  for (const [label, snippet, expectedGlobal] of [
    ["destructuring default", "const { x = forbiddenGlobal } = {}; void x;", "forbiddenGlobal"],
    ["undeclared assignment", "leakedGlobal = 1;", "leakedGlobal"],
    ["disjunction after typeof", 'void (typeof x === "object" || x.bad());', "x"],
    ["alternate after typeof", 'if (typeof x === "object") {} else { void x; }', "x"],
    ["sibling undeclared", 'void (typeof x === "object" && y.bad());', "y"],
    ["nested function boundary", 'if (typeof x === "object") { (() => x.bad())(); }', "x"],
    ["inequality against object", 'if (typeof x !== "object") { void x; }', "x"],
    ["guarded assignment", 'if (typeof x === "object") x = 1;', "x"],
    ["guarded update ++", 'if (typeof x === "number") x++;', "x"],
    ["guarded destructuring write", 'if (typeof x === "object") ({ a: x } = {});', "x"],
    ["guarded for-of target", 'if (typeof x === "object") { for (x of []) {} }', "x"],
    ["assignment inside typeof", "void typeof (x = 1);", "x"],
    ["disjunction with unknown branch", 'if (typeof x === "object" || flag) { void x; }', "x"],
  ]) {
    assert.throws(
      () =>
        validateModule(`${entry}\nconst flag = true;\n${snippet}`, { bundled: true, entry: true }),
      new RegExp(`Unsupported runtime global: ${expectedGlobal}`),
      label,
    );
  }
  for (const forbidden of [
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    "performance",
    "requestAnimationFrame",
    "cancelAnimationFrame",
  ]) {
    assert.throws(
      () =>
        validateModule(`export function onMessage() { void ${forbidden}; }`, {
          bundled: true,
          worker: true,
        }),
      new RegExp(`Unsupported runtime global: ${forbidden}`),
      forbidden,
    );
  }
});

test("compute workers allow @hewel/zgui/canvas-buffer and still reject sibling SDK and services imports", async t => {
  const dir = await fixture(t);
  await writeFile(path.join(dir, "src/main.tsx"), validEntry);
  await writeFile(
    path.join(dir, "src/worker.ts"),
    [
      'import { createCanvasBuffer } from "@hewel/zgui/canvas-buffer";',
      "declare function postMessage(message: unknown): void;",
      "export function buildRectBytes(w: number, h: number): Uint8Array {",
      "  const buf = createCanvasBuffer();",
      "  buf.rect(4, 6, w, h, { fill: [0.2, 0.5, 0.9, 1] });",
      "  return buf.finish();",
      "}",
      "export function onMessage(msg: { w: number; h: number }) {",
      "  postMessage(buildRectBytes(msg.w, msg.h));",
      "}",
    ].join("\n"),
  );
  await writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({ zgui: { workers: { canvas: "src/worker.ts" } } }),
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const workerMod = await import(pathToFileURL(path.join(dist, manifest.workers[0].path)));
  const bytes = workerMod.buildRectBytes(120, 48);
  assert.ok(bytes instanceof Uint8Array && bytes.byteLength > 8);
  assert.deepEqual(Array.from(bytes.subarray(0, 4)), [0x5a, 0x43, 0x56, 0x31]);

  for (const forbidden of ["@hewel/zgui", "@hewel/zgui/components", "@hewel/zgui-services"]) {
    await writeFile(
      path.join(dir, "src/worker.ts"),
      `import * as x from "${forbidden}";\nexport function onMessage() { void x; }\n`,
    );
    await assert.rejects(
      () => buildApplication("fixture", { appDirectory: dir }),
      /Compute worker cannot import UI, Solid, or host service module/,
      forbidden,
    );
  }
});

test("Rolldown onlyRemoveTypeImports erases import type while preserving non-type side-effect imports", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/erased.ts"),
    "export interface ErasedType { id: string }\n(globalThis as Record<string, unknown>).__zguiErasedRan = true;\n",
  );
  await writeFile(
    path.join(dir, "src/retained.ts"),
    'export class RetainedType { id = "ok"; }\n(globalThis as Record<string, unknown>).__zguiRetainedRan = true;\n',
  );
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import type { ErasedType } from "./erased";\nimport { RetainedType } from "./retained";\nimport { renderApp, type NativeNode } from "@hewel/zgui";\nexport const hostApiVersion = 1;\nconst a: ErasedType | null = null;\nconst b: RetainedType | null = null;\nexport const mount = (root: NativeNode) => renderApp(() => <text>{String(a)}{String(b)}</text>, root);\n`,
  );
  const { dist } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, "app.mjs"), "utf8");
  assert.doesNotMatch(code, /__zguiErasedRan/);
  assert.match(code, /__zguiRetainedRan/);
  const [prevE, prevR] = [globalThis.__zguiErasedRan, globalThis.__zguiRetainedRan];
  delete globalThis.__zguiErasedRan;
  delete globalThis.__zguiRetainedRan;
  try {
    await import(pathToFileURL(path.join(await realpath(dist), "app.mjs")));
    assert.deepEqual([globalThis.__zguiErasedRan, globalThis.__zguiRetainedRan], [undefined, true]);
  } finally {
    if (prevE === undefined) delete globalThis.__zguiErasedRan;
    else globalThis.__zguiErasedRan = prevE;
    if (prevR === undefined) delete globalThis.__zguiRetainedRan;
    else globalThis.__zguiRetainedRan = prevR;
  }
});

test("compiled JSX getters preserve authored TSX source-map line/column and universal TS/JSX parity", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { For, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
function List<T>(props: { items: T[] }) {
  return <For<T> each={props.items}>{item => <text>{item as string}</text>}</For>;
}
function App() {
  const [items] = createSignal<string[]>(["alpha"]);
  const explode = () => {
    throw new Error("jsx-getter-boom");
  };
  return <box><List items={items()} /><text>{items().length > 99 ? explode() : "ok"}</text></box>;
}
export const mount = (root: NativeNode) => renderApp(() => <App />, root);
`,
  );
  const { dist } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, "app.mjs"), "utf8");
  const original = originalPositionFor(
    new TraceMap(await readJson(path.join(dist, "app.mjs.map"))),
    positionOf(code, 'throw new Error("jsx-getter-boom")'),
  );
  assert.ok(original.source.endsWith("src/main.tsx"));
  assert.deepEqual([original.line, original.column], [10, 4]);
});

test("dev watchApplication publishes before slow async tsrs completes, cancels superseded runs, and honors strictTypecheck", async t => {
  const dir = await fixture(t);
  const [statuses, successes, typechecks, tcCalls] = [[], [], [], []];
  let handlers;
  let publishCount = 0;
  const driverReady = Promise.withResolvers();
  const fakePublish = async (app, result, { appDirectory }) => {
    publishCount += 1;
    return {
      dist: await publishGeneration(appDirectory, result.files),
      manifest: { buildId: `sha256:${String(publishCount).padStart(64, "0")}`, app },
    };
  };
  const compiled = {
    files: new Map([["app.mjs", Buffer.from("export const hostApiVersion = 1;")]]),
    graph: { modules: [path.join(dir, "src/main.tsx")], chunks: [] },
  };

  const watcher = watchApplication(
    "fixture",
    {
      appDirectory: dir,
      development: true,
      onSuccess: v => successes.push(v),
      onError: e => {
        throw e;
      },
      onTypecheck: e => typechecks.push(e),
    },
    {
      watchBundle: (_e, opts) => (
        (handlers = opts),
        driverReady.resolve(),
        { close: async () => {} }
      ),
      typecheck: (_cfg, { signal }) => {
        const gate = Promise.withResolvers();
        const rec = { gate, aborted: false };
        signal?.addEventListener(
          "abort",
          () => (
            (rec.aborted = true),
            gate.reject(Object.assign(new Error("aborted"), { name: "AbortError" }))
          ),
        );
        tcCalls.push(rec);
        return gate.promise;
      },
      publish: fakePublish,
      publishStatus: async (appDir, v) => (statuses.push(v), publishBuildStatus(appDir, v)),
    },
  );
  try {
    await driverReady.promise;
    await handlers.onAttempt();
    await handlers.onCompile(compiled);
    assert.deepEqual(
      [successes.length, tcCalls.length, statuses.at(-1).typecheck],
      [1, 1, { status: "running", diagnostics: null }],
    );

    await handlers.onAttempt();
    assert.equal(tcCalls[0].aborted, true);
    await handlers.onCompile(compiled);
    assert.deepEqual([successes.length, tcCalls.length], [2, 2]);

    tcCalls[1].gate.reject(new Error("src/main.tsx(5,3): error TS2322: bad type"));
    await Bun.sleep(20);
    assert.deepEqual(
      [
        typechecks.length,
        typechecks[0].status,
        statuses.at(-1).status,
        statuses.at(-1).typecheck.status,
      ],
      [1, "failed", "published", "failed"],
    );
    assert.match(typechecks[0].diagnostics, /TS2322/);

    await handlers.onAttempt();
    await handlers.onCompile(compiled);
    tcCalls[2].gate.resolve();
    await Bun.sleep(20);
    assert.deepEqual(
      [typechecks.at(-1).status, statuses.at(-1).typecheck],
      ["passed", { status: "passed", diagnostics: null }],
    );
  } finally {
    await watcher.close();
  }

  let [strictPublished, strictErrors] = [0, 0];
  let strictHandlers;
  const strictReady = Promise.withResolvers();
  const strictWatcher = watchApplication(
    "fixture",
    {
      appDirectory: dir,
      development: true,
      strictTypecheck: true,
      onSuccess: () => {
        strictPublished += 1;
      },
      onError: () => {
        strictErrors += 1;
      },
    },
    {
      watchBundle: (_e, opts) => (
        (strictHandlers = opts),
        strictReady.resolve(),
        { close: async () => {} }
      ),
      typecheck: async () => {
        throw new Error("strict TS2322");
      },
      publish: fakePublish,
      publishStatus: async () => {},
    },
  );
  try {
    await strictReady.promise;
    await strictHandlers.onAttempt();
    await assert.rejects(strictHandlers.onCompile(compiled), /strict TS2322/);
    assert.deepEqual([strictPublished, strictErrors], [0, 0]);
  } finally {
    await strictWatcher.close();
  }
});

test("dev builds inject checkout-root-independent data-zgui-source while release builds strip it completely", async t => {
  const [dirA, dirB] = [await fixture(t), await fixture(t)];
  const [devA, devB] = await Promise.all([
    buildApplication("fixture", { appDirectory: dirA, development: true }),
    buildApplication("fixture", { appDirectory: dirB, development: true }),
  ]);
  const [devCodeA, devCodeB] = await Promise.all([
    readFile(path.join(devA.dist, devA.manifest.entry), "utf8"),
    readFile(path.join(devB.dist, devB.manifest.entry), "utf8"),
  ]);
  const relA = await buildApplication("fixture", { appDirectory: dirA, development: false });
  const relCodeA = await readFile(path.join(relA.dist, relA.manifest.entry), "utf8");
  assert.match(devCodeA, /data-zgui-source/);
  assert.match(devCodeA, /app\/src\/main\.tsx:\d+:\d+/);
  assert.equal(devCodeA, devCodeB);
  assert.equal(relCodeA.includes("data-zgui-source"), false);
});

test("static template lowering fuses static subtrees, preserves authored source maps, and lowers function bodies", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export const Header = () => (
  <row class="header">
    <box class="brand">
      <text class="title">App</text>
      <text class="badge">v1</text>
    </box>
    <text class="status">Ready</text>
  </row>
);
export function Row(p: { id: number; dynClass: string; onRemove: () => void }) {
  const onClick = () => p.onRemove();
  return (
    <row class="r">
      <text class="id">{p.id}</text>
      <control class="rm" onClick={onClick}>
        <text class="icon">x</text>
      </control>
      <text class={p.dynClass}>static-leaf</text>
    </row>
  );
}
export function failHere(): never {
  throw new Error("post-template-remap-check");
}
export function mount(root: NativeNode) {
  return renderApp(
    () => (
      <box>
        <Header />
        <Row id={7} dynClass="dynamic-cls" onRemove={() => {}} />
      </box>
    ),
    root,
  );
}
`,
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, manifest.entry), "utf8");
  assert.match(code, /instantiateTemplate\(/);
  assert.match(code, /"Ready"/);
  assert.match(code, /"static-leaf"/);
  // Row fuses the whole row skeleton (including control.rm + text.icon + "x" + text + "static-leaf")
  // into a single template descriptor and emits in-place setProp calls for onClick and reactive class.
  const rowStart = code.indexOf("function Row(");
  const rowEnd = code.indexOf("function failHere(");
  const rowBody = code.slice(rowStart, rowEnd);
  assert.equal((rowBody.match(/instantiateTemplate\(/g) ?? []).length, 1);
  assert.equal((rowBody.match(/createElement\(/g) ?? []).length, 0);
  assert.match(rowBody, /setProp\([^,]+,\s*"onClick",\s*onClick\)/);
  assert.match(rowBody, /setProp\([^,]+,\s*"class",\s*_v\$/);
  const original = originalPositionFor(
    new TraceMap(await readJson(path.join(dist, "app.mjs.map"))),
    positionOf(code, 'throw new Error("post-template-remap-check")'),
  );
  assert.ok(original.source.endsWith("src/main.tsx"));
  assert.deepEqual([original.line, original.column], [26, 2]);
});

test("publishGeneration prunes stale UUID generations while preserving active, predecessor, in-flight staging, and rollback safety", async t => {
  const dir = await fixture(t);
  const generationsDir = path.join(dir, ".zgui-generations");
  const makeFiles = tag => new Map([["app.mjs", Buffer.from(`export const tag = "${tag}";\n`)]]);

  // Pre-create an in-flight staging directory, a non-UUID helper file, and a UUID-named symlink
  // (must never be pruned even though its basename looks like a UUID).
  await mkdir(path.join(generationsDir, ".building-concurrent-in-flight"), { recursive: true });
  await writeFile(path.join(generationsDir, ".building-concurrent-in-flight/partial.mjs"), "wip");
  await writeFile(path.join(generationsDir, "keep-me.txt"), "sentinel");
  const uuidSymlink = "00000000-0000-0000-0000-000000000001";
  await symlink("keep-me.txt", path.join(generationsDir, uuidSymlink));

  const publishedTargets = [];
  for (let i = 1; i <= 6; i++) {
    const dist = await publishGeneration(dir, makeFiles(`gen-${i}`));
    publishedTargets.push(path.basename(await realpath(dist)));
    // Nudge ordering slightly across fast back-to-back writes on coarse filesystems.
    await new Promise(resolve => setTimeout(resolve, 2));
  }

  const remaining = await readdir(generationsDir);
  assert.ok(
    remaining.includes(".building-concurrent-in-flight"),
    "in-flight .building-* staging directories must never be pruned",
  );
  assert.ok(remaining.includes("keep-me.txt"), "non-UUID entries must never be pruned");
  assert.ok(
    remaining.includes(uuidSymlink),
    "symlinks inside .zgui-generations must never be pruned",
  );

  const uuidDirs = remaining.filter(
    name =>
      name !== uuidSymlink &&
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(name),
  );
  assert.equal(
    uuidDirs.length,
    DEFAULT_RETAIN_GENERATIONS,
    `expected ${DEFAULT_RETAIN_GENERATIONS} retained generations, got ${uuidDirs.join(", ")}`,
  );
  assert.deepEqual(
    new Set(uuidDirs),
    new Set(publishedTargets.slice(-DEFAULT_RETAIN_GENERATIONS)),
    "active generation and most recent predecessors must be kept while oldest generations are pruned",
  );
  assert.equal(path.basename(await realpath(path.join(dir, "dist"))), publishedTargets[5]);

  // A failed verification must roll back only its own unactivated generation and skip pruning.
  const beforeFailure = new Set(await readdir(generationsDir));
  await assert.rejects(
    publishGeneration(dir, makeFiles("gen-fail"), {
      retainGenerations: 1,
      async verify() {
        throw new Error("preflight rejected");
      },
    }),
    /preflight rejected/,
  );
  assert.deepEqual(
    new Set(await readdir(generationsDir)),
    beforeFailure,
    "failed publication must preserve all previously retained generations without pruning",
  );
  assert.equal(path.basename(await realpath(path.join(dir, "dist"))), publishedTargets[5]);

  // Explicit retainGenerations: 1 keeps only the newly active generation (plus non-UUID sentinels).
  const distSingle = await publishGeneration(dir, makeFiles("gen-single"), {
    retainGenerations: 1,
  });
  const activeSingle = path.basename(await realpath(distSingle));
  const afterSingle = (await readdir(generationsDir)).filter(
    name =>
      name !== uuidSymlink &&
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(name),
  );
  assert.deepEqual(afterSingle, [activeSingle]);
  assert.equal(
    await readFile(path.join(distSingle, "app.mjs"), "utf8"),
    'export const tag = "gen-single";\n',
  );

  // Concurrent swap safety: if dist was swapped to another generation before pruning finishes,
  // both the caller-pinned generation and the live dist target survive even under retainGenerations: 1.
  const distOther = await publishGeneration(dir, makeFiles("gen-other"), {
    retainGenerations: 2,
  });
  const activeOther = path.basename(await realpath(distOther));
  await pruneGenerations(dir, {
    retainGenerations: 1,
    keep: [path.join(generationsDir, activeSingle)],
  });
  const afterConcurrent = (await readdir(generationsDir)).filter(
    name =>
      name !== uuidSymlink &&
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(name),
  );
  assert.deepEqual(new Set(afterConcurrent), new Set([activeSingle, activeOther]));

  // Invalid retainGenerations values fail fast without mutating existing generations.
  for (const bad of [0, -2, 1.5, Number.NaN]) {
    await assert.rejects(
      publishGeneration(dir, makeFiles("gen-bad"), { retainGenerations: bad }),
      RangeError,
    );
  }
  assert.equal(path.basename(await realpath(path.join(dir, "dist"))), activeOther);
});

test("SDK sideEffects:false and PURE part() tree-shake unused UI component stylesheets and services", async t => {
  const dir = await mkdtemp(path.join(workspaceRoot, "tests/build/.fixture-treeshake-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await mkdir(path.join(dir, "src"), { recursive: true });
  await symlink(path.join(workspaceRoot, "node_modules"), path.join(dir, "node_modules"), "dir");
  await writeFile(
    path.join(dir, "package.json"),
    JSON.stringify({
      name: "treeshake-app",
      type: "module",
      zgui: { id: "test.treeshake" },
    }),
  );
  await writeFile(
    path.join(dir, "tsconfig.json"),
    JSON.stringify({
      extends: "@hewel/zgui/tsconfig.native.json",
      include: ["src/**/*.ts", "src/**/*.tsx"],
    }),
  );
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { renderApp, type NativeNode } from "@hewel/zgui";
import { Button, DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuItem, ThemeProvider } from "@hewel/zgui/components";
import { getInitialActivation } from "@hewel/zgui-services";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  const act = getInitialActivation();
  return renderApp(() => (
    <ThemeProvider scheme="light">
      <DropdownMenu>
        <DropdownMenuTrigger><Button>{act.args.join(",") || "Open"}</Button></DropdownMenuTrigger>
        <DropdownMenuContent><MenuItem>One</MenuItem></DropdownMenuContent>
      </DropdownMenu>
    </ThemeProvider>
  ), root);
}
`,
  );

  const { dist } = await buildApplication("treeshake-app", {
    appDirectory: dir,
  });
  const componentsCss = await readFile(path.join(dist, "components.css"), "utf8");
  const appMjs = await readFile(path.join(dist, "app.mjs"), "utf8");
  const appMap = await readJson(path.join(dist, "app.mjs.map"));

  assert.match(componentsCss, /--zui-button-ring/);
  assert.match(componentsCss, /\.zui-menu__item/);
  for (const unused of [
    ".zui-calendar",
    ".zui-command",
    ".zui-data-table",
    ".zui-tree",
    ".zui-menubar__item",
    ".zui-toast",
  ]) {
    assert.ok(!componentsCss.includes(unused), `unused ${unused} must be tree-shaken`);
  }
  assert.ok(
    Buffer.byteLength(componentsCss, "utf8") < 12 * 1024,
    `expected tree-shaken components.css < 12 KiB, got ${Buffer.byteLength(componentsCss, "utf8")} B`,
  );
  for (const unusedService of ["openSqlite", "connectWebSocket", "connectUnixSocket"]) {
    assert.ok(!appMjs.includes(unusedService), `unused ${unusedService} must be tree-shaken`);
  }
  const sources = appMap.sources ?? [];
  assert.ok(sources.length > 0, "expected non-empty app.mjs.map sources");
  assert.ok(
    sources.some(s => String(s).includes("components/button.")),
    "used button component must appear in app.mjs.map sources",
  );
  assert.ok(
    sources.every(s => !String(s).includes("calendar.") && !String(s).includes("sqlite.")),
    "unused calendar and sqlite modules must be absent from app.mjs.map sources",
  );
});

test("static template slot batching fuses single-child inserts and prop effects with root-only exposure", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
const STATUSES = [{ pillClass: "pill paid", label: "Paid" }] as const;
export function OrderRow(props: {
  readonly order: {
    readonly status: number;
    readonly numberText: string;
    readonly avatar: string;
    readonly initials: string;
    readonly customer: string;
    readonly progress: number;
    readonly amount: string;
  };
}) {
  const status = STATUSES[props.order.status]!;
  return (
    <row class="order">
      <row class="col col-order">{props.order.numberText}</row>
      <row class="col col-customer">
        <row class="avatar" style={{ backgroundColor: props.order.avatar }}>
          {props.order.initials}
        </row>
        <text class="customer">{props.order.customer}</text>
      </row>
      <row class="col col-status">
        <row class={status.pillClass}>{status.label}</row>
      </row>
      <row class="col col-progress">
        <box class="progress">
          <box class="progress__fill" style={{ width: \`\${props.order.progress}%\` }} />
        </box>
      </row>
      <row class="col col-amount">{props.order.amount}</row>
    </row>
  );
}
export function mount(root: NativeNode) {
  return renderApp(
    () => (
      <OrderRow
        order={{
          status: 0,
          numberText: "#1001",
          avatar: "#2563eb",
          initials: "AL",
          customer: "Ada Lovelace",
          progress: 80,
          amount: "$420.00",
        }}
      />
    ),
    root,
  );
}
`,
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, manifest.entry), "utf8");
  const start = code.indexOf("function OrderRow(");
  const end = code.indexOf("function mount(");
  const body = code.slice(start, end);
  assert.equal((body.match(/instantiateTemplate\(/g) ?? []).length, 1);
  assert.equal((body.match(/\binsert\(/g) ?? []).length, 0);
  assert.equal((body.match(/\beffect\(/g) ?? []).length, 0);
  assert.match(body, /isStaticObj\(/);
  assert.match(code, /"e":\s*\[0\]/);
  assert.match(code, /"s":\s*\[/);
});

test("static template slot batching preserves property precedence on deferredProp conflicts and mixed 3-arg inserts", async t => {
  const { lowerStaticTemplates } = await import("../../packages/build/src/static-templates.ts");

  // 1. Direct lowering check for style/__zguiStyle conflict group: deferred `__zguiStyle` must not
  // run after a hoisted reactive `style` effect on the same element.
  const styleConflict = lowerStaticTemplates(
    `import { createElement as _$createElement, insertNode as _$insertNode, insert as _$insert, effect as _$effect, setProp as _$setProp } from "@hewel/zgui/renderer";
const BASE_STYLE = { width: "40px" };
export function StyleConflict(props) {
  var _el$ = _$createElement("row", { __zguiStyle: BASE_STYLE });
  var _el$2 = _$createElement("text");
  _$insertNode(_el$, _el$2);
  _$insert(_el$2, () => props.label);
  _$effect(() => props.overrideStyle(), (_v$, _$p) => {
    _$setProp(_el$, "style", _v$, _$p);
  });
  return _el$;
}
`,
    "conflict.tsx",
    "ts",
  );
  assert.ok(styleConflict);
  const baseIdx = styleConflict.code.indexOf("BASE_STYLE");
  const styleEffIdx = styleConflict.code.indexOf("_$effect(");
  assert.ok(baseIdx !== -1 && styleEffIdx !== -1 && baseIdx < styleEffIdx, styleConflict.code);

  // 2. End-to-end TSX build check for `defaultValue`/`value` conflict + mixed 3-arg `insert`.
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
const INIT_DEFAULT = String("seed");
export function ConflictRow(props: { readonly label: string }) {
  const [val, setVal] = createSignal("live");
  void setVal;
  return (
    <row>
      <field defaultValue={INIT_DEFAULT} value={val()} />
      <text>Prefix: {props.label}</text>
    </row>
  );
}
export function mount(root: NativeNode) {
  return renderApp(() => <ConflictRow label="ok" />, root);
}
`,
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, manifest.entry), "utf8");
  const start = code.indexOf("function ConflictRow(");
  const end = code.indexOf("function mount(");
  const body = code.slice(start, end);
  const setPropIdx = body.indexOf("INIT_DEFAULT");
  const effectIdx = body.indexOf("effect(");
  assert.ok(setPropIdx !== -1 && effectIdx !== -1 && setPropIdx < effectIdx, body);
});

test("static template slot batching isolates props.children, JSX prop getters, and container render callbacks from sibling prop effects", async t => {
  const dir = await fixture(t);
  await writeFile(
    path.join(dir, "src/main.tsx"),
    `import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeChild, NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function AnimatedPane(props: { readonly opacity: () => number; readonly children: NativeChild }) {
  return (
    <column class="pane" style={{ opacity: props.opacity() }}>
      {props.children}
    </column>
  );
}
export function HeaderBox(props: { readonly active: () => boolean; readonly header: NativeChild }) {
  return <box class={props.active() ? "on" : "off"}>{props.header}</box>;
}
export function RenderBox(props: { readonly active: () => boolean; readonly render: () => NativeChild }) {
  return <box class={props.active() ? "on" : "off"}>{props.render()}</box>;
}
export function mount(root: NativeNode) {
  const [opacity] = createSignal(1);
  const [active] = createSignal(false);
  return renderApp(
    () => (
      <column>
        <AnimatedPane opacity={opacity}>
          <text>pane</text>
        </AnimatedPane>
        <HeaderBox active={active} header={<text>hdr</text>} />
        <RenderBox active={active} render={() => <text>body</text>} />
      </column>
    ),
    root,
  );
}
`,
  );
  const { dist, manifest } = await buildApplication("fixture", { appDirectory: dir });
  const code = await readFile(path.join(dist, manifest.entry), "utf8");
  const start = code.indexOf("function AnimatedPane(");
  const end = code.indexOf("function mount(");
  const body = code.slice(start, end);
  assert.doesNotMatch(
    body,
    /setTemplateSlot\(/,
    "unsafe child slots paired with sibling prop effects must stay in separate insert() calls",
  );
  assert.equal((body.match(/\binsert\(/g) ?? []).length, 3);
});
