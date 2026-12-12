#!/usr/bin/env bun
// bun tools/ibex-bench/host.mjs <v8-host> <ibex-host> [counter|gallery|both] [repetitions]
// Use two release binaries and prebuilt example dist directories. No build or bundling occurs here.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { closeSync, createReadStream, openSync } from "node:fs";
import { mkdir, mkdtemp, realpath, rename, rm, stat } from "node:fs/promises";
import path from "node:path";
import { pipeline } from "node:stream/promises";
import { createGzip } from "node:zlib";
import { pngRgba } from "../../tests/preview/png.mjs";

const root = path.resolve(import.meta.dir, "../..");
const output = path.join(root, "target/ibex-bench/host");
const profile = path.join(root, "preview/profiles/functional.json");
const fixture = path.join(root, "preview/fixtures/empty.json");
const engines = ["v8", "ibex"];
const captures = ["initial", "interacted"];
const json = file => Bun.file(file).json();
const save = (file, value) => Bun.write(file, JSON.stringify(value, null, 2) + "\n");

function argumentsForRun([v8, ibex, selection = "both", count, ...extra]) {
  if (/^\d+$/.test(selection) && count === undefined) [selection, count] = ["both", selection];
  const repetitions = Number(count ?? 3);
  if (
    !v8 ||
    !ibex ||
    extra.length ||
    !["counter", "gallery", "both"].includes(selection) ||
    !/^\d+$/.test(count ?? "3") ||
    !Number.isSafeInteger(repetitions) ||
    repetitions < 1
  ) {
    throw new Error(
      "Usage: bun tools/ibex-bench/host.mjs <v8-path> <ibex-path> [counter|gallery|both] [repetitions]",
    );
  }
  return {
    v8,
    ibex,
    apps: selection === "both" ? ["counter", "gallery"] : [selection],
    repetitions,
  };
}

async function binaryInfo(file) {
  const binary = await realpath(file);
  const bytes = (await stat(binary)).size;
  const sha = createHash("sha256");
  let gzip1Bytes = 0;
  await pipeline(
    createReadStream(binary).on("data", chunk => sha.update(chunk)),
    createGzip({ level: 1 }),
    async stream => {
      for await (const chunk of stream) gzip1Bytes += chunk.length;
    },
  );
  return { binary, sha256: sha.digest("hex"), bytes, gzip1Bytes };
}

function scenarioFor(app) {
  const steps = [];
  const capture = captureId => steps.push({ id: captureId, op: "capture", captureId });
  const check = (testId, property, equals) =>
    steps.push({
      id: `check-${steps.length}`,
      op: "assert",
      target: { surface: "main", testId },
      check: { property, equals },
    });
  const click = testId =>
    steps.push({
      id: `click-${steps.length}`,
      op: "pointer.click",
      target: { surface: "main", testId },
      button: "primary",
    });
  const advance = byMs => steps.push({ id: `advance-${steps.length}`, op: "clock.advance", byMs });
  capture("initial");
  if (app === "counter") {
    check("count-label", "text", "Count: 0");
    for (let i = 0; i < 5; i++) click("increment");
    advance(20);
    check("count-label", "text", "Count: 5");
    check("doubled-label", "text", "Doubled: 10");
  } else {
    check("section-atoms", "exists", true);
    check("section-feedback", "exists", false);
    click("tab-feedback");
    advance(100);
    check("section-feedback", "exists", true);
    check("last-action", "text", "Last: Tab Feedback & Media");
  }
  capture("interacted");
  return {
    schemaVersion: 1,
    id: `ibex-bench-${app}`,
    requiredCapabilities: [
      "pixels",
      "virtual-time",
      "selectors.test-id",
      "input.pointer",
      "tree.inspect",
    ],
    steps,
  };
}

