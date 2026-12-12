// Run from the checkout with: bun tools/ibex-bench/run.mjs
import path from "node:path";
import { bundle, workspaceRoot } from "@hewel/zgui-build/internal";

const target = path.join(workspaceRoot, "target/ibex-bench");
const counter = path.join(workspaceRoot, "apps/examples/counter");
for (const [filename, entry, appDirectory, hostEntry] of [
  ["counter.mjs", path.join(counter, "src/main.tsx"), counter, true],
  ["workloads.mjs", path.join(import.meta.dir, "workloads.ts"), workspaceRoot, false],
]) {
  const { files, graph } = await bundle(entry, { appDirectory, hostEntry, filename });
  if (graph.chunks.length !== 1) throw new Error(`Expected a closed module for ${entry}`);
  // Don't invalidate the native AOT build for identical bundles.
  const output = Bun.file(path.join(target, filename));
  const bytes = files.get(filename);
  if (!(await output.exists()) || !bytes.equals(await output.bytes())) {
    await Bun.write(output, bytes);
  }
}

const bench = Bun.spawn(
  [
    "cargo",
    "run",
    "--release",
    "--locked",
    "--manifest-path",
    path.join(import.meta.dir, "Cargo.toml"),
    "--target-dir",
    target,
  ],
  {
    env: { ...process.env, MALLOC_CONF: "narenas:4,dirty_decay_ms:1000,muzzy_decay_ms:0" },
    stdout: "inherit",
    stderr: "inherit",
  },
);
process.exitCode = await bench.exited;
