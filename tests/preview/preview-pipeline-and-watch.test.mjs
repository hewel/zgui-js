import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { watch } from "node:fs";
import {
  access,
  copyFile,
  cp,
  mkdir,
  readdir,
  readFile,
  realpath,
  symlink,
  unlink,
  writeFile,
} from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import { buildApplication } from "../../packages/build/src/build.ts";
import { activatePublication, publishBuildStatus } from "../../packages/build/src/publication.ts";
import { watchApplication } from "../../packages/build/src/watch.ts";
import {
  buildFixtureApp,
  createTempWorkspace,
  defaultProfile,
  emptyFixture,
  emptyResources,
  functionalProfile,
  getNode,
  nativeHostBinary,
  pixelAt,
  readFrame,
  readMetrics,
  readPng,
  readTree,
  runHost,
  runPreview,
  runScenario,
  workspaceRoot,
  writeJson,
  writeScenario,
} from "./harness.mjs";

const previewCheckScript = path.join(workspaceRoot, "packages/build/src/preview-check.ts");
const counterBaseline = path.join(workspaceRoot, "preview/baselines/counter");
const strictPolicy = path.join(workspaceRoot, "preview/comparison/strict.json");
const wallStaticProfile = path.join(workspaceRoot, "preview/profiles/wall-static.json");
const skipHardwareBaseline = process.env.ZGUI_CI_SKIP_HARDWARE_BASELINE === "1";

const NO_GRAPHICS_ENV = {
  ...process.env,
  VK_DRIVER_FILES: "/nonexistent/preview-no-vulkan.json",
  VK_ICD_FILENAMES: "/nonexistent/preview-no-vulkan.json",
  WAYLAND_DISPLAY: "preview-no-wayland",
};

const readJson = async file => JSON.parse(await readFile(file, "utf8"));
const saveJson = (file, value) => writeFile(file, `${JSON.stringify(value)}\n`);
const readJsonLines = async file =>
  (await readFile(file, "utf8")).trim().split("\n").map(JSON.parse);
const sha256Digest = bytes => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
const fileDigest = async file => sha256Digest(await readFile(file));

async function withTemp(t, prefix) {
  const temp = await createTempWorkspace(prefix);
  t.after(() => temp.cleanup());
  return temp.dir;
}

function runNativePreview(
  args,
  { env = process.env, timeout = 30000, expectSuccess = false } = {},
) {
  const proc = runHost(["preview", ...args], { env, timeout });
  assert.ifError(proc.error);
  assert.equal(proc.signal, null, proc.stderr);
  const result = JSON.parse(proc.stdout);
  assert.equal(proc.status, result.exitCode, proc.stderr);
  if (expectSuccess) assert.equal(result.exitCode, 0, `${proc.stdout}\n${proc.stderr}`);
  return { proc, result };
}

async function runCompare(actual, out, reviewed = counterBaseline, policy = strictPolicy) {
  // Saved comparisons must not initialize a graphics backend or connect to Wayland.
  const { proc, result } = runNativePreview(
    ["compare", "--baseline", reviewed, "--actual", actual, "--policy", policy, "--out", out],
    { env: NO_GRAPHICS_ENV, timeout: 15000 },
  );
  assert.ok(Buffer.byteLength(proc.stdout) <= 8192);
  assert.deepEqual(await readJson(path.join(out, "result.json")), result);
  return result;
}

function runGate(args, env = process.env) {
  const child = spawnSync(process.execPath, [previewCheckScript, ...args], {
    cwd: workspaceRoot,
    env,
    encoding: "utf8",
    timeout: 60000,
    maxBuffer: 1024 * 1024,
  });
  assert.ifError(child.error);
  assert.equal(child.signal, null, child.stderr);
  assert.ok(Buffer.byteLength(child.stdout) <= 8192, "gate summary exceeds 8 KiB");
  assert.equal(child.stdout.trim().split("\n").length, 1, "stdout must contain one JSON result");
  const result = JSON.parse(child.stdout);
  assert.equal(child.status, result.exitCode, child.stderr);
  return { child, result };
}

async function writeReviewedBaseline(
  dir,
  { runDir, copyRun = false, buildId, by, summary, captures },
) {
  await mkdir(dir, { recursive: true });
  const runTarget = path.join(dir, "run");
  if (copyRun) await cp(runDir, runTarget, { recursive: true });
  const policyPath = path.join(dir, "policy.json");
  await copyFile(strictPolicy, policyPath);
  await writeJson(path.join(dir, "baseline.json"), {
    schemaVersion: 1,
    run: "run",
    artifactsDigest: await fileDigest(path.join(copyRun ? runDir : runTarget, "artifacts.json")),
    policyDigest: await fileDigest(policyPath),
    review: { by, at: "isolated-test-fixture", summary, buildId, captures },
  });
  return { baselineDir: dir, policyPath };
}

async function rehashRun(runDir) {
  const manifest = await readJson(path.join(runDir, "artifacts.json"));
  for (const entry of manifest.artifacts) {
    const bytes = await readFile(path.join(runDir, entry.path));
    entry.bytes = bytes.length;
    entry.digest = sha256Digest(bytes);
  }
  await saveJson(path.join(runDir, "artifacts.json"), manifest);
}

async function mutateFrames(runDir, ids, fn) {
  for (const id of ids) {
    const file = path.join(runDir, `captures/${id}.frame.json`);
    const frame = await readJson(file);
    fn(frame, id);
    await saveJson(file, frame);
  }
  await rehashRun(runDir);
}

async function writePolicyFixture(dir, mutate) {
  await cp(counterBaseline, dir, { recursive: true });
  const policy = await readJson(strictPolicy);
  mutate(policy);
  const bytes = Buffer.from(`${JSON.stringify(policy)}\n`);
  const policyPath = path.join(dir, "policy.json");
  await writeFile(policyPath, bytes);
  const review = await readJson(path.join(dir, "baseline.json"));
  review.policyDigest = sha256Digest(bytes);
  review.review.by = "comparison-regression-test";
  review.review.summary =
    "Isolated explicit policy fixture; never updates the production baseline.";
  await saveJson(path.join(dir, "baseline.json"), review);
  return { root: dir, policy: policyPath };
}

function assertRgba(actual, expected, tolerance = 0) {
  assert.ok(
    actual.every((ch, i) => Math.abs(ch - expected[i]) <= tolerance),
    `expected ${expected} ±${tolerance}, got ${actual}`,
  );
}

let sharedWork;
let baseProfile;
let transparentProfile;
let transparentMainBundle;
let surfaceConfigBundle;
let finalInputBundle;

async function writeAlphaProfile(dir, name, { opaque = false, background = "#00000000" } = {}) {
  const file = path.join(dir, `${name}.json`);
  const manifest = path.resolve(path.dirname(defaultProfile), baseProfile.fonts.manifest);
  await writeJson(file, {
    ...baseProfile,
    pureShell: false,
    fonts: { ...baseProfile.fonts, manifest: path.relative(dir, manifest) },
    surface: { ...baseProfile.surface, width: 120, height: 80, scale: 1, opaque, background },
  });
  return file;
}