function median(samples) {
  if (samples.some(n => n === null) || !samples.length) return null;
  const sorted = [...samples].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function measurement(value, label) {
  if (value == null) return null; // Older hosts don't publish mount or first-frame timing.
  assert.ok(Number.isFinite(value) && value >= 0, `Invalid ${label}: ${value}`);
  return value;
}

async function runHost({ engine, binary, app, pair, scenario, scenarioFile }) {
  const out = path.join(pair, engine); // preview requires this directory not to exist
  const args = [
    "preview",
    "run",
    "--bundle",
    path.join(root, "apps/examples", app, "dist"),
    "--profile",
    profile,
    "--fixture",
    fixture,
    "--scenario",
    scenarioFile,
    "--out",
    out,
  ];
  const log = openSync(path.join(pair, `${engine}.log`), "w");
  let proc;
  try {
    proc = spawnSync(binary, args, {
      cwd: root,
      stdio: ["ignore", log, log],
      env: { ...process.env, ZGUI_BENCH_TIMINGS: "1" },
    });
  } finally {
    closeSync(log);
  }
  if (proc.error) throw proc.error;
  const resultFile = Bun.file(path.join(out, "result.json"));
  assert.ok(
    await resultFile.exists(),
    `No result.json (exit ${proc.signal ?? proc.status}); see ${engine}.log`,
  );
  const result = await resultFile.json();
  assert.ok(
    proc.status === 0 &&
      result.exitCode === 0 &&
      result.status === "passed" &&
      result.firstError === null &&
      result.teardown?.clean === true,
    `Preview failed (exit ${proc.signal ?? proc.status}): ${JSON.stringify(result.firstError ?? result.teardown)}`,
  );
  assert.deepEqual(result.assertions, {
    passed: scenario.steps.filter(s => s.op === "assert").length,
    failed: 0,
  });
  assert.equal(result.captureCount, captures.length);
  const env = await json(path.join(out, "environment.json"));
  assert.equal(env.host.profile, "release", "Use a release build of zgui-host");
  assert.equal(
    env.dependencies.jsEngine.toLowerCase(),
    engine,
    "Wrong JS engine in preview inventory",
  );
  const rows = (await Bun.file(path.join(out, "steps.jsonl")).text())
    .trim()
    .split("\n")
    .map(s => JSON.parse(s));
  assert.equal(rows.length, scenario.steps.length);
  const clicks = [];
  for (const [i, row] of rows.entries()) {
    const expected = scenario.steps[i];
    assert.equal(row.id, expected.id);
    assert.equal(row.op, expected.op);
    assert.equal(row.status, "passed", row.id);
    if (row.op === "pointer.click") {
      assert.equal(row.result.nativeHitVerified, true, row.id);
      assert.equal(row.result.target.testId, expected.target.testId);
      clicks.push(measurement(row.wallDurationUs, row.id));
    }
  }
  const metrics = await json(path.join(out, "metrics.json"));
  const measurements = Object.fromEntries(
    ["pssBytes", "rssBytes", "mountUs", "firstFrameUs", "wallDurationUs"].map(key => [
      key,
      measurement(metrics[key], key),
    ]),
  );
  measurements.medianPointerStepUs = median(clicks);
  const images = {};
  for (const id of captures) {
    const { width, height, data } = await pngRgba(path.join(out, "captures", `${id}.png`));
    images[id] = { width, height, rgbaSha256: createHash("sha256").update(data).digest("hex") };
  }
  assert.notEqual(
    images.initial.rgbaSha256,
    images.interacted.rgbaSha256,
    "Interaction did not change pixels",
  );
  return {
    measurements,
    pointerStepUs: clicks,
    images,
    engine: env.dependencies.jsEngine,
    engineVersion: env.dependencies.jsEngineVersion,
    engineAbi: env.dependencies.jsEngineAbi,
    inputs: {
      buildId: env.application.buildId,
      profile: env.profileDigest,
      scenario: env.scenario.digest,
      fixture: env.fixture.digest,
      hostRootStyle: env.hostRootStyleDigest,
      target: env.host.target,
      graphics: await json(path.join(out, "graphics.json")),
    },
  };
}

async function compareApp(app, repetitions, binaries) {
  const dir = path.join(output, app);
  await mkdir(dir, { recursive: true });
  const scenario = scenarioFor(app);
  const report = { app, profile, fixture, binaries, repetitions, samples: [], medians: null };
  let reference;
  for (let rep = 1; rep <= repetitions; rep++) {
    const pair = await mkdtemp(path.join(dir, "pair-"));
    const scenarioFile = path.join(pair, "scenario.json");
    await save(scenarioFile, scenario);
    // Counterbalance cache/order effects, but never run two preview workers concurrently.
    const order = rep % 2 ? engines : [...engines].reverse();
    const sample = { repetition: rep, order };
    report.samples.push(sample);
    for (const engine of order) {
      console.error(`${app} ${rep}/${repetitions}: ${engine}`);
      try {
        sample[engine] = await runHost({
          engine,
          binary: binaries[engine].binary,
          app,
          pair,
          scenario,
          scenarioFile,
        });
      } catch (error) {
        sample[engine] = { error: error.message };
      }
    }
    try {
      for (const engine of engines)
        assert.ok(!sample[engine].error, `${engine}: ${sample[engine].error}`);
      assert.deepEqual(sample.ibex.inputs, sample.v8.inputs, "Preview inputs or renderer differ");
      assert.deepEqual(sample.ibex.images, sample.v8.images, "V8/Ibex capture pixels differ");
      const observed = { inputs: sample.v8.inputs, images: sample.v8.images };
      if (reference)
        assert.deepEqual(
          observed,
          reference,
          "Preview inputs or pixels changed between repetitions",
        );
      reference = observed;
    } catch (error) {
      const failure = path.join(dir, "failure");
      await rm(failure, { recursive: true, force: true });
      await rename(pair, failure);
      report.failure = { message: error.message, evidence: failure };
      console.error(`${error.message}\nFull evidence: ${failure}`);
      await save(path.join(dir, "report.json"), report);
      return false;
    }
    // Retain four inspectable PNGs, not a set of raw frame trees per click and repetition.
    const latest = path.join(dir, "latest");
    await mkdir(latest, { recursive: true });
    for (const engine of engines) {
      for (const id of captures) {
        await rename(
          path.join(pair, engine, "captures", `${id}.png`),
          path.join(latest, `${engine}-${id}.png`),
        );
      }
    }
    await rename(scenarioFile, path.join(latest, "scenario.json"));
    await rm(pair, { recursive: true });
  }
  report.medians = Object.fromEntries(
    engines.map(engine => [
      engine,
      Object.fromEntries(
        Object.keys(report.samples[0][engine].measurements).map(key => [
          key,
          median(report.samples.map(sample => sample[engine].measurements[key])),
        ]),
      ),
    ]),
  );
  await save(path.join(dir, "report.json"), report);
  console.log(
    `\n${app}: ${repetitions} matching pair(s); medians (null = unavailable). ${dir}/report.json`,
  );
  console.table(report.medians);
  return true;
}

const args = argumentsForRun(process.argv.slice(2));
const binaries = {};
for (const engine of engines) binaries[engine] = await binaryInfo(args[engine]);
assert.notEqual(binaries.v8.sha256, binaries.ibex.sha256, "V8 and Ibex host files are identical");
console.table(
  engines.map(engine => ({
    engine,
    bytes: binaries[engine].bytes,
    gzip1Bytes: binaries[engine].gzip1Bytes,
  })),
);
for (const app of args.apps) {
  if (!(await compareApp(app, args.repetitions, binaries))) process.exitCode = 1;
}
