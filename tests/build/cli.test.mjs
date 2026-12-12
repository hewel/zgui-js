import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import {
  chmod,
  cp,
  lstat,
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  realpath,
  rm,
  stat,
  symlink,
  writeFile,
} from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import {
  buildApplication,
  packageApplication,
  previewApplication,
  probeNativeHost,
  resolveNativeHost,
} from "../../packages/build/src/index.ts";
import {
  stageHostPackage,
  verifyHostPackage,
  workspaceRoot,
} from "../../packages/build/src/internal.ts";
import { devApplication } from "../../packages/build/src/dev.ts";
import { runPreview, validateFixtureSpec, validateScenarioSpec } from "../preview/harness.mjs";
import { withPackLock } from "./pack-lock.mjs";

const execute = promisify(execFile);
const run = (args, opts) => execute(process.execPath, args, opts);
const readJson = async p => JSON.parse(await readFile(p, "utf8"));
const readJsonl = async p => (await readFile(p, "utf8")).trim().split("\n").map(JSON.parse);
const writeExec = (p, src) => writeFile(p, src, { mode: 0o755 });
const cli = path.join(workspaceRoot, "packages/cli/src/cli.ts");
const createCli = path.join(workspaceRoot, "packages/create-zgui-js/src/cli.ts");
const stageScript = path.join(workspaceRoot, "tools/stage-host-package.ts");
const previewGate = path.join(workspaceRoot, "packages/build/src/preview-check.ts");
const buildApiUrl = new URL("../../packages/build/src/index.ts", import.meta.url).href;
const ibexRevision = readFileSync(path.join(workspaceRoot, "vendor/ibex/REVISION"), "utf8").trim();
const fixtureEngineAbi = `ibex-ibc-v1:${ibexRevision}:fixture`;
const { version: workspaceHostVersion } = JSON.parse(
  readFileSync(path.join(workspaceRoot, "packages/host-linux-x64/package.json"), "utf8"),
);

async function makeTemp(t, prefix) {
  const dir = await mkdtemp(path.join(os.tmpdir(), prefix));
  t.after(() => rm(dir, { recursive: true, force: true }));
  return dir;
}

async function makeCargoStub(rootDir) {
  await mkdir(path.join(rootDir, "crates/zgui-host"), { recursive: true });
  await writeFile(path.join(rootDir, "Cargo.toml"), "[workspace]\n");
  await writeFile(
    path.join(rootDir, "crates/zgui-host/Cargo.toml"),
    '[package]\nname = "zgui-host"\n',
  );
}

function makeMockHostScript({
  version = workspaceHostVersion,
  hostApiVersion = 1,
  schemaVersion = 2,
  platform = `${process.platform}-${process.arch}`,
  engine = "Ibex",
  engineVersion = ibexRevision,
  bytecodeFormat = "ibex-ibc-v1",
  engineAbi = fixtureEngineAbi,
  bytecodeOutput = "ZGIBfixture bytecode",
  tag = "mock-host",
  preflight,
  preflightLog,
  preflightError,
  invocationLog,
} = {}) {
  const abi = {
    name: "zgui-host",
    version,
    hostApiVersion,
    schemaVersion,
    platform,
    engine,
    engineVersion,
    bytecodeFormat,
    engineAbi,
    styleProfile: "lightningcss-v1",
    preflight,
  };
  return `#!${process.execPath}
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
const args = process.argv.slice(2);
if (args[0] === "--version" || args[0] === "-V") {
  console.log(args.includes("--json")
    ? ${JSON.stringify(JSON.stringify(abi))}
    : ${JSON.stringify(`zgui-host ${version} (hostApiVersion=${hostApiVersion} schemaVersion=${schemaVersion} platform=${platform})`)});
  process.exit(0);
}
if (args[0] === "compile-bytecode") {
  const output = args[args.indexOf("--output") + 1];
  mkdirSync(path.dirname(output), { recursive: true });
  writeFileSync(output, ${JSON.stringify(bytecodeOutput)});
  process.exit(0);
}
if (args[0] === "preflight") {
  const { buildId } = JSON.parse(readFileSync(path.join(args[2], "manifest.json"), "utf8"));
  if (${JSON.stringify(preflightLog)}) appendFileSync(${JSON.stringify(preflightLog)}, JSON.stringify({ args, buildId }) + "\\n");
  if (${JSON.stringify(preflightError)}) { console.error(${JSON.stringify(preflightError)}); process.exit(7); }
  process.exit(0);
}
if (${JSON.stringify(invocationLog)}) appendFileSync(${JSON.stringify(invocationLog)}, JSON.stringify({ args }) + "\\n");
console.log(JSON.stringify({ tag: ${JSON.stringify(tag)}, cwd: process.cwd(), args }));
`;
}

async function linkWorkspaceSdk(appDir) {
  const scopeDir = path.join(appDir, "node_modules/@hewel");
  await mkdir(scopeDir, { recursive: true });
  await symlink(path.join(workspaceRoot, "packages/ui"), path.join(scopeDir, "zgui"), "dir");
  await symlink(
    path.join(workspaceRoot, "packages/services"),
    path.join(scopeDir, "zgui-services"),
    "dir",
  );
  await symlink(
    path.join(workspaceRoot, "node_modules/solid-js"),
    path.join(appDir, "node_modules/solid-js"),
    "dir",
  );
}

async function initLinkedApp(dir, name) {
  const appDir = path.join(dir, name);
  await run([cli, "init", appDir], { cwd: dir });
  await linkWorkspaceSdk(appDir);
  return appDir;
}

test("workspace CLI, scaffolder, and host package manifests follow ADR-0008 boundaries", async () => {
  const [buildPkg, cliPkg, createPkg, x64Pkg, arm64Pkg] = await Promise.all(
    [
      "packages/build/package.json",
      "packages/cli/package.json",
      "packages/create-zgui-js/package.json",
      "packages/host-linux-x64/package.json",
      "packages/host-linux-arm64/package.json",
    ].map(rel => readJson(path.join(workspaceRoot, rel))),
  );
  assert.equal(Object.hasOwn(buildPkg, "bin"), false);
  assert.deepEqual(cliPkg.bin, { "zgui-js": "./src/cli.ts" });
  assert.equal(Object.hasOwn(cliPkg.bin, "zgui"), false, "CLI must never squat on `zgui`");
  assert.deepEqual(cliPkg.optionalDependencies, { "@hewel/zgui-host-linux-x64": "workspace:*" });
  assert.deepEqual(createPkg.bin, { "create-zgui-js": "./src/cli.ts" });
  assert.deepEqual(
    [x64Pkg.os, x64Pkg.cpu, x64Pkg.libc, x64Pkg.private],
    [["linux"], ["x64"], ["glibc"], undefined],
  );
  assert.deepEqual([arm64Pkg.os, arm64Pkg.cpu, arm64Pkg.private], [["linux"], ["arm64"], true]);
});