before(async () => {
  sharedWork = await createTempWorkspace("preview-pipeline-shared-");
  baseProfile = await readJson(defaultProfile);
  transparentProfile = await writeAlphaProfile(sharedWork.dir, "transparent");
  transparentMainBundle = await buildFixtureApp(
    path.join(sharedWork.dir, "transparent-main"),
    "transparent-main",
    `import { renderApp, type NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return renderApp(() => <box>
        <box style="display: block; position: fixed; left: 20px; top: 10px; width: 30px; height: 30px; background: rgba(204, 102, 51, 0.5)" />
        <box style="display: block; position: fixed; left: 60px; top: 10px; width: 30px; height: 30px; background: #123456" />
      </box>, root);
    }\n`,
    { rawSource: true },
  );
  surfaceConfigBundle = await buildFixtureApp(
    path.join(sharedWork.dir, "surface-configuration"),
    "surface-configuration",
    `import { Button, renderApp, type NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode): () => void {
      return renderApp(() => <Button testId="trip" style={{ width: "100px", height: "40px" }} onClick={() => { throw new Error("configuration-action-dispatched"); }}>Trip</Button>, root);
    }\n`,
    { rawSource: true },
  );
  finalInputBundle = await buildFixtureApp(
    path.join(sharedWork.dir, "final-input"),
    "final-input",
    `import { Button, TextField, renderApp, type NativeNode } from "@hewel/zgui";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode): () => void {
      return renderApp(() => <column>
        <Button testId="pointer" onClick={() => { throw new Error("final-pointer-dispatched"); }}>Pointer</Button>
        <Button testId="keyboard" onKeyDown={() => { throw new Error("final-key-dispatched"); }}>Keyboard</Button>
        <TextField testId="text" style={{ width: "200px", height: "32px" }} onInput={() => { throw new Error("final-text-dispatched"); }} />
      </column>, root);
    }\n`,
    { rawSource: true },
  );
});

after(async () => {
  await sharedWork?.cleanup();
});

// --- Section A: CI preview-check gate ---

test(
  "CI preview gate runs counter then compares the reviewed baseline",
  { skip: skipHardwareBaseline, timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-ci-");
    const out = path.join(dir, "gate");
    const { child, result } = runGate(["--out", out]);
    assert.equal(child.status, 0, `${child.stdout}\n${child.stderr}`);
    assert.equal(result.status, "passed");
    assert.equal(result.stage, "compare");
    assert.equal(result.run.exitCode, 0);
    assert.equal(result.comparison.exitCode, 0);
    assert.equal(result.firstError, null);
    assert.deepEqual(await readJson(path.join(out, "result.json")), result);

    const run = await readJson(path.join(out, "actual/result.json"));
    assert.equal(run.command, "run");
    assert.equal(run.status, "passed");
    assert.equal(run.captureCount, 2);
    assert.equal(run.assertions.failed, 0);
    assert.ok(run.assertions.passed > 0);
    const comparison = await readJson(path.join(out, "comparison/result.json"));
    assert.equal(comparison.command, "compare");
    assert.equal(comparison.status, "passed");
    assert.equal(comparison.exitCode, 0);
    await readFile(path.join(out, "comparison/report.json"));
    for (const cap of ["initial", "after-increment"]) {
      const image = await readFile(path.join(out, `actual/captures/${cap}.png`));
      assert.deepEqual(image.subarray(0, 8), Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]));
      await readJson(path.join(out, `actual/captures/${cap}.frame.json`));
      await readJson(path.join(out, `actual/captures/${cap}.tree.json`));
    }
  },
);

test("CI preview gate enforces exit 7 (Vulkan), exit 8 (output I/O & symlinks), and exit 2 (bad args)", async t => {
  const dir = await withTemp(t, "preview-ci-errors-");
  const expectGateFail = (args, { status, code, stage, env }) => {
    const { child, result } = runGate(args, env);
    assert.equal(child.status, status, `${child.stdout}\n${child.stderr}`);
    assert.equal(result.firstError.code, code);
    if (stage) assert.equal(result.stage, stage);
    assert.equal(result.comparison, null);
    if (status !== 7) assert.equal(result.run, null);
    return result;
  };

  // 1. Unavailable Vulkan fails with exit 7 and never compares.
  const noGfxOut = path.join(dir, "no-graphics");
  const missingDriver = path.join(dir, "unavailable-vulkan-driver.json");
  const noGfx = expectGateFail(["--out", noGfxOut], {
    status: 7,
    code: "E_GRAPHICS_UNAVAILABLE",
    stage: "run",
    env: {
      ...process.env,
      ZGUI_BACKENDS: "vulkan",
      VK_DRIVER_FILES: missingDriver,
      VK_ICD_FILENAMES: missingDriver,
    },
  });
  assert.equal(noGfx.status, "failed");
  assert.equal(noGfx.run.exitCode, 7);
  await assert.rejects(access(path.join(noGfxOut, "comparison")), { code: "ENOENT" });
  assert.deepEqual(await readJson(path.join(noGfxOut, "result.json")), noGfx);
  const noGfxRun = await readJson(path.join(noGfxOut, "actual/result.json"));
  assert.equal(noGfxRun.exitCode, 7);
  assert.equal(noGfxRun.firstError.code, "E_GRAPHICS_UNAVAILABLE");
  assert.deepEqual(await readJson(path.join(noGfxOut, "run.stdout.json")), noGfxRun);

  // 2. Output creation blocker fails with exit 8 without touching blocker file.
  const blocker = path.join(dir, "not-a-directory");
  await writeFile(blocker, "preserve this output blocker\n");
  const blocked = expectGateFail(["--out", path.join(blocker, "gate")], {
    status: 8,
    code: "E_OUTPUT_IO",
    stage: "setup",
  });
  assert.equal(blocked.status, "failed");
  assert.equal(await readFile(blocker, "utf8"), "preserve this output blocker\n");

  // 3. Existing dirs and symlinks are rejected with exit 8 without changing contents.
  const [empty, used, linked] = ["empty", "used", "linked"].map(n => path.join(dir, n));
  await mkdir(empty);
  await mkdir(used);
  await writeFile(path.join(used, "result.json"), "existing evidence\n");
  await symlink(used, linked);
  for (const out of [empty, used, linked]) {
    expectGateFail(["--out", out], { status: 8, code: "E_OUTPUT_IO" });
  }
  assert.equal(await readFile(path.join(used, "result.json"), "utf8"), "existing evidence\n");
  await assert.rejects(access(path.join(empty, "result.json")), { code: "ENOENT" });
  await assert.rejects(access(path.join(used, "actual")), { code: "ENOENT" });

  // 4. Malformed CLI arguments fail with exit 2 before claiming output.
  const unclaimed = path.join(dir, "unclaimed");
  for (const args of [
    [],
    ["--out"],
    ["--unknown", unclaimed],
    ["--out", unclaimed, "--out", unclaimed],
    ["--out", unclaimed, "--policy"],
    ["--out", unclaimed, "--baseline", ""],
  ]) {
    expectGateFail(args, { status: 2, code: "E_SCHEMA" });
  }
  await assert.rejects(access(unclaimed), { code: "ENOENT" });
});

// --- Section B: Offline preview compare (all 10 integrity, compatibility, mask, policy & FIFO checks) ---

async function copyAndCompare(
  dir,
  name,
  prepare,
  reviewed = counterBaseline,
  policy = strictPolicy,
) {
  const actual = path.join(dir, `actual-${name}`);
  const out = path.join(dir, `out-${name}`);
  await cp(path.join(counterBaseline, "run"), actual, { recursive: true });
  if (prepare) await prepare(actual);
  const result = await runCompare(actual, out, reviewed, policy);
  return { actual, out, result };
}

