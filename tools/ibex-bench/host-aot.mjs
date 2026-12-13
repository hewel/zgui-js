#!/usr/bin/env bun
// bun tools/ibex-bench/host-aot.mjs <IBC package> <new package> [--select | --hot] [--pgo DIR]
// --select uses Ibex's static loop selector. --hot selects up to 48 observed callees.
// Train with ZGUI_PGO_TRAIN=1 cargo build -p zgui-host, then run a preview of the
// exact IBC package with ZGUI_PGO_OUT pointing at a fresh, empty directory.
// Requires the pinned ../js-runtime/ibex checkout, Clang, and a standard release host.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { copyFile, cp, mkdir, mkdtemp, realpath, rename, rm } from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";

const root = path.resolve(import.meta.dir, "../..");
const target = path.join(root, "target/ibex-bench");
const hostTarget = path.join(target, "host-aot");
const base = path.join(root, "target/release/zgui-host");
const { values, positionals } = parseArgs({
  options: { select: { type: "boolean" }, hot: { type: "boolean" }, pgo: { type: "string" } },
  allowPositionals: true,
});
const [input, output] = positionals;
assert(
  input && output && positionals.length === 2,
  "Usage: host-aot.mjs <IBC package> <new package> [--select | --hot] [--pgo DIR]",
);
assert(
  !values.hot || (!values.select && values.pgo),
  "--hot requires --pgo DIR and excludes --select",
);
const selection = values.hot ? "hot" : values.select ? "auto" : "full";
const feedback = values.pgo === undefined ? undefined : await realpath(values.pgo);
const pkg = await realpath(input);
const bundle = path.join(pkg, "bundle");
const manifest = await Bun.file(path.join(bundle, "manifest.json")).json();
const sha = bytes => createHash("sha256").update(bytes).digest();

function run(cmd, args, options = {}) {
  const child = spawnSync(cmd, args, { cwd: root, stdio: "inherit", ...options });
  if (child.error) throw child.error;
  assert.equal(child.status, 0, `${cmd} failed: ${child.signal ?? child.status}`);
  return child.stdout?.toString().trim();
}

// Use the exact compiler output, not a second compilation of the embedded source.
// The package preflight below checks the ZGIB version, ABI, lengths and integrity.
function payload(bytes) {
  const start = 28 + bytes.readUInt32LE(16) + bytes.readUInt32LE(20);
  const end = start + bytes.readUInt32LE(24);
  assert.equal(end + 32, bytes.length);
  const ibc = bytes.subarray(start + 4 + bytes.readUInt32LE(start), end);
  assert(ibc.length > 0);
  return ibc;
}

async function compile(dir) {
  const declarations = [];
  const tables = [];
  const objects = [];
  for (const [name, digest] of Object.entries(manifest.artifactDigests)) {
    if (!name.endsWith(".ibc")) continue;
    const bytes = Buffer.from(await Bun.file(path.join(bundle, name)).arrayBuffer());
    assert.equal(`sha256:${sha(bytes).toString("hex")}`, digest, name);
    const ibc = payload(bytes);
    const hash = sha(ibc);
    const i = tables.length;
    const prefix = `zgui_m${i}`;
    const args = [String(i), selection];
    if (feedback) args.push(path.join(feedback, `${hash.toString("hex")}.pgo`));
    const count = Number(
      run(path.join(target, "release/ibex-aot-codegen"), args, {
        cwd: dir,
        input: ibc,
        stdio: ["pipe", "pipe", "inherit"],
      }),
    );
    assert(Number.isSafeInteger(count) && count > 0);
    console.error(`${name}: ${count} functions, ${ibc.length} IBC bytes`);
    run(
      "clang",
      ["-std=gnu11", "-O3", "-fPIC", "-ffp-contract=off", "-fno-fast-math", "-c", `${prefix}.c`],
      { cwd: dir },
    );
    objects.push(`${prefix}.o`);
    declarations.push(`safe static ${prefix}_fns: [Option<IbexAotFn>; ${count}];
      safe static ${prefix}_ibc_hash: u64;
      safe static ${prefix}_abi_version: u32;`);
    tables.push(`Table { digest: [${hash.join(",")}], hash: &${prefix}_ibc_hash,
      abi: &${prefix}_abi_version, functions: &${prefix}_fns }`);
  }
  assert(objects.length > 0, "No IBC artifacts in package");
  run("llvm-ar", ["rcs", "libzgui_aot.a", ...objects], { cwd: dir });
  await Bun.write(
    path.join(dir, "tables.rs"),
    `unsafe extern "C" { ${declarations.join("\n")} }
    pub(super) static TABLES: &[Table] = &[${tables.join(",\n")}];\n`,
  );
}

const sibling = path.resolve(root, "../js-runtime/ibex");
const revision = (await Bun.file(path.join(root, "vendor/ibex/REVISION")).text()).trim();
assert.equal(run("git", ["-C", sibling, "rev-parse", "HEAD"], { stdio: "pipe" }), revision);
run("git", [
  "-C",
  sibling,
  "diff",
  "--quiet",
  "HEAD",
  "--",
  "crates/ibex-aot",
  "crates/ibex-vm/src/*.h",
  "crates/ibex-bc",
]);
assert.equal(manifest.bytecodeFormat, "ibex-ibc-v1");
run(base, ["preflight", "--bundle", bundle]);
await mkdir(target, { recursive: true });
const dest = path.resolve(output);
assert(!existsSync(dest), "Output directory already exists");
assert(!dest.startsWith(pkg + path.sep), "Output must be outside the input package");
await mkdir(path.dirname(dest), { recursive: true });
const dir = await mkdtemp(path.join(target, "native-"));
const stage = await mkdtemp(`${dest}.staging-`);
try {
  run("cargo", [
    "build",
    "--release",
    "--locked",
    "--manifest-path",
    path.join(import.meta.dir, "Cargo.toml"),
    "-p",
    "ibex-aot-codegen",
    "--target-dir",
    target,
  ]);
  await compile(dir);
  run("cargo", ["build", "--release", "--locked", "-p", "zgui-host", "--target-dir", hostTarget], {
    env: { ...process.env, ZGUI_AOT_DIR: dir },
  });
  await cp(pkg, stage, {
    recursive: true,
    filter: file => file !== path.join(pkg, "bin/zgui-host"),
  });
  const host = path.join(stage, "bin/zgui-host");
  await copyFile(path.join(hostTarget, "release/zgui-host"), host);
  run(host, ["preflight", "--bundle", path.join(stage, "bundle")], {
    env: { ...process.env, ZGUI_AOT_TRACE: "1" },
  });
  await rename(stage, dest);
} finally {
  await rm(dir, { recursive: true, force: true });
  await rm(stage, { recursive: true, force: true });
}