test("deterministic host resolution honors precedence, verifies staged packages, and rejects ABI/integrity mismatches fail-closed", async t => {
  const dir = await makeTemp(t, "zgui-host-resolve-");
  const [explicitHost, envHost, badAbiHost, pkgSourceHost] = [
    "explicit-host",
    "env-host",
    "bad-abi-host",
    "pkg-source-host",
  ].map(n => path.join(dir, n));
  await writeExec(explicitHost, makeMockHostScript({ tag: "explicit" }));
  await writeExec(envHost, makeMockHostScript({ tag: "env" }));
  await writeExec(badAbiHost, makeMockHostScript({ hostApiVersion: 99, tag: "bad-abi" }));
  await writeExec(pkgSourceHost, makeMockHostScript({ tag: "pkg" }));
  await writeExec(path.join(dir, "zgui-static-render"), "#!/bin/sh\nexit 0\n");

  const consumerDir = path.join(dir, "consumer");
  const hostPkgDir = path.join(consumerDir, "node_modules/@hewel/zgui-host-linux-x64");
  await mkdir(hostPkgDir, { recursive: true });
  for (const f of ["package.json", "index.js"])
    await cp(path.join(workspaceRoot, "packages/host-linux-x64", f), path.join(hostPkgDir, f));
  await writeFile(path.join(consumerDir, "package.json"), '{"name":"consumer","type":"module"}\n');

  const staged = await stageHostPackage({
    platform: "linux-x64",
    binary: pkgSourceHost,
    packageDir: hostPkgDir,
  });
  const verified = await verifyHostPackage(hostPkgDir);
  assert.deepEqual(
    [verified.manifest.sha256, verified.abi?.hostApiVersion],
    [staged.manifest.sha256, 1],
  );
  assert.match(
    (await run([stageScript, "--verify", hostPkgDir])).stdout,
    /Verified @hewel\/zgui-host-linux-x64/,
  );

  const stagedRenderer = path.join(hostPkgDir, "bin/zgui-static-render");
  await chmod(stagedRenderer, 0o644);
  await assert.rejects(
    verifyHostPackage(hostPkgDir),
    /non-executable staged binary: .*zgui-static-render/,
  );
  await chmod(stagedRenderer, 0o755);

  const explicitCargoRoot = path.join(dir, "explicit-cargo-root");
  await makeCargoStub(explicitCargoRoot);
  await mkdir(path.join(explicitCargoRoot, "target/debug"), { recursive: true });
  const explicitCargoHost = path.join(explicitCargoRoot, "target/debug/zgui-host");
  await writeExec(explicitCargoHost, makeMockHostScript({ tag: "cargo-explicit" }));

  const base = { cwd: consumerDir, platform: "linux", arch: "x64", root: consumerDir };
  const r1 = await resolveNativeHost({
    ...base,
    hostExecutable: explicitHost,
    hostRoot: explicitCargoRoot,
    env: { ZGUI_JS_HOST_EXECUTABLE: envHost },
  });
  assert.ok(
    r1.source === "explicit" && r1.executable === explicitHost && r1.abi?.hostApiVersion === 1,
  );
  const r2 = await resolveNativeHost({
    ...base,
    hostRoot: explicitCargoRoot,
    env: { ZGUI_JS_HOST_EXECUTABLE: envHost },
  });
  assert.ok(r2.source === "env" && r2.executable === envHost);
  const r3a = await resolveNativeHost({
    ...base,
    env: {},
    hostRoot: explicitCargoRoot,
    allowCargoBuild: false,
  });
  assert.ok(
    r3a.source === "cargo" &&
      r3a.cargoRoot === explicitCargoRoot &&
      r3a.executable === explicitCargoHost,
  );

  await assert.rejects(
    resolveNativeHost({
      ...base,
      env: {},
      hostRoot: path.join(dir, "missing"),
      allowCargoBuild: false,
    }),
    /Explicit --host-root directory not found/,
  );
  const notACheckout = path.join(dir, "not-a-checkout");
  await mkdir(notACheckout, { recursive: true });
  await assert.rejects(
    resolveNativeHost({ ...base, env: {}, hostRoot: notACheckout, allowCargoBuild: false }),
    /not a zgui-js Cargo checkout/,
  );

  const r3b = await resolveNativeHost({ ...base, env: {}, root: workspaceRoot });
  assert.ok(
    r3b.source === "platform-package" &&
      r3b.packageName === "@hewel/zgui-host-linux-x64" &&
      r3b.executable === (await realpath(staged.binaryPath)),
  );

  assert.throws(() => probeNativeHost(badAbiHost), /ABI mismatch.*hostApiVersion=99/);
  await assert.rejects(
    resolveNativeHost({ hostExecutable: badAbiHost, cwd: consumerDir, root: consumerDir }),
    /ABI mismatch/,
  );

  await writeExec(staged.binaryPath, makeMockHostScript({ hostApiVersion: 99 }));
  await assert.rejects(
    resolveNativeHost({ ...base, env: {}, root: workspaceRoot }),
    /integrity mismatch/,
  );

  const markerPath = path.join(dir, "binary-executed.marker");
  await writeExec(
    staged.binaryPath,
    `#!${process.execPath}\nimport { writeFileSync } from "node:fs";\nwriteFileSync(${JSON.stringify(markerPath)}, "executed");\n`,
  );
  await rm(staged.manifestPath);
  await assert.rejects(
    resolveNativeHost({ ...base, env: {}, root: workspaceRoot }),
    /Missing host-manifest\.json/,
  );
  assert.equal(existsSync(markerPath), false, "unverified binary must never execute");

  const emptyDir = path.join(dir, "no-host");
  await mkdir(emptyDir, { recursive: true });
  await assert.rejects(
    resolveNativeHost({ env: {}, cwd: emptyDir, root: emptyDir, platform: "linux", arch: "x64" }),
    err =>
      /@hewel\/zgui-host-linux-x64/.test(err.message) &&
      /ZGUI_JS_HOST_EXECUTABLE/.test(err.message) &&
      /--host-root/.test(err.message),
  );
});