test("preview compare passes identical captures offline and rejects corrupt, missing-extent, or FIFO artifacts", async t => {
  const dir = await withTemp(t, "preview-compare-io-");

  const { result: exact } = await copyAndCompare(dir, "exact");
  assert.equal(exact.exitCode, 0, JSON.stringify(exact));
  assert.equal(exact.scope, "all");
  assert.equal(exact.captures.compared, 2);
  assert.equal(exact.captures.different, 0);

  const { result: corrupt } = await copyAndCompare(dir, "corrupt", actual =>
    writeFile(path.join(actual, "steps.jsonl"), "corrupted trace\n"),
  );
  assert.equal(corrupt.exitCode, 8);
  assert.equal(corrupt.firstError.code, "E_OUTPUT_IO");

  const { result: noExtent } = await copyAndCompare(dir, "no-extent", actual =>
    mutateFrames(actual, ["initial"], frame => {
      delete frame.physicalWidth;
    }),
  );
  assert.equal(noExtent.exitCode, 8);
  assert.equal(noExtent.firstError.code, "E_OUTPUT_IO");

  const { result: fifoRes } = await copyAndCompare(dir, "fifo", async actual => {
    const file = path.join(actual, "inputs/profile.json");
    await unlink(file);
    const fifo = spawnSync("mkfifo", [file], { encoding: "utf8" });
    assert.equal(fifo.status, 0, fifo.stderr);
  });
  assert.equal(fifoRes.exitCode, 8);
});

test("preview compare reports structured incompatibility for missing captures, driver mismatch, and missing readiness", async t => {
  const dir = await withTemp(t, "preview-compare-compat-");

  const missing = await copyAndCompare(dir, "missing", async actual => {
    const manifest = await readJson(path.join(actual, "artifacts.json"));
    const removed = manifest.artifacts.filter(e => e.path.startsWith("captures/after-increment."));
    for (const entry of removed) await unlink(path.join(actual, entry.path));
    manifest.artifacts = manifest.artifacts.filter(e => !removed.includes(e));
    await saveJson(path.join(actual, "artifacts.json"), manifest);
    const terminal = await readJson(path.join(actual, "result.json"));
    terminal.captureCount = 1;
    await saveJson(path.join(actual, "result.json"), terminal);
    await rehashRun(actual);
  });
  assert.equal(missing.result.exitCode, 2);
  assert.equal(missing.result.firstError.code, "E_BASELINE_INCOMPATIBLE");
  const missingReport = await readJson(path.join(missing.out, "report.json"));
  assert.ok(
    missingReport.compatibilityIssues.some(
      i => i.field === "captureSet" && i.missing.some(k => k.captureId === "after-increment"),
    ),
  );

  const driver = await copyAndCompare(dir, "driver", async actual => {
    const graphics = await readJson(path.join(actual, "graphics.json"));
    graphics.driverInfo = "different reviewed driver environment";
    await saveJson(path.join(actual, "graphics.json"), graphics);
    await mutateFrames(actual, ["initial", "after-increment"], frame => {
      frame.renderer = graphics;
    });
  });
  assert.equal(driver.result.exitCode, 2);
  assert.equal(driver.result.captures.compared, 0);
  for (const cap of (await readJson(path.join(driver.out, "report.json"))).captures) {
    assert.equal(cap.status, "incompatible");
    assert.equal(cap.metrics, null);
    const id = cap.capture.captureId;
    assert.deepEqual(
      await readFile(path.join(driver.out, cap.artifacts.actual)),
      await readFile(path.join(driver.actual, `captures/${id}.png`)),
    );
    assert.deepEqual(
      await readFile(path.join(driver.out, cap.artifacts.baseline)),
      await readFile(path.join(counterBaseline, `run/captures/${id}.png`)),
    );
  }

  const noReady = await copyAndCompare(dir, "no-ready", actual =>
    mutateFrames(actual, ["initial", "after-increment"], frame => {
      delete frame.readiness;
    }),
  );
  assert.equal(noReady.result.exitCode, 2);
  assert.equal(noReady.result.firstError.code, "E_BASELINE_INCOMPATIBLE");
  assert.equal(noReady.result.captures.compared, 0);
  for (const cap of (await readJson(path.join(noReady.out, "report.json"))).captures) {
    assert.equal(cap.status, "incompatible");
  }
});

test("preview compare enforces subset PNG validation, whole-image mask rejection, and policy review binding", async t => {
  const dir = await withTemp(t, "preview-compare-policy-");

  const subsetRev = await writePolicyFixture(path.join(dir, "rev-subset"), policy => {
    policy.captureSet = {
      mode: "subset",
      captures: [{ captureId: "initial", surface: "main" }],
      reason: "Exercise the explicitly selected initial state.",
    };
  });
  const subsetOk = await copyAndCompare(dir, "subset", null, subsetRev.root, subsetRev.policy);
  assert.equal(subsetOk.result.exitCode, 0, JSON.stringify(subsetOk.result));
  assert.equal(subsetOk.result.scope, "subset");
  assert.equal(subsetOk.result.captures.compared, 1);
  assert.equal(subsetOk.result.captures.excludedActual, 1);

  const pngPath = path.join(subsetOk.actual, "captures/after-increment.png");
  const truncated = (await readFile(pngPath)).subarray(0, 32);
  await writeFile(pngPath, truncated);
  await mutateFrames(subsetOk.actual, ["after-increment"], frame => {
    frame.pngDigest = sha256Digest(truncated);
  });
  const subsetBad = await runCompare(
    subsetOk.actual,
    path.join(dir, "out-subset-bad"),
    subsetRev.root,
    subsetRev.policy,
  );
  assert.notEqual(subsetBad.exitCode, 0, "inventory hash cannot certify a truncated excluded PNG");

  const initialFrame = await readJson(
    path.join(counterBaseline, "run/captures/initial.frame.json"),
  );
  const maskRev = await writePolicyFixture(path.join(dir, "rev-mask"), policy => {
    policy.masks = [
      {
        captureId: "initial",
        surface: "main",
        rect: {
          x: 0,
          y: 0,
          width: initialFrame.physicalWidth,
          height: initialFrame.physicalHeight,
        },
        reason: "Deliberately invalid whole-image mask regression.",
      },
    ];
  });
  const maskRes = await copyAndCompare(dir, "mask", null, maskRev.root, maskRev.policy);
  assert.equal(maskRes.result.exitCode, 2);
  assert.equal(maskRes.result.firstError.code, "E_SCHEMA");

  const weakened = await readJson(strictPolicy);
  Object.assign(weakened, {
    mode: "tolerant",
    thresholds: { channel: 1, maxChangedPixels: 0, maxChangedRatio: 0 },
    reviewReason: "Not bound by the existing baseline review.",
  });
  const weakenedPath = path.join(dir, "unreviewed.json");
  await saveJson(weakenedPath, weakened);
  const policyRes = await copyAndCompare(dir, "policy", null, counterBaseline, weakenedPath);
  assert.equal(policyRes.result.exitCode, 2);
  assert.equal(policyRes.result.firstError.code, "E_BASELINE_INCOMPATIBLE");
  assert.equal(policyRes.result.captures.compared, 0);
});

// --- Section C: Allowed pending image capture ---

