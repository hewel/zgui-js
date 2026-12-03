import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { cp, mkdir, mkdtemp, readFile, rename, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { resolveApplication } from "../../packages/build/src/application.ts";
import { bundle, publishApplication, workspaceRoot } from "../../packages/build/src/build.ts";
import { ensureSdkPackagesBuilt } from "../../packages/build/src/internal.ts";
import { typecheckProject } from "../../packages/build/src/typecheck.ts";

const execute = promisify(execFile);
const cli = path.join(workspaceRoot, "packages/cli/src/cli.ts");
const strictConsumerOptions = { strict: true, noUncheckedIndexedAccess: true };

async function publicBuild(directory) {
  const modules = path.join(directory, "node_modules/@hewel");
  await mkdir(modules, { recursive: true });
  await symlink(
    path.join(workspaceRoot, "packages/build"),
    path.join(modules, "zgui-build"),
    "dir",
  );
  const consumer = path.join(directory, "build-consumer.mjs");
  await writeFile(consumer, `export * from "@hewel/zgui-build";\n`);
  return import(consumer);
}

async function externalApplication(t, prefix = path.join(os.tmpdir(), "zgui app ")) {
  const directory = await mkdtemp(prefix);
  t.after(() => rm(directory, { recursive: true, force: true }));
  await mkdir(path.join(directory, "src"));
  const modules = path.join(directory, "node_modules/@hewel");
  await mkdir(modules, { recursive: true });
  await symlink(path.join(workspaceRoot, "packages/ui"), path.join(modules, "zgui"), "dir");
  await symlink(
    path.join(workspaceRoot, "packages/services"),
    path.join(modules, "zgui-services"),
    "dir",
  );
  await writeFile(
    path.join(directory, "package.json"),
    JSON.stringify({ name: "@consumer/custom-app", type: "module" }),
  );
  await writeFile(
    path.join(directory, "tsconfig.json"),
    JSON.stringify({ extends: "@hewel/zgui/tsconfig.native.json", include: ["src"] }),
  );
  await writeFile(
    path.join(directory, "src/main.tsx"),
    `import { renderApp, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) { return renderApp(() => <text>External application</text>, root); }
`,
  );
  return directory;
}

test("the build package exposes only its programmatic API without SIGINT side effects", async t => {
  const directory = await mkdtemp(path.join(os.tmpdir(), "zgui-build-api-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const listeners = process.listeners("SIGINT");
  const api = await publicBuild(directory);
  assert.deepEqual(Object.keys(api).sort(), [
    "buildApplication",
    "devApplication",
    "packageApplication",
    "prepareNativeHost",
    "previewApplication",
    "probeNativeHost",
    "resolveApplication",
    "resolveNativeHost",
    "runNativeHost",
    "syncCssModuleTypes",
    "watchApplication",
  ]);
  assert.deepEqual(process.listeners("SIGINT"), listeners);
});

test("external consumers typecheck the source-linked build package without packing it", async t => {
  const directory = await mkdtemp(path.join(os.tmpdir(), "zgui-build-types-consumer-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const modules = path.join(directory, "node_modules/@hewel");
  await mkdir(modules, { recursive: true });
  await symlink(
    path.join(workspaceRoot, "packages/build"),
    path.join(modules, "zgui-build"),
    "dir",
  );
  await writeFile(path.join(directory, "package.json"), JSON.stringify({ type: "module" }));
  await writeFile(
    path.join(directory, "public-api.ts"),
    await readFile(path.join(workspaceRoot, "packages/build/tests/public-api.ts")),
  );
  const config = path.join(directory, "tsconfig.json");
  await writeFile(
    config,
    JSON.stringify({
      compilerOptions: {
        ...strictConsumerOptions,
        target: "ESNext",
        module: "ESNext",
        moduleResolution: "Bundler",
        types: [],
      },
      include: ["public-api.ts"],
    }),
  );
  typecheckProject(config);
});

test("external consumers typecheck all linked SDK entry points with exact optional properties", async t => {
  const directory = await externalApplication(t);
  await symlink(
    path.join(workspaceRoot, "packages/build"),
    path.join(directory, "node_modules/@hewel/zgui-build"),
    "dir",
  );
  await writeFile(
    path.join(directory, "src/build-api.ts"),
    `export { buildApplication } from "@hewel/zgui-build";\n`,
  );
  await writeFile(
    path.join(directory, "src/main.tsx"),
    `import { createSpring, Image, LayerSurface, renderApp, type Accessor, type NativeNode, type Spring } from "@hewel/zgui";
import { createElement } from "@hewel/zgui/renderer";
import { Button } from "@hewel/zgui/components";
import { CHECK, Icon } from "@hewel/zgui/icons";
import { createRouter, RouterProvider, Outlet, Link } from "@hewel/zgui/router";
import { getResolvedCapabilities } from "@hewel/zgui-services";

export function mount(root: NativeNode, maybeOutput: string | undefined) {
  const router = createRouter([{ path: "/", component: () => <Outlet /> }, { path: "/docs/:id" }] as const);
  void router.navigate("/docs/:id", { params: { id: "1" }, replace: undefined });
  void <RouterProvider router={router}><Link to="/docs/:id" params={{ id: "1" }} /></RouterProvider>;
  const label = getResolvedCapabilities().imagePrefixes[0] ?? "Available";
  const spring: Spring = createSpring(() => 1);
  const opacity: Accessor<number> = spring;
  const reset: (value: number) => void = spring.jump;
  reset(0);
  return renderApp(() => [
    createElement("text"),
    <box style={{ opacity: opacity() }} />,
    <LayerSurface name="bar" />,
    <LayerSurface name="bar" output={maybeOutput} />,
    Button({ children: Icon({ icon: CHECK, label }) }),
    <Image style={{ "object-fit": "cover", "object-position": "center top" }} />,
    <Image style={{ objectFit: "contain", objectPosition: "50% 50%" }} />,
  ], root);
}
`,
  );
  const config = path.join(directory, "tsconfig.json");
  await writeFile(
    config,
    JSON.stringify({
      extends: "@hewel/zgui/tsconfig.native.json",
      compilerOptions: {
        ...strictConsumerOptions,
        exactOptionalPropertyTypes: true,
        skipLibCheck: true,
        types: [],
      },
      include: ["src"],
    }),
  );
  typecheckProject(config);
});

test("application-local build supports directories outside the workspace with spaces", async t => {
  const directory = await externalApplication(t);
  const { stdout } = await execute(process.execPath, [cli, "build"], {
    cwd: directory,
    timeout: 30000,
  });
  const manifest = JSON.parse(await readFile(path.join(directory, "dist/manifest.json"), "utf8"));
  assert.equal(manifest.id, "dev.example.custom-app");
  assert.equal(manifest.schemaVersion, 2);
  assert.deepEqual(manifest.styles, ["app.css"]);
  assert.deepEqual(manifest.fonts, []);
  assert.equal(manifest.styleSystem.name, "lightningcss");
  assert.equal(manifest.styleSystem.profile, "lightningcss-v1");
  assert.match(manifest.styleSystem.configDigest, /^sha256:[a-f0-9]{64}$/);
  assert.equal(manifest.artifactDigests["style-origins.json"], undefined);
  assert.ok(manifest.artifactDigests["build-info.json"]);
  assert.match(stdout, new RegExp(manifest.buildId));
  assert.match(
    await readFile(path.join(directory, "dist/app.mjs"), "utf8"),
    /External application/,
  );
  assert.equal(Object.hasOwn(manifest, "capabilities"), false);
});

test("build provenance reports the Solid packages bundled from the consumer", async t => {
  const directory = await externalApplication(t);
  const modules = path.join(directory, "node_modules");
  const ui = path.join(modules, "@hewel/zgui");
  const sdk = path.join(workspaceRoot, "packages/ui");
  await ensureSdkPackagesBuilt(workspaceRoot);
  await rm(ui);
  await mkdir(ui);
  await cp(path.join(sdk, "dist"), path.join(ui, "dist"), { recursive: true });
  for (const filename of ["package.json", "tsconfig.native.json"]) {
    await cp(path.join(sdk, filename), path.join(ui, filename));
  }

  const sdkRequire = createRequire(path.join(sdk, "package.json"));
  const solidRequire = createRequire(sdkRequire.resolve("solid-js/package.json"));
  const versions = {
    "solid-js": "2.0.81",
    "@solidjs/universal": "2.0.82",
    "@solidjs/signals": "2.0.83",
  };
  for (const [name, version] of Object.entries(versions)) {
    const resolve = name === "@solidjs/signals" ? solidRequire : sdkRequire;
    const installed = path.join(modules, name);
    await mkdir(path.dirname(installed), { recursive: true });
    await cp(path.dirname(resolve.resolve(`${name}/package.json`)), installed, { recursive: true });
    const filename = path.join(installed, "package.json");
    await writeFile(
      filename,
      JSON.stringify({ ...JSON.parse(await readFile(filename, "utf8")), version }),
    );
  }

  const result = await bundle(path.join(directory, "src/main.tsx"), { appDirectory: directory });
  const { dist } = await publishApplication("custom-app", result, {
    root: workspaceRoot,
    appDirectory: directory,
  });
  const { packages } = JSON.parse(await readFile(path.join(dist, "build-info.json"), "utf8"));
  for (const [name, version] of Object.entries(versions)) {
    assert.equal(packages[name], version, name);
  }
});

test("capability watches follow dangling links, atomic target replacements, and retargeting", async t => {
  const appDirectory = await externalApplication(t);
  const directory = await mkdtemp(path.join(os.tmpdir(), "zgui-capability-links-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const capabilitiesFile = path.join(directory, "composed.json");
  const first = path.join(directory, "first", "capabilities.json");
  const second = path.join(directory, "second", "other.json");
  for (const target of [first, second]) await mkdir(path.dirname(target));
  const link = target => symlink(path.relative(directory, target), capabilitiesFile);
  const update = async (target, name) => {
    await writeFile(`${target}.tmp`, JSON.stringify({ namedSockets: [name] }));
    await rename(`${target}.tmp`, target);
  };
  await link(first);
  const { watchApplication } = await publicBuild(appDirectory);
  let next = Promise.withResolvers();
  const missing = assert.rejects(next.promise, /capabilitiesFile.*ENOENT/);
  const watcher = watchApplication("custom-app", {
    appDirectory,
    capabilitiesFile,
    onSuccess: result => next.resolve(result),
    onError: error => next.reject(error),
  });
  t.after(() => watcher.close());
  try {
    await missing;
    const expectSockets = async (name, change) => {
      next = Promise.withResolvers();
      await change();
      assert.deepEqual((await next.promise).manifest.capabilities, { namedSockets: [name] });
    };
    await expectSockets("created", () => update(first, "created"));
    await expectSockets("replaced", () => update(first, "replaced"));
    await update(second, "retargeted");
    await expectSockets("retargeted", async () => {
      await symlink(path.relative(directory, second), `${capabilitiesFile}.tmp`);
      await rename(`${capabilitiesFile}.tmp`, capabilitiesFile);
    });
    next = Promise.withResolvers();
    const removed = assert.rejects(next.promise, /capabilitiesFile.*ENOENT/);
    await rm(second);
    await removed;
    await expectSockets("restored", () => update(second, "restored"));
  } finally {
    await watcher.close();
  }
});

test("explicit missing application paths never select a repository example", async t => {
  const directory = await externalApplication(t);
  await assert.rejects(
    resolveApplication("./counter", { cwd: directory }),
    /Cannot open application directory/,
  );
  const selected = await resolveApplication(directory, { cwd: workspaceRoot });
  assert.equal(selected.appDirectory, directory);
  assert.equal(selected.app, "custom-app");
});

test(
  "preview preserves Cargo failures and repeated interrupts wait for child cleanup",
  { timeout: 30000 },
  async t => {
    const directory = await externalApplication(t);
    const bin = path.join(directory, "bin");
    await mkdir(bin);
    const cargo = path.join(bin, "cargo");
    const env = { ...process.env, PATH: `${bin}${path.delimiter}${process.env.PATH}` };
    await writeFile(cargo, `#!${process.execPath}\nprocess.exit(101);\n`, { mode: 0o755 });
    await assert.rejects(
      execute(process.execPath, [cli, "preview"], { cwd: directory, env }),
      error => error.code === 101,
    );

    await writeFile(
      cargo,
      `#!${process.execPath}
process.on('SIGINT', () => console.log('cargo-stopping'));
process.on('SIGTERM', () => console.log('cargo-stopping'));
setInterval(() => {}, 1000);
console.log('cargo-ready ' + process.pid);
`,
    );
    const child = spawn(process.execPath, [cli, "preview"], {
      cwd: directory,
      env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let log = "";
    let cargoPid;
    const completion = new Promise(resolve =>
      child.once("close", (code, signal) => resolve({ code, signal })),
    );
    t.after(async () => {
      if (cargoPid) {
        try {
          process.kill(-cargoPid, "SIGKILL");
        } catch (error) {
          if (error.code !== "ESRCH") throw error;
        }
      }
      child.kill("SIGKILL");
      await completion;
    });
    child.stderr.on("data", chunk => {
      log += chunk;
    });
    const waitFor = pattern =>
      new Promise((resolve, reject) => {
        const check = () => {
          const match = log.match(pattern);
          if (match) {
            cleanup();
            resolve(match);
          }
        };
        const stopped = () => {
          cleanup();
          reject(new Error(`Preview exited before ${pattern}: ${log}`));
        };
        const cleanup = () => {
          child.stderr.off("data", check);
          child.off("close", stopped);
        };
        child.stderr.on("data", check);
        child.once("close", stopped);
        check();
      });
    cargoPid = Number((await waitFor(/cargo-ready (\d+)/))[1]);
    child.kill("SIGINT");
    await waitFor(/cargo-stopping/);
    child.kill("SIGINT");
    assert.deepEqual(await completion, { code: 130, signal: null });
    assert.throws(() => process.kill(cargoPid, 0), { code: "ESRCH" });
  },
);