test("Cargo-built host resolution shares one build and ABI probe across resolve, bytecode build, and bytecode package", async t => {
  const abi = {
    name: "zgui-host",
    version: "0.9.3-test",
    hostApiVersion: 1,
    schemaVersion: 2,
    platform: `${process.platform}-${process.arch}`,
    engine: "Ibex",
    engineVersion: ibexRevision,
    bytecodeFormat: "ibex-ibc-v1",
    engineAbi: fixtureEngineAbi,
  };
  const makeCheckout = async () => {
    const cwd = await makeTemp(t, "zgui-host-cargo-");
    const cargoRoot = path.join(cwd, "host checkout");
    const executable = path.join(cargoRoot, "custom-target/zgui-host");
    const [log, bin] = [path.join(cwd, "calls"), path.join(cwd, "bin")];
    await mkdir(path.dirname(executable), { recursive: true });
    await makeCargoStub(cargoRoot);
    await mkdir(bin);
    await writeExec(
      path.join(bin, "cargo"),
      `#!${process.execPath}
import { appendFileSync } from "node:fs";
if (process.cwd() !== ${JSON.stringify(cargoRoot)}) process.exit(72);
appendFileSync(${JSON.stringify(log)}, "build\\n");
console.log(JSON.stringify({ reason: "compiler-artifact", target: { name: "zgui-host", kind: ["bin"] }, executable: "custom-target/zgui-host" }));
`,
    );
    await writeExec(
      executable,
      `#!${process.execPath}
import { appendFileSync, mkdirSync } from "node:fs";
import { dirname } from "node:path";
const args = process.argv.slice(2);
if (args.join(" ") === "--version --json") { appendFileSync(${JSON.stringify(log)}, "probe\\n"); console.log(${JSON.stringify(JSON.stringify(abi))}); }
else if (args[0] === "compile-bytecode") {
  const f = n => args[args.indexOf(n) + 1];
  appendFileSync(${JSON.stringify(log)}, "compile:" + f("--module-name") + "\\n");
  mkdirSync(dirname(f("--output")), { recursive: true });
  await Bun.write(f("--output"), "ZGIBfixture bytecode");
} else process.exit(64);
`,
    );
    const appDir = path.join(cwd, "app");
    await mkdir(path.join(appDir, "src"), { recursive: true });
    await linkWorkspaceSdk(appDir);
    await writeFile(path.join(appDir, "package.json"), '{"name":"fixture-app","type":"module"}');
    await writeFile(
      path.join(appDir, "tsconfig.json"),
      '{"extends":"@hewel/zgui/tsconfig.native.json","include":["src"]}',
    );
    await writeFile(
      path.join(appDir, "src/main.tsx"),
      'import { renderApp, type NativeNode } from "@hewel/zgui";\nexport const hostApiVersion = 1;\nexport const mount = (root: NativeNode) => renderApp(() => <text>Fixture</text>, root);\n',
    );
    const env = { ...process.env, PATH: bin, ZGUI_JS_HOST_EXECUTABLE: "" };
    return {
      cwd,
      cargoRoot,
      executable,
      log,
      appDir,
      invoke: async a => (await run(a, { cwd, env })).stdout,
    };
  };

  const f1 = await makeCheckout();
  const resolved = JSON.parse(
    await f1.invoke([
      "-e",
      `import { resolveNativeHost } from ${JSON.stringify(buildApiUrl)};\nconsole.log(JSON.stringify(await resolveNativeHost({ hostRoot: "host checkout", allowCargoBuild: true, verifyAbi: true })));`,
    ]),
  );
  assert.deepEqual(resolved, {
    source: "cargo",
    executable: f1.executable,
    cargoRoot: f1.cargoRoot,
    runRoot: f1.cargoRoot,
    abi,
  });
  assert.equal(await readFile(f1.log, "utf8"), "build\nprobe\n");

  const f2 = await makeCheckout();
  await f2.invoke([cli, "build", f2.appDir, "--bytecode", "--host-root", "host checkout"]);
  const bm = await readJson(path.join(f2.appDir, "dist/manifest.json"));
  assert.equal(bm.entry, "app.ibc");
  assert.equal(bm.bytecodeFormat, abi.bytecodeFormat);
  assert.equal(bm.engineAbi, abi.engineAbi);
  assert.equal(await readFile(f2.log, "utf8"), "build\nprobe\ncompile:app.mjs\n");

  const incompatibleHost = path.join(f2.cwd, "incompatible-host");
  for (const options of [
    { engine: "V8" },
    { engineVersion: "incorrect-revision" },
    { bytecodeFormat: "ibex-ibc-v2" },
    { engineAbi: "" },
  ]) {
    await writeExec(incompatibleHost, makeMockHostScript(options));
    await assert.rejects(
      f2.invoke([cli, "build", f2.appDir, "--bytecode", "--host-executable", incompatibleHost]),
      /must report engine Ibex, engineVersion [a-f0-9]{40}, bytecodeFormat ibex-ibc-v1, and a matching engineAbi/,
    );
  }

  await writeExec(incompatibleHost, makeMockHostScript({ bytecodeOutput: "not bytecode" }));
  await assert.rejects(
    f2.invoke([cli, "build", f2.appDir, "--bytecode", "--host-executable", incompatibleHost]),
    /did not emit an IBC container for app\.mjs/,
  );
  assert.deepEqual(await readJson(path.join(f2.appDir, "dist/manifest.json")), bm);

  const f3 = await makeCheckout();
  const out = path.join(f3.cwd, "release");
  await f3.invoke([cli, "package", f3.appDir, "--host-root", "host checkout", "--out", out]);
  const pm = await readJson(path.join(out, "package-manifest.json"));
  assert.equal(pm.hostVersion, abi.version);
  assert.equal(pm.hostSource, "cargo");
  assert.equal(await readFile(path.join(out, "bundle/app.ibc"), "utf8"), "ZGIBfixture bytecode");
  assert.equal(existsSync(path.join(out, "bundle/app.mjs")), false);
  assert.equal(await readFile(f3.log, "utf8"), "build\nprobe\ncompile:app.mjs\n");
});

