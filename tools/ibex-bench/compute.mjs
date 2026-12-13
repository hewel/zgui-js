#!/usr/bin/env bun
// bun tools/ibex-bench/compute.mjs [--pgo]
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const script = fileURLToPath(import.meta.url);
const root = path.resolve(path.dirname(script), "../..");
const output = path.join(root, "target/ibex-bench");
const bundle = path.join(output, "compute-bundle.mjs");
const iters = 100;
const warmup = 10;

async function buildBundle() {
  const { rolldown } = await import(Bun.resolveSync("rolldown", path.join(root, "packages/build")));
  mkdirSync(output, { recursive: true });
  const entry = path.join(output, "compute-entry.mjs");
  const lines = readFileSync(path.join(root, "apps/examples/md-editor/src/markdown.ts"), "utf8")
    .split("\n")
    .slice(0, 400);
  assert.equal(lines.length, 400);
  writeFileSync(
    entry,
    `
import { parseMarkdown, buildOutlineTree, tokenizeCodeLine } from "../../apps/examples/md-editor/src/markdown.ts";
import { buildStressMarkdown } from "../../apps/examples/md-editor/src/samples.ts";
export {
  solidLifecycle as bench_solidLifecycle, signalFanout as bench_solidSignals,
  commandSearch as bench_commandSearch, virtualSort as bench_virtualSort,
  utf8RoundTrip as bench_utf8RoundTrip,
} from "../../tools/ibex-bench/workloads.ts";

const stressDoc = buildStressMarkdown();
export function bench_mdEditorStress() {
  const parsed = parseMarkdown(stressDoc);
  const outline = buildOutlineTree(parsed.headings);
  return [parsed.blocks.length, parsed.taskTotal, parsed.taskDone, outline.length,
    outline[0].children.length, outline[0].children.at(-1).id].join(":");
}

const lines = ${JSON.stringify(lines)};
export function bench_codeTokenize() {
  let hash = 0;
  for (const line of lines) {
    for (const token of tokenizeCodeLine(line, "ts")) {
      hash = (Math.imul(hash, 31) + token.kind.charCodeAt(0) + token.text.length * 127) | 0;
    }
  }
  return hash;
}

const rows = Array.from({length: 50000}, (_, id) => {
  const key = Math.imul(id, 2654435761) >>> 0;
  return {id, title: "Workspace " + id, owner: "team-" + (id % 37),
    archived: id % 5 === 0, priority: key % 7, updated: key >>> 12};
});
const small = rows.slice(0, 10000);
function sortFilter(input) {
  const visible = input.filter(row => !row.archived && row.priority >= 2);
  visible.sort((a, b) => b.priority - a.priority || b.updated - a.updated || a.id - b.id);
  let hash = 0;
  for (const row of visible) hash = (Math.imul(hash, 31) + row.id) | 0;
  return hash;
}
export function bench_listSortFilter10k() { return sortFilter(small); }
export function bench_listSortFilter50k() { return sortFilter(rows); }

const payload = Array.from({length: 25}, (_, i) => ({page: i, items: rows.slice(i * 100, i * 100 + 100)}));
export function bench_jsonRoundTrip() {
  const pages = JSON.parse(JSON.stringify(payload));
  let hash = 0;
  for (const page of pages) {
    for (const row of page.items) {
      hash = (Math.imul(hash, 31) + row.id + row.updated + row.title.length + row.owner.length) | 0;
    }
  }
  return hash;
}
`,
  );
  const compiler = await rolldown({
    input: entry,
    platform: "neutral",
    resolve: { conditionNames: ["browser", "production", "import", "default"] },
    transform: { target: "es2022", define: { "process.env.NODE_ENV": '"production"' } },
  });
  try {
    const { output: chunks } = await compiler.write({ file: bundle, format: "es" });
    assert.equal(chunks.length, 1);
    assert.deepEqual(chunks[0].imports, []);
  } finally {
    await compiler.close();
  }
}

async function measureNode() {
  const benchmarks = await import(bundle);
  const cases = {};
  for (const [key, run] of Object.entries(benchmarks)) {
    assert.ok(key.startsWith("bench_"));
    const samples = [];
    let checksum;
    for (let i = 0; i < warmup + iters; i++) {
      const start = process.hrtime.bigint();
      const value = run();
      const us = Number(process.hrtime.bigint() - start) / 1000;
      if (i === 0) {
        assert.ok(typeof value === "string" || Number.isFinite(value), key);
        checksum = value;
      }
      assert.equal(value, checksum, key);
      if (i >= warmup) samples.push(us);
    }
    samples.sort((a, b) => a - b);
    const percentile = p => samples[Math.ceil((p * iters) / 100) - 1];
    cases[key.slice(6)] = {
      checksum,
      minUs: samples[0],
      p50Us: percentile(50),
      p95Us: percentile(95),
      p99Us: percentile(99),
    };
  }
  globalThis.gc();
  const { heapUsed, arrayBuffers } = process.memoryUsage();
  const rollup = readFileSync("/proc/self/smaps_rollup", "utf8");
  const bytes = key => Number(rollup.match(new RegExp(`^${key}:\\s+(\\d+)`, "m"))[1]) * 1024;
  return {
    node: process.version,
    v8: process.versions.v8,
    iters,
    warmup,
    cases,
    memory: {
      pssBytes: bytes("Pss"),
      pssAnonBytes: bytes("Pss_Anon"),
      rssBytes: bytes("Rss"),
      managedHeapBytes: heapUsed,
      arrayBufferBytes: arrayBuffers,
    },
  };
}

