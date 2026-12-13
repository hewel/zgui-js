import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { readdir, readFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { workspaceRoot } from "../../packages/build/src/build.ts";
import { checkVendorDrift } from "../../tools/check-vendor-drift.mjs";

test("tools/test-vendor.mjs stays in parity with Cargo.toml excludes and vendor/* crates", async () => {
  const [cargoToml, runnerSource] = await Promise.all([
    readFile(path.join(workspaceRoot, "Cargo.toml"), "utf8"),
    readFile(path.join(workspaceRoot, "tools/test-vendor.mjs"), "utf8"),
  ]);

  const registeredCrates = new Set();
  const registeredTests = new Set();
  for (const block of runnerSource.matchAll(/\{\s*crate:\s*"([^"]+)",\s*args:\s*\[([^\]]+)\]/gs)) {
    const crate = block[1];
    registeredCrates.add(crate);
    const argTokens = [...block[2].matchAll(/"([^"]+)"/g)].map(match => match[1]);
    for (let i = 0; i < argTokens.length; i += 1) {
      if (argTokens[i] === "--test" && i + 1 < argTokens.length) {
        const testName = argTokens[i + 1];
        const filePath = path.join(workspaceRoot, "vendor", crate, "tests", `${testName}.rs`);
        assert.ok(
          existsSync(filePath),
          `missing test target: vendor/${crate}/tests/${testName}.rs`,
        );
        registeredTests.add(`${crate}:${testName}`);
        i += 1;
      }
    }
  }

  assert.ok(registeredCrates.has("ibex"), "register the Ibex workspace in tools/test-vendor.mjs");
  const excludeMatch = cargoToml.match(/exclude\s*=\s*\[([^\]]+)\]/s);
  assert.ok(excludeMatch, "Cargo.toml must declare [workspace] exclude");
  const excludedCrates = new Set();
  for (const entry of excludeMatch[1].matchAll(/"vendor\/([^"]+)"/g)) {
    const crate = entry[1];
    excludedCrates.add(crate);
    assert.ok(registeredCrates.has(crate), `vendor/${crate} missing from tools/test-vendor.mjs`);
  }
  for (const entry of await readdir(path.join(workspaceRoot, "vendor"), { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    if (!existsSync(path.join(workspaceRoot, "vendor", entry.name, "Cargo.toml"))) continue;
    assert.ok(
      excludedCrates.has(entry.name),
      `vendor/${entry.name} missing from workspace exclude`,
    );
  }
  assert.ok(
    registeredTests.has("zgui-render-wgpu:dmabuf_import"),
    "register zgui-render-wgpu:dmabuf_import in tools/test-vendor.mjs",
  );
  assert.ok(
    registeredTests.has("cephal:incremental"),
    "register cephal:incremental twin gate in tools/test-vendor.mjs",
  );
  assert.ok(
    registeredTests.has("parley:parley_twin"),
    "register parley:parley_twin twin gate in tools/test-vendor.mjs",
  );
});

test("tools/check-vendor-drift.mjs enforces multi-root patch parity, license pins, and src/ext/ drift ceilings", async () => {
  const result = await checkVendorDrift({ root: workspaceRoot });
  assert.equal(result.ok, true, `vendor drift gate failed:\n${result.errors.join("\n")}`);
  assert.equal(result.stats.vendorCrates, 22);
  assert.equal(result.stats.cratesIoForks, 2);
  assert.equal(result.stats.engineWorkspaces, 1);
  assert.ok(
    result.stats.extFilesCount >= 6,
    "expected src/ext/ modules in zgui-layout and zgui-render-wgpu",
  );
  assert.ok(result.stats.thinHookFilesCount >= 2, "expected thin-hook upstream files");
});