test(
  "zgui-js init and create-zgui-js scaffold desktop-app and wayland-shell templates that build cleanly",
  { timeout: 30000 },
  async t => {
    const dir = await makeTemp(t, "zgui-init-");
    const desktopDir = path.join(dir, "my-desktop");
    assert.match(
      (await run([cli, "init", desktopDir], { cwd: dir })).stdout,
      /Scaffolded zgui-js desktop-app "my-desktop"/,
    );
    await assert.rejects(run([cli, "init", desktopDir], { cwd: dir }), /not empty/);

    const shellDir = path.join(dir, "my-shell");
    assert.match(
      (await run([createCli, shellDir, "--template", "wayland-shell"], { cwd: dir })).stdout,
      /Scaffolded zgui-js wayland-shell "my-shell"/,
    );

    for (const [appDir, isShell] of [
      [desktopDir, false],
      [shellDir, true],
    ]) {
      for (const rel of [
        "tsconfig.json",
        ".oxlintrc.json",
        "zgui.capabilities.json",
        "src/App.module.css",
        "src/main.tsx",
      ])
        assert.ok(existsSync(path.join(appDir, rel)), `missing ${rel}`);
      assert.equal(
        (await readJson(path.join(appDir, "package.json"))).scripts.typecheck,
        "zgui-js typecheck",
      );
      await linkWorkspaceSdk(appDir);
      assert.equal(existsSync(path.join(appDir, "src/App.module.css.d.ts")), false);
      await run([cli, "typecheck"], { cwd: appDir, timeout: 30000 });
      assert.equal(existsSync(path.join(appDir, "src/App.module.css.d.ts")), true);
      assert.match(
        (await run([cli, "build"], { cwd: appDir, timeout: 30000 })).stdout,
        /Published .* sha256:/,
      );
      const manifest = await readJson(path.join(appDir, "dist/manifest.json"));
      assert.ok(manifest.schemaVersion === 2 && manifest.hostApiVersion === 1);
      if (isShell)
        assert.ok(manifest.capabilities?.shellSurfaces && manifest.capabilities?.controlChannel);
      else assert.equal(manifest.window?.width, 960);
    }
  },
);

test("CLI build/package preflight enforces ABI opt-in, atomic reject, --pure-shell ordering, and Cargo host handoff", async t => {
  const dir = await makeTemp(t, "zgui-build-preflight-");
  const appDirectory = await initLinkedApp(dir, "preflight-app");
  const preflightLog = path.join(dir, "calls.jsonl");
  const rejectedLog = path.join(dir, "rejected.jsonl");
  const hostExecutable = path.join(dir, "compatible-host");
  const legacyHost = path.join(dir, "legacy-host");
  const failingHost = path.join(dir, "failing-host");
  await writeExec(hostExecutable, makeMockHostScript({ preflight: true, preflightLog }));
  await writeExec(legacyHost, makeMockHostScript({ preflightLog }));
  await writeExec(
    failingHost,
    makeMockHostScript({
      preflight: true,
      preflightLog: rejectedLog,
      preflightError: "preflight heap exhausted",
    }),
  );
  const build = (host, ...flags) =>
    run([cli, "build", appDirectory, "--host-executable", host, ...flags], { cwd: dir });
  const dist = path.join(appDirectory, "dist");
  const generations = path.join(appDirectory, ".zgui-generations");

  await assert.rejects(build(failingHost, "--preflight"), /preflight heap exhausted/);
  await assert.rejects(lstat(dist), { code: "ENOENT" });
  assert.deepEqual(await readdir(generations), []);

  const options = { appDirectory, hostExecutable };
  const { manifest } = await buildApplication("preflight-app", options);
  assert.equal(existsSync(preflightLog), false, "programmatic build defaults to no preflight");
  assert.equal(probeNativeHost(hostExecutable).preflight, true);
  assert.equal(probeNativeHost(legacyHost).preflight, undefined);
  assert.match((await build(legacyHost)).stdout, /Published/);
  assert.equal(existsSync(preflightLog), false, "auto skips a legacy host");
  await assert.rejects(build(legacyHost, "--preflight"), /does not advertise.*"preflight": true/s);
  await assert.rejects(
    packageApplication("preflight-app", {
      appDirectory,
      hostExecutable: legacyHost,
      bytecode: false,
      preflight: true,
      out: path.join(dir, "legacy-release"),
    }),
    /does not advertise.*"preflight": true/s,
  );

  const hostRoot = path.join(dir, "checkout");
  await makeCargoStub(hostRoot);
  const missing = await run([cli, "build", appDirectory, "--host-root", hostRoot], {
    cwd: dir,
    env: { ...process.env, ZGUI_JS_HOST_EXECUTABLE: "" },
  });
  assert.match(missing.stdout, /Published/);
  assert.equal(missing.stderr, "");
  assert.equal(existsSync(preflightLog), false);

  await build(hostExecutable);
  const cliDir = await realpath(dist);
  await buildApplication("preflight-app", { ...options, preflight: true });
  const progDir = await realpath(dist);
  await packageApplication("preflight-app", {
    ...options,
    bytecode: false,
    out: path.join(dir, "release"),
  });
  const activeDir = await realpath(dist);
  assert.deepEqual(
    await readJsonl(preflightLog),
    [cliDir, progDir, activeDir].map(bundle => ({
      args: ["preflight", "--bundle", bundle],
      buildId: manifest.buildId,
    })),
  );

  const published = (await readdir(generations)).sort();
  await mkdir(path.join(appDirectory, "assets"), { recursive: true });
  await writeFile(path.join(appDirectory, "assets/changed.txt"), "new package content");
  const rejectedOut = path.join(dir, "rejected-release");
  await assert.rejects(build(failingHost), /preflight heap exhausted/);
  await assert.rejects(
    packageApplication("preflight-app", {
      ...options,
      hostExecutable: failingHost,
      bytecode: false,
      preflight: "auto",
      out: rejectedOut,
    }),
    /preflight heap exhausted/,
  );
  assert.equal(existsSync(rejectedOut), false);
  assert.equal(await realpath(dist), activeDir);
  assert.equal((await readJson(path.join(dist, "manifest.json"))).buildId, manifest.buildId);
  assert.deepEqual((await readdir(generations)).sort(), published);
  assert.notEqual((await readJsonl(rejectedLog)).at(-1).buildId, manifest.buildId);

  // package checks --pure-shell before building a missing host, then preflights with that Cargo-built host.
  const bin = path.join(dir, "bin");
  const cargoLogs = path.join(dir, "cargo-calls.jsonl");
  const cargoOut = path.join(dir, "cargo-release");
  await mkdir(bin);
  const cargoHost = path.join(bin, "zgui-host");
  await writeExec(
    path.join(bin, "cargo"),
    `#!${process.execPath}
import { appendFileSync } from "node:fs";
appendFileSync(${JSON.stringify(cargoLogs)}, JSON.stringify({ cwd: process.cwd(), cargo: process.argv[2] }) + "\\n");
console.log(JSON.stringify({ reason: "compiler-artifact", target: { name: "zgui-host", kind: ["bin"] }, executable: ${JSON.stringify(cargoHost)} }));
`,
  );
  await writeExec(cargoHost, makeMockHostScript({ preflight: true, preflightLog: cargoLogs }));
  const runCargoPkg = (...flags) =>
    run([cli, "package", appDirectory, "--host-root", hostRoot, "--out", cargoOut, ...flags], {
      cwd: dir,
      env: { ...process.env, PATH: bin, ZGUI_JS_HOST_EXECUTABLE: "" },
    });
  await assert.rejects(runCargoPkg("--pure-shell"), /--pure-shell requires capabilities/);
  assert.equal(existsSync(cargoLogs), false, "invalid shell must not launch Cargo");
  await runCargoPkg();
  const cargoManifest = await readJson(path.join(cargoOut, "bundle/manifest.json"));
  assert.deepEqual(await readJsonl(cargoLogs), [
    { cwd: hostRoot, cargo: "build" },
    { args: ["preflight", "--bundle", await realpath(dist)], buildId: cargoManifest.buildId },
  ]);
});

