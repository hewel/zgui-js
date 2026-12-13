import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { chmod, copyFile, lstat, mkdtemp, rm, stat } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { probeNativeHost, requireIbexHostAbi } from "../build/src/host.ts";

const pkgDir = path.dirname(fileURLToPath(import.meta.url));
const pkgJson = JSON.parse(readFileSync(path.join(pkgDir, "package.json"), "utf8")) as {
  name: string;
  version: string;
};

const binaries = ["bin/zgui-host", "bin/zgui-static-render"];

const requiredFiles = [
  ...binaries,
  "host-manifest.json",
  "index.js",
  "index.d.ts",
  "README.md",
  "LICENSE",
  "NOTICE",
  "THIRD_PARTY_NOTICES.md",
];

for (const rel of requiredFiles) {
  const full = path.join(pkgDir, rel);
  if (!existsSync(full)) {
    throw new Error(
      `Refusing to pack ${pkgJson.name}: missing required file ${rel}. Stage a compiled binary first via tools/stage-host-package.ts.`,
    );
  }
}

for (const rel of binaries) {
  const info = await lstat(path.join(pkgDir, rel));
  if (!info.isFile() || (info.mode & 0o111) === 0) {
    throw new Error(`Refusing to pack ${pkgJson.name}: ${rel} is not an executable file.`);
  }
}

const manifest = JSON.parse(readFileSync(path.join(pkgDir, "host-manifest.json"), "utf8")) as {
  schemaVersion?: unknown;
  package?: unknown;
  platform?: unknown;
  version?: unknown;
  hostApiVersion?: unknown;
  bundleSchemaVersion?: unknown;
  sha256?: unknown;
  bytes?: unknown;
  libc?: unknown;
};

const binaryPath = path.join(pkgDir, "bin/zgui-host");
const info = await stat(binaryPath);
const digest = `sha256:${createHash("sha256").update(readFileSync(binaryPath)).digest("hex")}`;

if (
  manifest.schemaVersion !== 1 ||
  manifest.package !== pkgJson.name ||
  manifest.platform !== "linux-x64" ||
  manifest.version !== pkgJson.version ||
  manifest.hostApiVersion !== 1 ||
  manifest.bundleSchemaVersion !== 2 ||
  manifest.bytes !== info.size ||
  manifest.sha256 !== digest
) {
  throw new Error(
    `Refusing to pack ${pkgJson.name}: host-manifest.json does not match staged bin/zgui-host or package version ${pkgJson.version}.`,
  );
}

const tempDir = await mkdtemp(path.join(os.tmpdir(), "zgui-host-prepack-"));
try {
  const copied = path.join(tempDir, "zgui-host");
  await copyFile(binaryPath, copied);
  await chmod(copied, 0o755);
  const reported = probeNativeHost(copied);
  requireIbexHostAbi(reported, copied);
  if (reported.version !== pkgJson.version || reported.platform !== "linux-x64") {
    throw new Error(
      `Refusing to pack ${pkgJson.name}: copied binary ABI/version mismatch: ${JSON.stringify(reported)}`,
    );
  }
} finally {
  await rm(tempDir, { recursive: true, force: true });
}