test(
  "explicitly allowed pending native image remains a valid comparison capture",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-allowed-image-");
    const redPng = await readFile(
      path.join(workspaceRoot, "vendor/zgui-runtime/tests/fixtures/red2x2.png"),
    );
    const bundle = await buildFixtureApp(
      path.join(dir, "app"),
      "allowed-image-regression",
      `import { Image, type NativeNode } from "@hewel/zgui";
    import { render } from "@hewel/zgui/renderer";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      return render(() => <Image src="assets/red.png" style={{ width: "64px", height: "16px" }} />, root);
    }\n`,
      { rawSource: true, assets: { "red.png": redPng } },
    );

    const { result, out: actual } = await runScenario({
      projectDir: dir,
      bundle,
      name: "allowed-image",
      out: path.join(dir, "actual"),
      requiredCapabilities: ["pixels", "virtual-time", "assets.native-readiness"],
      steps: [
        {
          id: "pending",
          op: "capture",
          captureId: "pending",
          requiredFrameTimeUs: 0,
          allowedPendingAssets: ["image-1"],
        },
      ],
    });
    const frame = await readFrame(actual, "pending");
    assert.ok(frame.resources.pendingIds.length > 0, "requires an actual pending native image");
    assert.equal(frame.resources.requiredAssetsReady, true);

    const { baselineDir, policyPath } = await writeReviewedBaseline(path.join(dir, "reviewed"), {
      runDir: actual,
      copyRun: true,
      buildId: result.build.buildId,
      by: "allowed-image-regression-test",
      summary: "Real native pending resource explicitly allowed by the capture step.",
      captures: [{ captureId: "pending", surface: "main" }],
    });
    const compared = await runCompare(
      actual,
      path.join(dir, "comparison"),
      baselineDir,
      policyPath,
    );
    assert.equal(compared.exitCode, 0, JSON.stringify(compared));
    assert.equal(compared.captures.compared, 1);
    assert.equal(compared.captures.different, 0);
  },
);

// --- Section D: Doctor alpha calibration, graphics unavailable, and opaque-vs-transparent compare ---

test("doctor validates raw/PNG alpha and ZGUI_BACKENDS=none disables pixel and transparent capabilities", async t => {
  const dir = await withTemp(t, "preview-doctor-alpha-");
  const tinted = await writeAlphaProfile(dir, "tinted", { background: "#11223380" });
  for (const [name, file, rawRoot, pngRoot, rawSwatch, pngSwatch, tol] of [
    [
      "clear",
      transparentProfile,
      [0, 0, 0, 0],
      [0, 0, 0, 0],
      [128, 0, 0, 128],
      [255, 0, 0, 128],
      0,
    ],
    [
      "tinted",
      tinted,
      [9, 17, 26, 128],
      [17, 34, 51, 128],
      [132, 9, 13, 192],
      [175, 11, 17, 192],
      1,
    ],
  ]) {
    const out = path.join(dir, `doctor-${name}`);
    const { result } = runNativePreview(["doctor", "--profile", file, "--out", out]);
    assert.equal(result.status, "passed", JSON.stringify(result));
    assert.equal(result.capabilities["capture.transparent"], true);
    assert.equal(result.graphics.alphaMode, "PreMultiplied");
    assert.equal(result.graphics.compositorTransparencyValidated, false);
    const frame = await readJson(path.join(out, "calibration.frame.json"));
    const image = await readPng(path.join(out, "calibration.png"));
    for (const checks of [frame.checks, frame.oddWidthChecks]) {
      assertRgba(checks.transparent.root.premultipliedRgba, rawRoot, tol);
      assertRgba(checks.transparent.halfRedOverRoot.premultipliedRgba, rawSwatch, 1);
    }
    assertRgba(pixelAt(image, 45, 70), pngRoot, tol * 2);
    assertRgba(pixelAt(image, 75, 70), pngSwatch, 2);
  }

  const scenario = path.join(dir, "no-graphics.json");
  await writeScenario(
    scenario,
    "no-graphics",
    [{ id: "main", op: "capture", captureId: "main", surface: "main" }],
    ["pixels", "capture.transparent"],
  );
  const env = { ...process.env, ZGUI_BACKENDS: "none" };
  const noGfxOut = path.join(dir, "no-graphics");
  const { result: run } = runNativePreview(
    [
      "run",
      "--bundle",
      transparentMainBundle,
      "--profile",
      transparentProfile,
      "--fixture",
      emptyFixture,
      "--scenario",
      scenario,
      "--out",
      noGfxOut,
    ],
    { env },
  );
  const { result: doctor } = runNativePreview(["doctor", "--profile", transparentProfile], { env });
  for (const res of [run, doctor]) {
    assert.equal(res.exitCode, 7, JSON.stringify(res));
    assert.equal(res.firstError.code, "E_GRAPHICS_UNAVAILABLE");
  }
  const environment = await readJson(path.join(noGfxOut, "environment.json"));
  for (const { capabilities } of [environment, doctor]) {
    assert.equal(capabilities?.pixels, false);
    assert.equal(capabilities?.["capture.transparent"], false);
  }
});

test("compare rejects opaque and transparent captures of the same scenario", async t => {
  const dir = await withTemp(t, "preview-alpha-compat-");
  const opaqueProfile = await writeAlphaProfile(dir, "opaque", {
    opaque: true,
    background: "#000000ff",
  });
  const reviewed = path.join(dir, "reviewed");
  await mkdir(reviewed);
  const runAlpha = (name, profile, out) =>
    runScenario({
      projectDir: dir,
      bundle: transparentMainBundle,
      name,
      id: "alpha",
      profile,
      out,
      requiredCapabilities: ["pixels", "capture.transparent"],
      steps: [{ id: "main", op: "capture", captureId: "main", surface: "main" }],
    });
  const baseline = await runAlpha("baseline", opaqueProfile, path.join(reviewed, "run"));
  const actual = await runAlpha("actual", transparentProfile);
  const { baselineDir, policyPath } = await writeReviewedBaseline(reviewed, {
    runDir: baseline.out,
    buildId: baseline.result.build.buildId,
    by: "transparent-capture-test",
    summary: "Review an opaque capture for alpha compatibility.",
    captures: [{ captureId: "main", surface: "main" }],
  });
  const out = path.join(dir, "compare");
  const result = await runCompare(actual.out, out, baselineDir, policyPath);
  assert.equal(result.firstError?.code, "E_BASELINE_INCOMPATIBLE", JSON.stringify(result));
  assert.equal(result.captures.compared, 0);
  assert.ok(
    (await readJson(path.join(out, "report.json"))).compatibilityIssues.some(
      i => i.field === "renderer.alphaMode",
    ),
  );
});

// --- Section E: Memory budgets ---

const MiB = 1024 * 1024;
const allocationBytes = 8 * MiB;
const smallBudget = 4 * MiB;
const roomyBudget = 16 * MiB;
const budgetEntry = `import { renderApp, type NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) { return renderApp(() => <App />, root); }\n`;
const buildBudgetApp = (dir, name, source) =>
  buildFixtureApp(path.join(dir, name), name, budgetEntry + source, { rawSource: true });
const runBudget = (bundle, scenario, out, opts) =>
  runPreview({
    profile: functionalProfile,
    width: 320,
    height: 200,
    scale: 1,
    bundle,
    scenario,
    out,
    ...opts,
  });

