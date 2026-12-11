import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { workspaceRoot } from "../../packages/build/src/internal.ts";
import {
  assertExpectedChannel,
  computeCanaryVersion,
  resolveDistTag,
} from "../../tools/release.ts";

const execute = promisify(execFile);
const releaseTool = path.join(workspaceRoot, "tools/release.ts");

test("computeCanaryVersion bumps stable patch, preserves prerelease base, and prefixes all-digit SHAs", () => {
  assert.equal(
    computeCanaryVersion("0.2.3", {
      timestamp: "20261212002015",
      sha: "0123456abcdef987654321",
    }),
    "0.2.4-canary.20261212002015.g0123456",
  );

  assert.equal(
    computeCanaryVersion("0.3.0-rc.1", {
      timestamp: "20261212002015",
      sha: "ABCDEF1234567",
    }),
    "0.3.0-canary.20261212002015.gabcdef1",
  );

  assert.throws(
    () =>
      computeCanaryVersion("0.2.3", {
        timestamp: "20261212002015",
        sha: "1234567",
        channel: "latest",
      }),
    /Invalid prerelease channel/,
  );

  assert.throws(
    () =>
      computeCanaryVersion("0.2.3", {
        timestamp: "00261212002015",
        sha: "1234567",
      }),
    /Invalid UTC timestamp/,
  );

  assert.throws(
    () =>
      computeCanaryVersion("0.2.3", {
        timestamp: "20261212002015",
        sha: "not-hex",
      }),
    /Invalid git commit SHA/,
  );
});

test("resolveDistTag and assertExpectedChannel guard canary publishing", () => {
  const canary = "0.2.4-canary.20261212002015.g0123456";
  assert.equal(resolveDistTag(canary), "canary");
  assert.throws(() => resolveDistTag(canary, "latest"), /Refusing to publish prerelease version/);

  assert.doesNotThrow(() => assertExpectedChannel(canary, "canary"));
  assert.throws(
    () => assertExpectedChannel("0.2.4", "canary"),
    /Expected prerelease channel "canary", got stable version 0\.2\.4/,
  );
  assert.throws(
    () => assertExpectedChannel("0.2.4-rc.1", "canary"),
    /Expected prerelease channel "canary", got "rc" in 0\.2\.4-rc\.1/,
  );
});

test("release.ts CLI enforces version --canary exclusivity and publish --expect-channel guard", async t => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), "zgui-release-canary-"));
  t.after(() => rm(tmpDir, { recursive: true, force: true }));

  await assert.rejects(
    execute(process.execPath, [releaseTool, "version", "--canary", "--set", "0.2.4"], {
      cwd: workspaceRoot,
    }),
    /either --set or --canary, not both/,
  );

  const stableManifest = path.join(tmpDir, "stable-manifest.json");
  await writeFile(
    stableManifest,
    JSON.stringify({
      schemaVersion: 1,
      version: "0.2.4",
      createdAt: "2026-12-12T00:00:00.000Z",
      packages: [
        "@hewel/zgui",
        "@hewel/zgui-services",
        "@hewel/zgui-build",
        "@hewel/zgui-host-linux-x64",
        "@hewel/zgui-cli",
        "create-zgui-js",
      ].map(name => ({
        name,
        version: "0.2.4",
        directory: "packages/ui",
        tarball: "dummy.tgz",
        bytes: 0,
        sha256: "sha256:00",
        integrity: "sha512-00",
      })),
    }),
  );

  await assert.rejects(
    execute(
      process.execPath,
      [
        releaseTool,
        "publish",
        "--manifest",
        stableManifest,
        "--expect-channel",
        "canary",
        "--dry-run",
      ],
      { cwd: workspaceRoot },
    ),
    /Expected prerelease channel "canary", got stable version 0\.2\.4/,
  );
});