test("dev and preview forward preflight, host options, and JS heap budgets, and validate CLI flags", async t => {
  for (const preflight of [undefined, false, true]) {
    let watchOptions;
    let closes = 0;
    const hostSearchFrom = [import.meta.url];
    const result = devApplication(
      "fixture",
      { preflight, hostRoot: workspaceRoot, hostSearchFrom },
      {
        watch: (_a, opts) => (
          (watchOptions = opts),
          {
            close: async () => {
              closes++;
            },
          }
        ),
        prepare: async () => process.execPath,
        run: async () => 0,
        log() {},
      },
    );
    assert.deepEqual(
      [watchOptions.preflight, watchOptions.hostRoot, watchOptions.hostSearchFrom],
      [preflight, workspaceRoot, hostSearchFrom],
    );
    watchOptions.onSuccess({ dist: "/fixture/dist", manifest: { buildId: "fixture" } });
    assert.deepEqual([await result, closes], [0, 1]);
  }

  const dir = await makeTemp(t, "zgui-preview-cli-");
  const appDirectory = await initLinkedApp(dir, "preview-app");
  const [preflightLog, invocationLog, hostExecutable] = [
    "preflight.jsonl",
    "invocations.jsonl",
    "host",
  ].map(n => path.join(dir, n));
  await writeExec(
    hostExecutable,
    makeMockHostScript({ preflight: true, preflightLog, invocationLog }),
  );

  for (const [watch, preflight] of [
    [false, false],
    [false, true],
    [true, "auto"],
  ]) {
    assert.equal(
      await previewApplication("preview-app", {
        appDirectory,
        hostExecutable,
        watch,
        preflight,
        maxJsHeapUsedBytes: 1048576,
        maxJsHeapPostDisposeBytes: 262144,
      }),
      0,
    );
  }
  const preflightRecords = await readJsonl(preflightLog);
  assert.deepEqual(
    [preflightRecords.length, preflightRecords.at(-1).args[2]],
    [2, await realpath(path.join(appDirectory, "dist"))],
  );

  const runPreviewCli = (...flags) =>
    run([cli, "preview", appDirectory, "--host-executable", hostExecutable, ...flags], {
      cwd: dir,
    });
  await runPreviewCli();
  await runPreviewCli(
    "--max-js-heap-used-bytes",
    "1073741824",
    "--max-js-heap-post-dispose-bytes",
    "262144",
  );
  const invocations = await readJsonl(invocationLog);
  assert.deepEqual(
    invocations.map(({ args }) => args[1]),
    ["run", "run", "watch", "run", "run"],
  );
  const [defaults, budgets] = invocations.slice(-2);
  assert.equal(defaults.args.includes("--max-js-heap-used-bytes"), false);
  assert.equal(budgets.args[budgets.args.indexOf("--max-js-heap-used-bytes") + 1], "1073741824");
  assert.equal(
    budgets.args[budgets.args.indexOf("--max-js-heap-post-dispose-bytes") + 1],
    "262144",
  );

  for (const flag of ["--max-js-heap-used-bytes", "--max-js-heap-post-dispose-bytes"]) {
    for (const invalid of ["262143", "1073741825", "1.5"])
      await assert.rejects(
        runPreviewCli(flag, invalid),
        /requires an integer between 262144 and 1073741824/,
      );
    await assert.rejects(runPreviewCli(flag), /requires a value/);
    await assert.rejects(
      runPreviewCli(flag, "262144", flag, "262144"),
      /Unknown or duplicate option/,
    );
  }
});