test(
  "memory budgets gate transient JS heap peaks, post-dispose global leaks, and rejected reload candidates",
  { timeout: 90000 },
  async t => {
    const dir = await withTemp(t, "preview-memory-budgets-");
    const tickScenario = path.join(dir, "tick.json");
    await writeScenario(
      tickScenario,
      "heap-tick",
      [{ id: "run", op: "clock.advance", byMs: 10 }],
      ["virtual-time"],
    );

    // 1. Transient peak allocation released in microtask within a single checkpoint.
    const peakBundle = await buildBudgetApp(
      dir,
      "heap-peak",
      `function App() {
      let buffer: Uint8Array | null = null;
      setTimeout(() => {
        buffer = new Uint8Array(${allocationBytes});
        queueMicrotask(() => { if (buffer?.byteLength !== ${allocationBytes}) throw new Error("missing allocation"); buffer = null; });
      }, 10);
      return <text>Transient heap</text>;
    }`,
    );
    const peakOver = await runBudget(peakBundle, tickScenario, path.join(dir, "peak-over"), {
      maxJsHeapUsedBytes: smallBudget,
      allowFailure: true,
    });
    assert.equal(peakOver.result.status, "failed");
    assert.equal(peakOver.result.exitCode, 5, JSON.stringify(peakOver.result.firstError));
    assert.equal(peakOver.result.firstError.code, "E_MEMORY_BUDGET");
    assert.equal(peakOver.result.teardown.clean, true);

    const peakOk = await runBudget(peakBundle, tickScenario, path.join(dir, "peak-ok"), {
      maxJsHeapUsedBytes: roomyBudget,
    });
    const peakMetrics = await readMetrics(peakOk.out);
    assert.ok(peakMetrics.jsHeapBytes >= allocationBytes && peakMetrics.jsHeapBytes < roomyBudget);
    assert.ok(
      peakMetrics.jsHeapLiveBytes < smallBudget &&
        peakMetrics.jsHeapBytes > peakMetrics.jsHeapLiveBytes,
    );
    assert.ok(peakMetrics.jsHeapPostDisposeBytes < smallBudget);

    // 2. Post-dispose global buffer fails teardown unless root cleanup releases it.
    const buildLeak = (name, cleanup) =>
      buildBudgetApp(
        dir,
        name,
        `import { onCleanup } from "solid-js";
      const state = globalThis as typeof globalThis & { heapBudgetBuffer?: Uint8Array };
      function App() {
        state.heapBudgetBuffer = new Uint8Array(${allocationBytes});
        ${cleanup ? "onCleanup(() => { delete state.heapBudgetBuffer; });" : ""}
        return <text>Retained heap</text>;
      }`,
      );
    const retained = await runBudget(
      await buildLeak("heap-retained", false),
      tickScenario,
      path.join(dir, "retained"),
      {
        maxJsHeapPostDisposeBytes: smallBudget,
        allowFailure: true,
      },
    );
    assert.equal(retained.result.status, "failed");
    assert.equal(retained.result.exitCode, 8, JSON.stringify(retained.result.firstError));
    assert.equal(retained.result.firstError.code, "E_TEARDOWN");
    assert.equal(retained.result.teardown.clean, false);
    assert.ok(retained.result.firstError.details.jsHeapPostDisposeBytes >= allocationBytes);

    const cleaned = await runBudget(
      await buildLeak("heap-cleaned", true),
      tickScenario,
      path.join(dir, "cleaned"),
      {
        maxJsHeapPostDisposeBytes: smallBudget,
      },
    );
    const cleanedMetrics = await readMetrics(cleaned.out);
    assert.ok(
      cleanedMetrics.jsHeapBytes >= allocationBytes &&
        cleanedMetrics.jsHeapPostDisposeBytes < smallBudget,
    );

    // 3. Reload candidate rejected during top-level evaluation still counts against heap budgets.
    const active = await buildBudgetApp(
      dir,
      "heap-rejected",
      "function App() { return <text>Active</text>; }",
    );
    const candidate = await buildBudgetApp(
      path.join(dir, "rejected"),
      "heap-rejected",
      `Object.assign(globalThis, { retained: new Uint8Array(${allocationBytes}) });
     throw new Error("reject candidate after allocation");
     function App() { return <text>Rejected</text>; }`,
    );
    const reloadScenario = path.join(dir, "reload.json");
    await writeScenario(
      reloadScenario,
      "heap-rejected",
      [{ id: "reject", op: "lifecycle.reload", bundle: candidate, expect: "rejected" }],
      ["lifecycle.reload"],
    );
    const rejOver = await runBudget(active, reloadScenario, path.join(dir, "rej-over"), {
      maxJsHeapUsedBytes: smallBudget,
      allowFailure: true,
    });
    assert.equal(rejOver.result.exitCode, 5, JSON.stringify(rejOver.result.firstError));
    assert.equal(rejOver.result.firstError.code, "E_MEMORY_BUDGET");
    assert.ok(rejOver.result.firstError.details.jsHeapBytes >= allocationBytes);

    const rejOk = await runBudget(active, reloadScenario, path.join(dir, "rej-ok"), {
      maxJsHeapUsedBytes: roomyBudget,
      maxJsHeapPostDisposeBytes: smallBudget,
    });
    assert.equal(rejOk.result.exitCode, 0);
    assert.equal(rejOk.result.teardown.clean, true);
    const rejMetrics = await readMetrics(rejOk.out);
    assert.ok(
      rejMetrics.jsHeapBytes >= allocationBytes &&
        rejMetrics.jsHeapLiveBytes < smallBudget &&
        rejMetrics.jsHeapPostDisposeBytes < smallBudget,
    );
  },
);

// --- Section F: Surface lifecycle (recreate + inspect across generations) ---