function exec(command, args, env = {}) {
  return execFileSync(command, args, {
    cwd: root,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
    env: { ...process.env, CC: "clang", IBEX_PGO_GEN: undefined, IBEX_PGO_USE: undefined, ...env },
  });
}

function build(target, env = {}, extra = []) {
  exec(
    "cargo",
    [
      extra.length ? "rustc" : "build",
      "--release",
      "--example",
      "ibex_bench",
      "-p",
      "js-runtime",
      "--offline",
      "--locked",
      "--target-dir",
      target,
      ...extra,
    ],
    env,
  );
  return path.join(target, "release/examples/ibex_bench");
}

function buildPgo(reference) {
  const target = path.join(root, "target/ibex-pgo");
  const dir = mkdtempSync(path.join(output, "training-"));
  const raw = path.join(dir, "pgo-raw");
  mkdirSync(raw);
  const profile = path.join(dir, "ibex.profdata");
  // Rust links with -nodefaultlibs. Order compiler-rt before libc for its atexit reference.
  const runtime = exec("clang", ["--rtlib=compiler-rt", "-print-libgcc-file-name"])
    .trim()
    .replace("libclang_rt.builtins", "libclang_rt.profile");
  const training = build(target, { IBEX_PGO_GEN: raw }, [
    "--",
    "-C",
    "link-arg=-Wl,-u,__llvm_profile_runtime",
    "-C",
    `link-arg=${runtime}`,
    "-C",
    "link-arg=-lc",
  ]);
  const result = JSON.parse(
    exec(training, [bundle, "--warmup", "1", "--iters", "4"], {
      LLVM_PROFILE_FILE: path.join(raw, "ibex-%p.profraw"),
    }),
  );
  assert.deepEqual(checksums(result), reference);
  exec("llvm-profdata", ["merge", "-o", profile, raw]);
  return build(target, { IBEX_PGO_USE: profile });
}

function checksums({ cases }) {
  return Object.fromEntries(Object.entries(cases).map(([key, value]) => [key, value.checksum]));
}

function measureIbex(binary) {
  const report = JSON.parse(
    exec(binary, [bundle, "--compile-ibc", "--iters", String(iters), "--warmup", String(warmup)]),
  );
  return { ...report, binaryBytes: statSync(binary).size };
}

async function main() {
  const { values } = parseArgs({ options: { pgo: { type: "boolean" } }, allowPositionals: false });
  await buildBundle();
  const baseline = build(path.join(root, "target"));
  const node = JSON.parse(exec("node", ["--expose-gc", script, "--node"]));
  const reference = checksums(node);
  const pgo = values.pgo && buildPgo(reference);
  const reports = { node, clang: measureIbex(baseline) };
  if (pgo) reports.pgo = measureIbex(pgo);
  for (const report of Object.values(reports)) assert.deepEqual(checksums(report), reference);
  writeFileSync(path.join(output, "compute.json"), JSON.stringify(reports, null, 2) + "\n");
  const rows = [];
  for (const name of Object.keys(reference)) {
    for (const metric of ["p50Us", "p95Us", "p99Us"]) {
      const v8 = node.cases[name][metric];
      const clang = reports.clang.cases[name][metric];
      const row = { name, metric, v8, clang, clangVsV8: (clang / v8).toFixed(2) };
      if (pgo) {
        const optimized = reports.pgo.cases[name][metric];
        row.pgo = optimized;
        row.pgoVsV8 = (optimized / v8).toFixed(2);
        row.speedup = ((clang / optimized - 1) * 100).toFixed(2) + "%";
      }
      rows.push(row);
    }
  }
  console.table(rows);
  console.table(
    Object.entries(reports).map(([engine, r]) => ({
      engine,
      binaryBytes: r.binaryBytes,
      ...r.memory,
    })),
  );
  if (pgo)
    console.log("PGO binary delta (bytes):", reports.pgo.binaryBytes - reports.clang.binaryBytes);
}

if (process.argv[2] === "--node") console.log(JSON.stringify(await measureNode()));
else await main();