test("preview gate and harness validate specs, resolve one prebuilt host, and forward JS heap budgets", async t => {
  assert.throws(
    () =>
      validateScenarioSpec({
        schemaVersion: 1,
        id: "bad-capture",
        steps: [{ id: "c1", op: "capture", label: "oops" }],
      }),
    /captureId/,
  );
  assert.throws(
    () =>
      validateScenarioSpec({
        schemaVersion: 1,
        id: "bad-clock",
        steps: [{ id: "t1", op: "clock.virtual", byMs: 10 }],
      }),
    /clock\.advance/,
  );
  assert.throws(
    () =>
      validateFixtureSpec({ schemaVersion: 1, services: { sockets: [{ path: "/tmp/x.sock" }] } }),
    /events/,
  );

  const cwd = await makeTemp(t, "zgui-preview-gate-");
  const [gateHost, log, out] = ["gate-host", "calls", "gate"].map(n => path.join(cwd, n));
  await writeExec(
    gateHost,
    `#!${process.execPath}
import { appendFileSync } from "node:fs";
const [mode, command] = process.argv.slice(2);
if (process.cwd() !== ${JSON.stringify(cwd)}) process.exit(72);
if (mode === "--version" && command === "--json") {
  appendFileSync(${JSON.stringify(log)}, "probe\\n");
  console.log(JSON.stringify({ name: "zgui-host", version: "1.0.0", hostApiVersion: 1, schemaVersion: 2, platform: ${JSON.stringify(`${process.platform}-${process.arch}`)} }));
} else if (mode === "preview" && (command === "run" || command === "compare")) {
  appendFileSync(${JSON.stringify(log)}, command + "\\n");
  console.log(JSON.stringify({ schemaVersion: 1, command, status: "passed", exitCode: 0 }));
} else process.exit(64);
`,
  );
  const { stdout: gateOut } = await run([previewGate, "--out", out], {
    cwd,
    env: { ...process.env, PATH: cwd, ZGUI_JS_HOST_EXECUTABLE: gateHost },
  });
  const gateResult = JSON.parse(gateOut);
  assert.deepEqual(
    [gateResult.status, gateResult.stage, await readFile(log, "utf8")],
    ["passed", "compare", "probe\nrun\ncompare\n"],
  );
  for (const [cmd, file] of [
    ["run", "run.stdout.json"],
    ["compare", "comparison.stdout.json"],
  ])
    assert.equal((await readJson(path.join(out, file))).command, cmd);

  const budgetHost = path.join(cwd, "budget-host");
  await writeExec(
    budgetHost,
    `#!${process.execPath}\nconsole.log(JSON.stringify({ exitCode: 0, args: process.argv.slice(4) }));\n`,
  );
  const base = {
    bundle: path.join(cwd, "bundle"),
    scenario: path.join(cwd, "scenario.json"),
    out: path.join(cwd, "harness-out"),
    allowFailure: true,
    hostExecutable: budgetHost,
  };
  const parseArgs = async overrides => {
    const { result } = await runPreview({ ...base, ...overrides });
    return new Map(result.args.flatMap((f, i, arr) => (i % 2 === 0 ? [[f, arr[i + 1]]] : [])));
  };
  const defaults = await parseArgs();
  assert.deepEqual(
    [defaults.has("--max-js-heap-used-bytes"), defaults.has("--max-js-heap-post-dispose-bytes")],
    [false, false],
  );
  const budgets = await parseArgs({
    maxJsHeapUsedBytes: 1073741824,
    maxJsHeapPostDisposeBytes: 262144,
  });
  assert.deepEqual(
    [budgets.get("--max-js-heap-used-bytes"), budgets.get("--max-js-heap-post-dispose-bytes")],
    ["1073741824", "262144"],
  );

  const { properties, required } = (
    await readJson(path.join(workspaceRoot, "schemas/preview/profile.schema.json"))
  ).properties.limits;
  for (const key of ["maxJsHeapUsedBytes", "maxJsHeapPostDisposeBytes"]) {
    assert.deepEqual(properties[key], { type: "integer", minimum: 262144, maximum: 1073741824 });
    assert.ok(!required.includes(key));
  }
});

test("zgui-js doctor --json reports structured checks and fails closed on ABI mismatch", async t => {
  const dir = await makeTemp(t, "zgui-doctor-");
  const [goodHost, badHost] = [path.join(dir, "good-host"), path.join(dir, "bad-host")];
  await writeExec(goodHost, makeMockHostScript());
  await writeExec(badHost, makeMockHostScript({ hostApiVersion: 7 }));

  const report = JSON.parse(
    (await run([cli, "doctor", "--json", "--host-executable", goodHost], { cwd: workspaceRoot }))
      .stdout,
  );
  assert.deepEqual([report.schemaVersion, report.ok], [1, true]);
  const byId = new Map(report.checks.map(item => [item.id, item]));
  for (const id of ["bun", "zgui-host", "wayland", "vulkan", "xdg-portal", "tsrs", "oxlint"])
    assert.ok(byId.has(id), id);
  assert.equal(byId.get("zgui-host").status, "ok");
  assert.match(byId.get("zgui-host").detail, /hostApiVersion=1 schemaVersion=2/);
  assert.ok(byId.get("zgui-host").detail.includes(`Ibex ${ibexRevision}`));

  await assert.rejects(
    run([cli, "doctor", "--json", "--host-executable", badHost], { cwd: workspaceRoot }),
    err => {
      const failed = JSON.parse(err.stdout);
      const hc = failed.checks.find(item => item.id === "zgui-host");
      return (
        err.code === 1 &&
        failed.ok === false &&
        hc?.status === "fail" &&
        /ABI mismatch/.test(hc?.detail ?? "")
      );
    },
  );
});

test("zgui-js inspect and dev forward arguments and validate --headless/--scale", async t => {
  const dir = await makeTemp(t, "zgui-cli-dev-inspect-");
  const host = path.join(dir, "host");
  await writeExec(host, makeMockHostScript({ tag: "proxy" }));

  const inspectArgs = ["--socket", "/tmp/zgui-test.sock", "--op", "snapshot", "--surface", "main"];
  const inspectOut = (
    await run([cli, "inspect", "--host-executable", host, ...inspectArgs], { cwd: dir })
  ).stdout;
  assert.deepEqual(JSON.parse(inspectOut).args, ["inspect", ...inspectArgs]);

  const treeFilterArgs = [
    "--socket",
    "/tmp/zgui-test.sock",
    "--op",
    "tree",
    "--surface",
    "main",
    "--root-test-id",
    "stage",
    "--role",
    "button",
    "--max-depth",
    "3",
    "--offset",
    "0",
    "--limit",
    "100",
    "--compact",
  ];
  const treeFilterOut = (
    await run([cli, "inspect", "--host-executable", host, ...treeFilterArgs], { cwd: dir })
  ).stdout;
  assert.deepEqual(JSON.parse(treeFilterOut).args, ["inspect", ...treeFilterArgs]);

  const appDir = await initLinkedApp(dir, "app");
  const devBase = [cli, "dev", appDir, "--host-executable", host];
  const launched = JSON.parse(
    (
      await run([...devBase, "--exit-after-ms", "1", "--", "--width", "two words", ""], {
        cwd: dir,
      })
    ).stdout,
  );
  assert.equal(launched.cwd, dir);
  assert.deepEqual(launched.args.slice(2), [
    "--watch",
    "--exit-after-ms",
    "1",
    "--",
    "--width",
    "two words",
    "",
  ]);
  await assert.rejects(
    run([...devBase, "--unrecognized", "--", "arg"], { cwd: dir }),
    /Unknown or duplicate option: --unrecognized/,
  );

  const headlessOut = (
    await run([...devBase, "--headless", "--scale", "2", "--exit-after-ms", "1"], { cwd: dir })
  ).stdout;
  assert.deepEqual(JSON.parse(headlessOut).args.slice(2), [
    "--watch",
    "--headless",
    "--exit-after-ms",
    "1",
    "--scale",
    "2",
  ]);
  for (const [flags, pattern] of [
    [["--scale", "2"], /--scale requires --headless/],
    [["--headless", "--scale", "0"], /--scale requires a positive finite number/],
    [
      ["--headless", "--layer-config", path.join(dir, "layer.json")],
      /--headless cannot be combined with --layer-config/,
    ],
  ])
    await assert.rejects(run([...devBase, ...flags], { cwd: dir }), pattern);
  await assert.rejects(
    run([cli, "dev", "--max-js-heap-bytes", "0"], { cwd: workspaceRoot }),
    /--max-js-heap-bytes requires a positive integer/,
  );
  for (const badTurn of ["0", "49", "60001"]) {
    await assert.rejects(
      run([cli, "dev", "--max-js-turn-ms", badTurn], { cwd: workspaceRoot }),
      /--max-js-turn-ms requires an integer between 50 and 60000/,
    );
  }
  const turnOut = (
    await run([...devBase, "--headless", "--max-js-turn-ms", "3000", "--exit-after-ms", "1"], {
      cwd: dir,
    })
  ).stdout;
  assert.deepEqual(JSON.parse(turnOut).args.slice(2), [
    "--watch",
    "--headless",
    "--exit-after-ms",
    "1",
    "--max-js-turn-ms",
    "3000",
  ]);

  const headlessPkgDir = path.join(dir, "headless-packaged");
  await run(
    [cli, "package", appDir, "--host-executable", host, "--headless", "--out", headlessPkgDir],
    { cwd: dir },
  );
  const { stdout: bootOut } = await execute(
    path.join(headlessPkgDir, "app"),
    ["--exit-after-ms", "1"],
    { cwd: dir },
  );
  assert.deepEqual(JSON.parse(bootOut).args, [
    "--bundle",
    path.join(headlessPkgDir, "bundle"),
    "--headless",
    "--exit-after-ms",
    "1",
  ]);
});