test(
  "surface recreation retires ownership, preserves RNG/clock continuity, avoids request aliasing, and inspects across generations",
  { timeout: 60000 },
  async t => {
    const dir = await withTemp(t, "preview-lifecycle-");
    const bundle = await buildFixtureApp(
      path.join(dir, "app"),
      "surface-lifecycle-regression",
      `import { Button, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
    import { readTextAsset } from "@hewel/zgui-services";
    export const hostApiVersion = 1;
    export function mount(root: NativeNode) {
      let retired = false;
      const [count, setCount] = createSignal(0);
      const [asset, setAsset] = createSignal("pending");
      const random = String(Math.random()), mountedAt = String(Date.now());
      readTextAsset("assets/message.txt").promise.then(value => { if (retired) throw new Error("retired-generation-entered"); setAsset(value); });
      const dispose = renderApp(() => <column>
        <Button testId="increment" onClick={() => setCount(count() + 1)}>Increment</Button>
        <Button testId="arm" onClick={() => { setTimeout(() => { throw new Error("retired-timer-fired"); }, 100); }}>Arm retired work</Button>
        <text testId="count">{String(count())}</text><text testId="asset">{asset()}</text>
        <text testId="random">{random}</text><text testId="mounted-at">{mountedAt}</text>
      </column>, root);
      return () => { retired = true; dispose(); };
    }\n`,
      { rawSource: true, assets: { "message.txt": "delivered" } },
    );
    const fixturePath = path.join(dir, "fixture.json");
    await writeJson(fixturePath, {
      schemaVersion: 1,
      id: "lifecycle",
      services: {
        assets: {
          provider: "mock-text-assets-v1",
          latencyMs: 200,
          initialState: { assets: { "assets/message.txt": {} } },
        },
      },
      events: [{ atMs: 100, channel: "assets.state", value: { assets: {} } }],
    });
    const rawSteps = [
      { op: "surface.resize", surface: "main", width: 400, height: 300 },
      { op: "surface.scale", surface: "main", scale: 2 },
      { op: "clock.advance", byMs: 20 },
      { op: "capture", captureId: "before", requiredFrameTimeUs: 20000 },
      { op: "pointer.click", target: { surface: "main", testId: "arm" }, button: "primary" },
      { op: "surface.recreate", surface: "main" },
      { op: "capture", captureId: "resumed", requiredFrameTimeUs: 20000 },
      {
        op: "pointer.click",
        target: { surface: "main", role: "button", name: "Increment" },
        button: "primary",
      },
      { op: "clock.advance", byMs: 220 },
      ...[
        ["count", "1"],
        ["asset", "delivered"],
        ["mounted-at", String(baseProfile.clock.epochMs + 20)],
      ].map(([testId, equals]) => ({
        op: "assert",
        target: { surface: "main", testId },
        check: { property: "text", equals },
      })),
      { op: "assert", serviceCall: { service: "assets", method: "readTextAsset", count: 2 } },
      { op: "capture", captureId: "after", requiredFrameTimeUs: 240000 },
    ];
    const { result, out } = await runScenario({
      projectDir: dir,
      bundle,
      fixture: fixturePath,
      name: "surface-lifecycle",
      scale: 1,
      requiredCapabilities: ["surface.recreate"],
      steps: rawSteps.map((step, i) => ({ id: `action-${i}`, ...step })),
    });
    assert.equal(result.generation, 2);
    assert.equal(result.captureCount, 3);

    const lifecycle = (await readJsonLines(path.join(out, "steps.jsonl"))).find(
      r => r.op === "surface.recreate",
    ).result;
    assert.notEqual(lifecycle.oldSurfaceId, lifecycle.newSurfaceId);
    assert.notEqual(lifecycle.oldDocumentId, lifecycle.newDocumentId);
    assert.deepEqual([lifecycle.oldGeneration, lifecycle.generation], [1, 2]);
    assert.deepEqual([lifecycle.fromTimeUs, lifecycle.timeUs], [20000, 20000]);
    assert.equal(lifecycle.retired.clean, true);
    assert.ok(lifecycle.retired.before.nodes > 0 && lifecycle.retired.before.callbacks > 0);
    assert.equal(lifecycle.retired.before.timers, 1);
    assert.equal(lifecycle.retired.before.requests, 1);
    assert.deepEqual(lifecycle.retired.resources, emptyResources);

    const [beforeFrame, resumedFrame, afterFrame] = await Promise.all(
      ["before", "resumed", "after"].map(n => readFrame(out, n)),
    );
    assert.equal(beforeFrame.generation, 1);
    for (const frame of [resumedFrame, afterFrame]) {
      assert.equal(frame.generation, 2);
      assert.notEqual(frame.documentIdentity, beforeFrame.documentIdentity);
      assert.equal(frame.scale, 2);
      assert.deepEqual([frame.physicalWidth, frame.physicalHeight], [800, 600]);
      assert.ok(frame.configurationId > beforeFrame.configurationId);
      assert.ok(frame.pixelPresentation.sequence > beforeFrame.pixelPresentation.sequence);
      assert.equal(frame.surfaceConfiguration, beforeFrame.surfaceConfiguration + 1);
    }
    const [beforeTree, resumedTree] = await Promise.all([
      readTree(out, "before"),
      readTree(out, "resumed"),
    ]);
    assert.notEqual(getNode(beforeTree, "random").text, getNode(resumedTree, "random").text);
    assert.equal(
      Number(getNode(resumedTree, "mounted-at").text) -
        Number(getNode(beforeTree, "mounted-at").text),
      20,
    );

    const trace = (await readJson(path.join(out, "services.json"))).records;
    const requests = trace.filter(r => r.kind === "request").map(r => r.detail.requestId);
    assert.equal(requests.length, 2);
    assert.equal(new Set(requests).size, 2, "fixture identities must not alias across generations");
    assert.ok(trace.some(r => r.kind === "cancellation" && r.detail.requestId === requests[0]));
    assert.ok(!trace.some(r => r.kind === "response" && r.detail.requestId === requests[0]));
    assert.equal(trace.filter(r => r.kind === "state").length, 1);
    assert.equal(trace.filter(r => r.kind === "disposal").length, 1);

    for (const cap of ["before", "resumed", "after"]) {
      const { result: inspected } = runNativePreview(
        ["inspect", "--run", out, "--capture", cap, "--test-id", "count"],
        { expectSuccess: true },
      );
      assert.equal(inspected.generation, cap === "before" ? 1 : 2);
    }
  },
);

// --- Section G & H: Same-pixel-extent surface configuration and final input attribution ---

test("same-pixel-extent logical reconfiguration certifies configuration changes and deferred actions", async t => {
  const dir = await withTemp(t, "preview-configuration-");
  const reconfigure = [
    { op: "capture", captureId: "initial" },
    { op: "surface.resize", surface: "main", width: 400, height: 300 },
    { op: "surface.scale", surface: "main", scale: 2 },
  ];
  const tripClick = {
    op: "pointer.click",
    target: { surface: "main", testId: "trip" },
    button: "primary",
  };
  const runConfig = (name, steps) =>
    runScenario({
      projectDir: dir,
      bundle: surfaceConfigBundle,
      name,
      scale: 1,
      allowFailure: true,
      requiredCapabilities: [],
      steps: steps.map((step, i) => ({ id: `action-${i}`, ...step })),
    });

  const cap = await runConfig("capture", [...reconfigure, { op: "capture", captureId: "changed" }]);
  if (cap.result.exitCode === 5) {
    assert.equal(cap.result.firstError.code, "E_CAPTURE_NOT_READY");
    assert.equal(cap.result.captureCount, 1);
    assert.equal(cap.result.firstError.details.timeUs, 0);
  } else {
    assert.equal(cap.result.exitCode, 0, JSON.stringify(cap.result));
    const frame = await readFrame(cap.out, "changed");
    assert.equal(frame.scale, 2);
    assert.equal(frame.surfaceConfiguration, 2);
    assert.equal(
      (await readTree(cap.out, "changed")).surfaceConfiguration,
      frame.surfaceConfiguration,
    );
    assert.deepEqual([frame.physicalWidth, frame.physicalHeight], [800, 600]);
  }

  const input = await runConfig("input", [...reconfigure, tripClick]);
  if (input.result.exitCode === 5) {
    assert.equal(input.result.firstError.code, "E_CAPTURE_NOT_READY");
  } else {
    assert.equal(input.result.exitCode, 3, JSON.stringify(input.result));
    assert.match(
      await readFile(path.join(input.out, "diagnostics.jsonl"), "utf8"),
      /configuration-action-dispatched/,
    );
  }
  assert.equal(input.result.firstError.stage, "pointer.click");

  const adv = await runConfig("advanced", [
    ...reconfigure,
    { op: "clock.advance", byMs: 20 },
    { op: "capture", captureId: "changed" },
    tripClick,
  ]);
  assert.equal(adv.result.exitCode, 3, JSON.stringify(adv.result));
  assert.equal(adv.result.firstError.stage, "pointer.click");
  assert.match(
    await readFile(path.join(adv.out, "diagnostics.jsonl"), "utf8"),
    /configuration-action-dispatched/,
  );
  const advFrame = await readFrame(adv.out, "changed");
  assert.equal(advFrame.scale, 2);
  assert.equal(advFrame.surfaceConfiguration, 2);
});