test(
  "zgui-js package resolves cwd paths and produces a self-contained runnable Linux app directory",
  { timeout: 30000 },
  async t => {
    const dir = await makeTemp(t, "zgui-package-");
    const appDir = await initLinkedApp(dir, "packaged-demo");
    const mockHostScript = makeMockHostScript({ tag: "packaged-host" });
    const mockHost = path.join(dir, "relative-host");
    await writeExec(mockHost, mockHostScript);

    await run(
      [
        cli,
        "package",
        "--app",
        "packaged-demo",
        "--host-executable",
        "./relative-host",
        "--out",
        "./rel-release",
      ],
      { cwd: dir },
    );
    assert.equal(
      await readFile(path.join(dir, "rel-release/bin/zgui-host"), "utf8"),
      mockHostScript,
    );
    assert.equal(existsSync(path.join(appDir, "rel-release")), false);

    const outDir = path.join(dir, "release with spaces %");
    const packaged = await packageApplication("packaged-demo", {
      root: workspaceRoot,
      appDirectory: appDir,
      out: outDir,
      hostExecutable: mockHost,
      desktopEntry: true,
    });
    assert.equal(packaged.out, outDir);
    assert.equal(packaged.host.source, "explicit");
    assert.equal(packaged.manifest.entry, "app.ibc");
    assert.notEqual((await stat(packaged.launcher)).mode & 0o111, 0);

    const desktopText = await readFile(packaged.desktopEntry, "utf8");
    assert.match(desktopText, /StartupWMClass=dev\.example\.packaged-demo/);
    assert.ok(
      desktopText.includes(
        `Exec="${path.join(dir, "release with spaces %%", "packaged-demo")}" -- %F\n`,
      ),
    );

    const pkgManifest = await readJson(path.join(outDir, "package-manifest.json"));
    assert.equal(pkgManifest.schemaVersion, 1);
    assert.equal(pkgManifest.hostApiVersion, 1);
    assert.equal(pkgManifest.buildId, packaged.manifest.buildId);
    assert.deepEqual(pkgManifest.licenses, [
      "licenses/LICENSE",
      "licenses/NOTICE",
      "licenses/THIRD_PARTY_NOTICES.md",
    ]);
    for (const rel of pkgManifest.licenses) assert.ok(existsSync(path.join(outDir, rel)), rel);

    const bundleDir = path.join(outDir, "bundle");
    assert.deepEqual(
      JSON.parse((await execute(packaged.launcher, ["--exit-after-ms", "1"], { cwd: dir })).stdout)
        .args,
      ["--bundle", bundleDir, "--exit-after-ms", "1"],
    );
    for (const args of [
      ["--boot", "-1", "two words", "", "--"],
      ["--", "--help"],
    ]) {
      const inv = JSON.parse((await execute(packaged.launcher, args, { cwd: dir })).stdout);
      assert.equal(inv.cwd, dir);
      assert.deepEqual(inv.args, [
        "--bundle",
        bundleDir,
        "--",
        ...(args[0] === "--" ? args.slice(1) : args),
      ]);
    }

    const sourceOut = path.join(dir, "source-release");
    const sourceArgs = [cli, "package", appDir, "--out", sourceOut, "--host-executable", mockHost];
    const staleHost = path.join(dir, "stale-v8-host");
    await writeExec(staleHost, makeMockHostScript({ engine: "V8" }));
    await assert.rejects(
      run([...sourceArgs.slice(0, -1), staleHost, "--source"], { cwd: dir }),
      /must report engine Ibex/,
    );
    assert.equal(existsSync(sourceOut), false);
    await assert.rejects(
      run([...sourceArgs, "--source", "--bytecode"], { cwd: dir }),
      /cannot be combined/,
    );
    await run([...sourceArgs, "--source"], { cwd: dir });
    const sourceManifest = await readJson(path.join(sourceOut, "bundle/manifest.json"));
    assert.equal(sourceManifest.entry, "app.mjs");
    assert.equal(sourceManifest.bytecodeFormat, undefined);
    assert.equal(existsSync(path.join(sourceOut, "bundle/app.ibc")), false);
  },
);