test("final pointer, key, character, and text actions execute and own handler failures", async t => {
  const dir = await withTemp(t, "preview-final-input-");
  const clickMain = testId => ({
    op: "pointer.click",
    target: { surface: "main", testId },
    button: "primary",
  });
  for (const [name, steps, message] of [
    ["pointer", [clickMain("pointer")], "final-pointer-dispatched"],
    [
      "keyboard",
      [clickMain("keyboard"), { op: "key.press", surface: "main", key: "Enter" }],
      "final-key-dispatched",
    ],
    [
      "character",
      [clickMain("keyboard"), { op: "key.press", surface: "main", key: { character: "é" } }],
      "final-key-dispatched",
    ],
    [
      "text",
      [clickMain("text"), { op: "text.commit", surface: "main", text: "界" }],
      "final-text-dispatched",
    ],
  ]) {
    const { result, out } = await runScenario({
      projectDir: dir,
      bundle: finalInputBundle,
      profile: wallStaticProfile,
      name,
      allowFailure: true,
      requiredCapabilities: [],
      steps: steps.map((step, i) => ({ id: `action-${i}`, ...step })),
    });
    assert.equal(result.exitCode, 3, JSON.stringify(result));
    assert.equal(result.firstError.code, "E_JS_EXCEPTION");
    assert.equal(result.firstError.stage, steps.at(-1).op);
    assert.equal(result.firstError.step, `action-${steps.length - 1}`);
    assert.match(await readFile(path.join(out, "diagnostics.jsonl"), "utf8"), new RegExp(message));
    const last = (await readJsonLines(path.join(out, "steps.jsonl"))).at(-1);
    assert.equal(last.status, "failed");
    assert.equal(last.op, steps.at(-1).op);
  }
});

// --- Section I: preview watch controller, reaping, late-worker isolation, and stdout deadline ---

const watchSource = (label, blocked = false) =>
  `import { Button, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
  export const hostApiVersion = 1;
  export function mount(root: NativeNode) {
    return renderApp(() => {
      const [value, setValue] = createSignal(${JSON.stringify(label)});
      return <column><text testId="value">{value()}</text><Button testId="go" onClick={() => {
        ${blocked ? "while (true) {}" : `setValue(${JSON.stringify(`${label} clicked`)});`}
      }}>Go</Button></column>;
    }, root);
  }\n`;

function createChannel() {
  const rows = [];
  const waiters = new Set();
  return {
    rows,
    push(row) {
      rows.push(row);
      for (const w of waiters) if (w.predicate(row)) w.done(row);
    },
    wait(predicate, ms = 15000) {
      const found = rows.find(predicate);
      if (found) return Promise.resolve(found);
      return new Promise((resolve, reject) => {
        const w = {
          predicate,
          done: v => {
            clearTimeout(t);
            waiters.delete(w);
            resolve(v);
          },
        };
        const t = setTimeout(() => {
          waiters.delete(w);
          reject(new Error(`event deadline; observed ${JSON.stringify(rows)}`));
        }, ms);
        waiters.add(w);
      });
    },
  };
}

async function createWatchFixture(t) {
  const temp = await createTempWorkspace("preview-watch-test-");
  const cleanup = [];
  t.after(async () => {
    for (const close of cleanup.reverse()) await close();
    await temp.cleanup();
  });
  const app = path.join(temp.dir, "app");
  await mkdir(path.join(app, "src"), { recursive: true });
  await writeJson(path.join(app, "tsconfig.json"), {
    extends: path.join(workspaceRoot, "packages/ui/tsconfig.native.json"),
    include: ["src/**/*.tsx"],
  });
  const profile = structuredClone(baseProfile);
  profile.fonts.manifest = path.relative(
    temp.dir,
    path.resolve(path.dirname(defaultProfile), profile.fonts.manifest),
  );
  profile.limits.maxJsEntryWallMs = 1000;
  await writeJson(path.join(temp.dir, "profile.json"), profile);
  await writeScenario(
    path.join(temp.dir, "scenario.json"),
    "watch-regression",
    [
      { id: "before", op: "capture", captureId: "before" },
      {
        id: "click",
        op: "pointer.click",
        target: { testId: "go", surface: "main" },
        button: "primary",
      },
      { id: "advance", op: "clock.advance", byMs: 20 },
      { id: "after", op: "capture", captureId: "after" },
    ],
    ["pixels", "virtual-time", "input.pointer"],
  );
  const edit = (label, blocked) =>
    writeFile(path.join(app, "src/main.tsx"), watchSource(label, blocked));
  const build = async (label, blocked) => {
    await edit(label, blocked);
    const result = await buildApplication("watch-regression", { appDirectory: app });
    return { ...result, directory: await realpath(result.dist) };
  };
  return { directory: temp.dir, app, cleanup, edit, build };
}

function startWatch(f, maximum = 64, consume = true) {
  const out = path.join(f.directory, "watch");
  const args = [
    "preview",
    "watch",
    "--bundle",
    path.join(f.app, "dist"),
    "--profile",
    path.join(f.directory, "profile.json"),
    "--fixture",
    emptyFixture,
    "--scenario",
    path.join(f.directory, "scenario.json"),
    "--out",
    out,
    "--max-runs",
    String(maximum),
  ];
  const child = spawn(nativeHostBinary, args, {
    cwd: workspaceRoot,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const events = createChannel();
  let buffer = "",
    stderr = "",
    ended = false;
  if (consume) {
    child.stdout.on("data", bytes => {
      buffer += bytes;
      for (let nl; (nl = buffer.indexOf("\n")) >= 0;) {
        const line = buffer.slice(0, nl);
        buffer = buffer.slice(nl + 1);
        assert.ok(Buffer.byteLength(line) + 1 <= 8192);
        events.push(JSON.parse(line));
      }
    });
  }
  child.stderr.on("data", bytes => {
    stderr += bytes;
  });
  child.once("exit", () => {
    if (!consume) child.stdout.destroy();
  });
  const closed = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", (code, signal) => {
      ended = true;
      resolve({ code, signal, stderr });
    });
  });
  async function exit(ms = 15000) {
    let timer;
    try {
      return await Promise.race([
        closed,
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error(`watch did not terminate: ${stderr}`)), ms);
        }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  }
  f.cleanup.push(async () => {
    if (!ended) {
      child.kill("SIGCONT");
      child.kill("SIGTERM");
      try {
        await exit(3000);
      } catch (err) {
        child.kill("SIGKILL");
        await closed;
        throw err;
      }
    }
  });
  return { child, out, events, exit };
}

async function publishFailedStatus(
  app,
  previousDirectory,
  message = "controlled failed build attempt",
) {
  const value = {
    schemaVersion: 1,
    attemptId: randomUUID(),
    app: "watch-regression",
    status: "failed",
    previousDirectory,
    publicationDirectory: null,
    buildId: null,
    error: { code: "E_BUILD", message },
  };
  await publishBuildStatus(app, value);
  return value;
}

async function waitForFile(root, file) {
  let watcher, timer;
  return new Promise((resolve, reject) => {
    const finish = err => {
      watcher?.close();
      clearTimeout(timer);
      if (err) reject(err);
      else resolve();
    };
    const check = async () => {
      try {
        await readFile(file);
        finish();
      } catch (err) {
        if (err.code !== "ENOENT") finish(err);
      }
    };
    watcher = watch(root, { recursive: true }, () => void check());
    watcher.on("error", finish);
    timer = setTimeout(() => finish(new Error(`file deadline: ${file}`)), 10000);
    void check();
  });
}

async function workerChildren(pid) {
  const tasks = await readdir(`/proc/${pid}/task`);
  const lists = await Promise.all(
    tasks.map(async task => {
      try {
        return (await readFile(`/proc/${pid}/task/${task}/children`, "utf8"))
          .trim()
          .split(/\s+/)
          .filter(Boolean)
          .map(Number);
      } catch (err) {
        if (err.code === "ENOENT") return [];
        throw err;
      }
    }),
  );
  return [...new Set(lists.flat())];
}

for (const restoreOriginal of [false, true]) {
  test(
    `watch preserves historical success on compile failure and recovers with ${restoreOriginal ? "original" : "changed"} source`,
    { timeout: 60000 },
    async t => {
      const f = await createWatchFixture(t);
      await f.edit("initial");
      const builds = createChannel();
      const builder = watchApplication("watch-regression", {
        appDirectory: f.app,
        onSuccess: value => builds.push({ success: value }),
        onError: error => builds.push({ error }),
      });
      f.cleanup.push(() => builder.close());
      const firstBuild = (await builds.wait(r => r.success)).success;
      const running = startWatch(f, 2);
      const first = await running.events.wait(r => r.event === "run.completed");
      assert.equal(first.exitCode, 0);
      assert.equal(first.buildId, firstBuild.manifest.buildId);
      const originalPng = await readFile(
        path.join(running.out, first.output, "captures/after.png"),
      );

      await writeFile(
        path.join(f.app, "src/main.tsx"),
        `${watchSource("invalid")}\nconst broken: number = "type error";\n`,
      );
      const failure = await running.events.wait(r => r.event === "build.failed");
      const failedIndex = await readJson(path.join(running.out, "index.json"));
      assert.equal(failedIndex.latestAttempt.buildAttemptId, failure.buildAttemptId);
      assert.equal(failedIndex.latestAttempt.buildId, null);
      assert.equal(failedIndex.latestAttempt.output, null);
      assert.equal(failedIndex.lastSuccess.runId, first.runId);
      assert.equal(failedIndex.lastSuccess.historical, true);
      assert.deepEqual(
        await readFile(path.join(running.out, first.output, "captures/after.png")),
        originalPng,
      );

      await f.edit(restoreOriginal ? "initial" : "recovered");
      const second = await running.events.wait(
        r => r.event === "run.completed" && r.runId !== first.runId,
      );
      if (restoreOriginal) assert.equal(second.buildId, first.buildId);
      assert.equal(second.exitCode, 0);
      assert.notEqual(second.nativeRunId, first.nativeRunId);
      assert.notEqual(second.output, first.output);
      assert.equal((await running.exit()).code, 0);
      const finalIndex = await readJson(path.join(running.out, "index.json"));
      assert.equal(finalIndex.latestAttempt.runId, second.runId);
      assert.equal(finalIndex.lastSuccess.historical, false);
      const tree = await readJson(
        path.join(running.out, second.output, "captures/after.tree.json"),
      );
      assert.equal(
        getNode(tree, "value").text,
        restoreOriginal ? "initial clicked" : "recovered clicked",
      );
    },
  );
}

test(
  "watch reaps a superseded frozen native worker before starting the newest complete package",
  { timeout: 60000 },
  async t => {
    const f = await createWatchFixture(t);
    const frozen = await f.build("frozen", true);
    const middle = await f.build("middle");
    const newest = await f.build("newest");
    await activatePublication(f.app, frozen.directory);
    const running = startWatch(f, 2);
    const first = await running.events.wait(r => r.event === "run.started");
    await waitForFile(
      running.out,
      path.join(running.out, first.output, "progress/action-000002.json"),
    );
    const workerPids = await workerChildren(running.child.pid);
    assert.equal(workerPids.length, 1);

    // Pause only the controller while publishing two validated builds so no sleep decides the winner.
    running.child.kill("SIGSTOP");
    try {
      await activatePublication(f.app, middle.directory);
      await activatePublication(f.app, newest.directory);
    } finally {
      running.child.kill("SIGCONT");
    }

    const canceled = await running.events.wait(r => r.event === "run.canceled");
    assert.equal(canceled.buildId, frozen.manifest.buildId);
    assert.equal(canceled.superseded, true);
    assert.equal(canceled.cancellation.workerStopped, true);
    assert.equal(canceled.teardownVerified, false);
    assert.throws(
      () => process.kill(workerPids[0], 0),
      err => err.code === "ESRCH",
    );

    const second = await running.events.wait(
      r => r.event === "run.started" && r.runId !== first.runId,
    );
    assert.equal(second.buildId, newest.manifest.buildId);
    assert.ok(second.sequence > canceled.sequence);
    const final = await running.events.wait(
      r => r.event === "run.completed" && r.buildId === newest.manifest.buildId,
    );
    assert.equal(final.exitCode, 0);
    assert.equal((await running.exit()).code, 0);
    assert.equal(
      running.events.rows.some(
        r => r.event === "build.accepted" && r.buildId === middle.manifest.buildId,
      ),
      false,
    );
    const index = await readJson(path.join(running.out, "index.json"));
    assert.equal(index.latestAttempt.buildId, newest.manifest.buildId);
    assert.equal(index.lastSuccess.buildId, newest.manifest.buildId);
  },
);

test(
  "watch prevents a newer failed attempt from promoting a late successful worker",
  { timeout: 60000 },
  async t => {
    const f = await createWatchFixture(t);
    const built = await f.build("late");
    const running = startWatch(f, 1);
    const first = await running.events.wait(r => r.event === "run.started");
    await waitForFile(
      running.out,
      path.join(running.out, first.output, "progress/action-000000.json"),
    );
    const children = await workerChildren(running.child.pid);
    assert.equal(children.length, 1);
    process.kill(children[0], "SIGSTOP");
    try {
      await publishFailedStatus(f.app, built.directory);
      await running.events.wait(r => r.event === "build.failed");
    } finally {
      process.kill(children[0], "SIGCONT");
    }
    const completed = await running.events.wait(r => r.event === "run.completed");
    assert.equal(completed.exitCode, 0);
    assert.equal(completed.superseded, true);
    assert.equal((await running.exit()).code, 3);
    const index = await readJson(path.join(running.out, "index.json"));
    assert.equal(index.latestAttempt.status, "failed");
    assert.equal(index.lastSuccess, null);
  },
);

test(
  "watch fails within a deadline on an unread stdout pipe instead of trapping the controller",
  { timeout: 60000 },
  async t => {
    const f = await createWatchFixture(t);
    const built = await f.build("pressure");
    const running = startWatch(f, 64, false);
    let pending = Promise.resolve(),
      writing = false;
    const timer = setInterval(() => {
      if (writing) return;
      writing = true;
      pending = publishFailedStatus(
        f.app,
        built.directory,
        "bounded pressure diagnostic ".repeat(70),
      ).finally(() => {
        writing = false;
      });
    }, 10);
    try {
      const result = await running.exit(8000);
      assert.equal(result.code, 8, result.stderr);
      const terminal = await readJson(path.join(running.out, "watch.json"));
      assert.equal(terminal.firstError.code, "E_OUTPUT_IO");
      assert.match(terminal.firstError.message, /stdout consumer/);
    } finally {
      clearInterval(timer);
      await pending;
    }
  },
);