test("zgui-js package seals the real Ibex host ABI with its compiled modules", async t => {
  const realHost = path.join(workspaceRoot, "target/debug/zgui-host");
  if (!existsSync(realHost)) return t.skip("debug zgui-host has not been built");
  const dir = await makeTemp(t, "zgui-package-ibex-");
  const appDir = await initLinkedApp(dir, "packaged-demo");
  const out = path.join(dir, "release");
  const { stdout } = await run(
    [cli, "package", appDir, "--out", out, "--bytecode", "--host-executable", realHost],
    { cwd: dir, env: { ...process.env, PATH: path.dirname(process.execPath) } },
  );
  assert.match(stdout, /Packaged .* host=explicit/);
  const abi = probeNativeHost(path.join(out, "bin/zgui-host"));
  const manifest = await readJson(path.join(out, "bundle/manifest.json"));
  assert.equal(abi.hostApiVersion, 1);
  assert.equal(abi.engine, "Ibex");
  assert.equal(abi.engineVersion, ibexRevision);
  assert.equal(manifest.entry, "app.ibc");
  assert.equal(manifest.bytecodeFormat, "ibex-ibc-v1");
  assert.equal(manifest.bytecodeFormat, abi.bytecodeFormat);
  assert.equal(manifest.engineAbi, abi.engineAbi);
  assert.equal((await readFile(path.join(out, "bundle/app.ibc"))).toString("ascii", 0, 4), "ZGIB");
  assert.equal(existsSync(path.join(out, "bundle/app.mjs")), false);
  assert.equal(existsSync(path.join(out, "bundle/app.mjs.map")), true);
});

test("installed @hewel/zgui-cli stages dereferenced prebuilt inspector-bundle and fails closed if missing", async t => {
  const dir = await makeTemp(t, "zgui-cli-inspector-pack-");
  const packScript = path.join(workspaceRoot, "packages/cli/pack-resources.ts");
  const stagedDir = path.join(workspaceRoot, "packages/cli/inspector-bundle");
  const installedCli = path.join(dir, "node_modules/@hewel/zgui-cli");
  await mkdir(path.join(installedCli, "src"), { recursive: true });

  await withPackLock(async () => {
    try {
      await run([packScript], { cwd: path.join(workspaceRoot, "packages/cli") });
      assert.ok(
        existsSync(path.join(stagedDir, "manifest.json")) &&
          existsSync(path.join(stagedDir, "app.mjs")),
      );
      const checkNoSymlinks = async cur => {
        for (const e of await readdir(cur, { withFileTypes: true })) {
          const full = path.join(cur, e.name);
          const info = await lstat(full);
          assert.equal(info.isSymbolicLink(), false, full);
          if (info.isDirectory()) await checkNoSymlinks(full);
        }
      };
      await checkNoSymlinks(stagedDir);
      await cp(stagedDir, path.join(installedCli, "inspector-bundle"), { recursive: true });
    } finally {
      await run([packScript, "--clean"], { cwd: path.join(workspaceRoot, "packages/cli") }).catch(
        () => {},
      );
    }
  });

  const { resolveInspectorSource } = await import("../../packages/cli/src/inspect.ts");
  assert.deepEqual(resolveInspectorSource({ cliDir: path.join(installedCli, "src") }), {
    mode: "prebuilt",
    bundleDir: path.join(installedCli, "inspector-bundle"),
  });
  await rm(path.join(installedCli, "inspector-bundle"), { recursive: true, force: true });
  await mkdir(path.join(dir, "apps/devtools/inspector"), { recursive: true });
  await writeFile(path.join(dir, "apps/devtools/inspector/package.json"), '{"name":"decoy"}\n');
  assert.throws(
    () => resolveInspectorSource({ cliDir: path.join(installedCli, "src") }),
    /Missing prebuilt Inspector bundle/,
  );
});

test("zgui-js typecheck syncs CSS Module types across roots, supports --types-only/--app, and surfaces errors", async t => {
  const { stdout: appCheckOut } = await run(
    [path.join(workspaceRoot, "packages/build/src/typecheck.ts"), "--app", "md-editor"],
    { cwd: workspaceRoot },
  );
  assert.match(appCheckOut, /Typechecked apps\/examples\/md-editor\/tsconfig\.json/);

  const ws = await makeTemp(t, "zgui-cli-typecheck-");
  const [appDir, sdkSrc, extraDir] = ["apps/shell", "packages/sdk/src", "plugins/custom/src"].map(
    p => path.join(ws, p),
  );
  await Promise.all([
    mkdir(path.join(appDir, "src"), { recursive: true }),
    mkdir(sdkSrc, { recursive: true }),
    mkdir(extraDir, { recursive: true }),
  ]);
  await symlink(path.join(workspaceRoot, "node_modules"), path.join(ws, "node_modules"), "dir");

  const project = path.join(appDir, "tsconfig.json");
  await writeFile(
    project,
    JSON.stringify({
      extends: "@hewel/zgui/tsconfig.native.json",
      compilerOptions: { allowImportingTsExtensions: true },
      include: ["src/**/*.tsx", "../../packages/sdk/src/zgui-*.tsx"],
    }),
  );
  await writeFile(path.join(sdkSrc, "zgui-card.module.css"), ".card { display: flex; }\n");
  await writeFile(
    path.join(sdkSrc, "zgui-card.tsx"),
    'import styles from "./zgui-card.module.css";\nexport const Card = () => <box class={styles.card}><text>Card</text></box>;\n',
  );
  await writeFile(path.join(extraDir, "extra.module.css"), ".badge { padding: 4px; }\n");
  await writeFile(
    path.join(appDir, "src/main.tsx"),
    'import { renderApp, type NativeNode } from "@hewel/zgui";\nimport { Card } from "../../../packages/sdk/src/zgui-card.tsx";\nexport const hostApiVersion = 1;\nexport const mount = (root: NativeNode) => renderApp(() => <Card />, root);\n',
  );
  await writeFile(
    path.join(appDir, "src/broken-only-for-tsrs.tsx"),
    'const bad: number = "oops";\n',
  );

  const tc = (...extra) =>
    run([cli, "typecheck", "--project", project, ...extra], { cwd: ws, timeout: 30000 });
  await tc("--include", "plugins/*/src", "--types-only");
  assert.ok(
    existsSync(path.join(sdkSrc, "zgui-card.module.css.d.ts")) &&
      existsSync(path.join(extraDir, "extra.module.css.d.ts")),
  );
  await assert.rejects(tc(), /Type 'string' is not assignable to type 'number'/);
  await rm(path.join(appDir, "src/broken-only-for-tsrs.tsx"));
  await tc();
  await writeFile(
    path.join(sdkSrc, "zgui-card.tsx"),
    'import styles from "./zgui-card.module.css";\nexport const Card = () => <box class={styles.missingClass}><text>Card</text></box>;\n',
  );
  await assert.rejects(tc(), /missingClass/);
  await writeFile(path.join(sdkSrc, "zgui-card.module.css"), '@import "./other.css";\n');
  await assert.rejects(tc(), /@import/);
});
