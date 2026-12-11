#!/usr/bin/env bun
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { readdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(fileURLToPath(new URL("..", import.meta.url)));
const DEFAULT_BASELINE_REL = "tools/vendor-drift-baseline.json";
const NIRI_BLUR_XML_REL = "vendor/zgui-platform-wayland/src/driver/niri-blur-shape-v1.xml";
const NIRI_BLUR_XML_SHA256 = "b1118671ff88677d9acefb63c5894dbe241e003b435d28f7832eba84909dd352";

const THIN_HOOK_MAX_HUNK = 8;
const THIN_HOOK_MAX_ADDED = 40;
const THIN_HOOK_MAX_REMOVED = 20;

function classifyDefaultTrack(relPath) {
  if (
    relPath.startsWith("vendor/zgui-runtime/src/image_policy") ||
    relPath.startsWith("vendor/zgui-runtime/src/images/policy.rs")
  ) {
    return "track1-static-core";
  }
  if (
    relPath.includes("niri") ||
    relPath.includes("blur") ||
    relPath.includes("dmabuf") ||
    relPath.includes("lock") ||
    relPath.includes("external_frame")
  ) {
    return "track3-ext-hook";
  }
  return "track2-upstream-pr";
}

function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

async function listFilesRecursive(dir) {
  if (!existsSync(dir)) return [];
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await listFilesRecursive(full)));
    } else if (entry.isFile()) {
      files.push(full);
    }
  }
  files.sort();
  return files;
}

function parsePatchSection(cargoToml) {
  const match = cargoToml.match(
    /\[patch\."https:\/\/github\.com\/zortax\/zgui"\]([\s\S]*?)(?=\n\[|$)/,
  );
  const map = new Map();
  if (!match) return map;
  for (const line of match[1].split("\n")) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const entry = trimmed.match(/^([A-Za-z0-9_-]+)\s*=\s*\{\s*path\s*=\s*"([^"]+)"\s*\}/);
    if (entry) map.set(entry[1], entry[2]);
  }
  return map;
}

function parseCratesIoPathPatches(cargoToml) {
  const match = cargoToml.match(/\[patch\.crates-io\]([\s\S]*?)(?=\n\[|$)/);
  const map = new Map();
  if (!match) return map;
  for (const line of match[1].split("\n")) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const entry = trimmed.match(/^([A-Za-z0-9_-]+)\s*=\s*\{\s*path\s*=\s*"([^"]+)"\s*\}/);
    if (entry) map.set(entry[1], entry[2]);
  }
  return map;
}

function isZguiCrateName(name) {
  return name === "zgui" || name.startsWith("zgui-");
}

function resolveMetadataAndUpstream(root, vendorCrateSet, cratesIoForkSet) {
  const proc = Bun.spawnSync(
    [
      "cargo",
      "metadata",
      "--locked",
      "--offline",
      "--format-version",
      "1",
      "--filter-platform",
      "x86_64-unknown-linux-gnu",
    ],
    {
      cwd: root,
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  if (!proc.success) {
    throw new Error(`cargo metadata failed: ${proc.stderr.toString("utf8").trim()}`);
  }
  const metadata = JSON.parse(proc.stdout.toString("utf8"));
  let upstreamDir = null;
  const seenWatchedCrates = new Map();
  const duplicatePackages = [];
  const unpatchedPackages = [];
  for (const pkg of metadata.packages ?? []) {
    const watchedZgui = isZguiCrateName(pkg.name);
    const watchedFork = cratesIoForkSet.has(pkg.name);
    if (watchedZgui || watchedFork) {
      const prev = seenWatchedCrates.get(pkg.name);
      if (prev && prev !== pkg.id) {
        duplicatePackages.push(`root: ${pkg.name}: ${prev} vs ${pkg.id}`);
      } else {
        seenWatchedCrates.set(pkg.name, pkg.id);
      }
      if ((vendorCrateSet.has(pkg.name) || watchedFork) && pkg.source !== null) {
        unpatchedPackages.push(`root: ${pkg.name} resolved from ${pkg.source}`);
      }
    }
    if (
      upstreamDir === null &&
      typeof pkg.source === "string" &&
      pkg.source.startsWith("git+https://github.com/zortax/zgui") &&
      typeof pkg.manifest_path === "string"
    ) {
      const candidate = path.resolve(path.dirname(pkg.manifest_path), "../..");
      if (existsSync(path.join(candidate, "crates"))) {
        upstreamDir = candidate;
      }
    }
  }
  return { upstreamDir, duplicatePackages, unpatchedPackages };
}

function auditVendorWorkspaceMetadata(root, crate, vendorCrateSet, cratesIoForkSet) {
  const manifestPath = path.join(root, "vendor", crate, "Cargo.toml");
  const proc = Bun.spawnSync(
    [
      "cargo",
      "metadata",
      "--manifest-path",
      manifestPath,
      "--offline",
      "--format-version",
      "1",
      "--filter-platform",
      "x86_64-unknown-linux-gnu",
    ],
    {
      cwd: root,
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  if (!proc.success) {
    return {
      duplicatePackages: [],
      unpatchedPackages: [],
      error: `vendor/${crate}/Cargo.toml cargo metadata failed: ${proc.stderr.toString("utf8").trim()}`,
    };
  }
  const metadata = JSON.parse(proc.stdout.toString("utf8"));
  const seenWatchedCrates = new Map();
  const duplicatePackages = [];
  const unpatchedPackages = [];
  for (const pkg of metadata.packages ?? []) {
    const watchedZgui = isZguiCrateName(pkg.name);
    const watchedFork = cratesIoForkSet.has(pkg.name);
    // Standalone crates.io forks (such as `vendor/parley`) intentionally pull their unmodified
    // upstream counterpart (`parley_upstream`) in `[dev-dependencies]` for bit-for-bit twin gates.
    if (watchedFork && crate === pkg.name) {
      continue;
    }
    if (watchedZgui || watchedFork) {
      const prev = seenWatchedCrates.get(pkg.name);
      if (prev && prev !== pkg.id) {
        duplicatePackages.push(`vendor/${crate}: ${pkg.name}: ${prev} vs ${pkg.id}`);
      } else {
        seenWatchedCrates.set(pkg.name, pkg.id);
      }
      if ((vendorCrateSet.has(pkg.name) || watchedFork) && pkg.source !== null) {
        unpatchedPackages.push(
          `vendor/${crate}/Cargo.toml: missing sibling [patch] for ${pkg.name} (resolved from ${pkg.source})`,
        );
      }
    }
  }
  return { duplicatePackages, unpatchedPackages, error: null };
}

function computeFileDiff(upstreamPath, vendorPath) {
  const proc = Bun.spawnSync(
    ["git", "diff", "--no-index", "--unified=0", "--", upstreamPath, vendorPath],
    { stdin: "ignore", stdout: "pipe", stderr: "pipe" },
  );
  const diffText = proc.stdout.toString("utf8");
  let added = 0;
  let removed = 0;
  let maxHunkAdded = 0;
  let allHunksNameExt = true;
  let sawExtReference = false;
  let sawVisibilityOnlyHunk = false;

  let inHunk = false;
  let hunkAddedLines = [];
  let hunkRemovedLines = [];

  const flushHunk = () => {
    if (!inHunk || (hunkAddedLines.length === 0 && hunkRemovedLines.length === 0)) return;
    if (hunkAddedLines.length === 0) {
      allHunksNameExt = false;
      return;
    }
    const isVisibilityOnly =
      hunkAddedLines.length === hunkRemovedLines.length &&
      hunkAddedLines.every((line, idx) => {
        const normAdd = line.replace(/\bpub\((?:crate|super)\)\s+/g, "").trim();
        const normRem = hunkRemovedLines[idx].replace(/\bpub\((?:crate|super)\)\s+/g, "").trim();
        return normAdd === normRem;
      });
    if (isVisibilityOnly) {
      sawVisibilityOnlyHunk = true;
      return;
    }
    if (hunkAddedLines.length > maxHunkAdded) {
      maxHunkAdded = hunkAddedLines.length;
    }
    const nonBlankOrComment = hunkAddedLines.filter(l => {
      const t = l.trim();
      return t.length > 0 && !t.startsWith("//");
    });
    if (nonBlankOrComment.length > 0) {
      const mentionsExt = hunkAddedLines.some(l =>
        /\b(?:crate::ext::|(?:pub\s+)?mod\s+ext\b|ext_[A-Za-z0-9_]+)/.test(l),
      );
      if (mentionsExt) sawExtReference = true;
      else allHunksNameExt = false;
    } else {
      allHunksNameExt = false;
    }
  };

  for (const rawLine of diffText.split("\n")) {
    if (rawLine.startsWith("@@ ")) {
      flushHunk();
      inHunk = true;
      hunkAddedLines = [];
      hunkRemovedLines = [];
      continue;
    }
    if (!inHunk) continue;
    if (rawLine.startsWith("+") && !rawLine.startsWith("+++")) {
      added += 1;
      hunkAddedLines.push(rawLine.slice(1));
    } else if (rawLine.startsWith("-") && !rawLine.startsWith("---")) {
      removed += 1;
      hunkRemovedLines.push(rawLine.slice(1));
    }
  }
  flushHunk();
  return {
    added,
    removed,
    maxHunkAdded,
    allHunksNameExt: allHunksNameExt && (sawExtReference || sawVisibilityOnlyHunk),
  };
}

export async function checkVendorDrift({
  root = repoRoot,
  upstreamDir: explicitUpstreamDir,
  baselinePath = path.join(root, DEFAULT_BASELINE_REL),
  writeBaseline = false,
} = {}) {
  const errors = [];
  const rootCargoToml = await readFile(path.join(root, "Cargo.toml"), "utf8");
  const revMatch = rootCargoToml.match(
    /zgui\s*=\s*\{\s*git\s*=\s*"https:\/\/github\.com\/zortax\/zgui",\s*rev\s*=\s*"([0-9a-f]{40})"/,
  );
  if (!revMatch) {
    errors.push("Root Cargo.toml is missing pinned zortax/zgui 40-char rev");
  }
  const expectedRev = revMatch?.[1] ?? "";

  const excludeMatch = rootCargoToml.match(/exclude\s*=\s*\[([^\]]+)\]/s);
  const excluded = new Set(
    excludeMatch ? [...excludeMatch[1].matchAll(/"vendor\/([^"]+)"/g)].map(m => m[1]) : [],
  );
  const rootPatches = parsePatchSection(rootCargoToml);
  const rootCratesIoPatches = parseCratesIoPathPatches(rootCargoToml);

  const vendorDir = path.join(root, "vendor");
  const allVendorDirs = [];
  for (const entry of await readdir(vendorDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    if (existsSync(path.join(vendorDir, entry.name, "Cargo.toml"))) {
      allVendorDirs.push(entry.name);
    }
  }
  allVendorDirs.sort();
  const vendorCrates = allVendorDirs.filter(isZguiCrateName);
  const cratesIoForks = allVendorDirs.filter(name => !isZguiCrateName(name));
  const vendorCrateSet = new Set(vendorCrates);
  const cratesIoForkSet = new Set(cratesIoForks);

  for (const crate of allVendorDirs) {
    if (!excluded.has(crate)) {
      errors.push(`vendor/${crate} missing from root Cargo.toml [workspace].exclude`);
    }
    if (isZguiCrateName(crate)) {
      if (rootPatches.get(crate) !== `vendor/${crate}`) {
        errors.push(
          `vendor/${crate} missing or mismatched in root [patch."https://github.com/zortax/zgui"]`,
        );
      }
    } else if (rootCratesIoPatches.get(crate) !== `vendor/${crate}`) {
      errors.push(`vendor/${crate} missing or mismatched in root [patch.crates-io]`);
    }
    if (!existsSync(path.join(vendorDir, crate, "LICENSE"))) {
      errors.push(`vendor/${crate} is missing LICENSE`);
    }
    const crateToml = await readFile(path.join(vendorDir, crate, "Cargo.toml"), "utf8");
    if (!/^\[workspace\]/m.test(crateToml)) {
      errors.push(`vendor/${crate}/Cargo.toml must declare standalone [workspace]`);
    }
    for (const gitRef of crateToml.matchAll(
      /git\s*=\s*"https:\/\/github\.com\/zortax\/zgui",\s*rev\s*=\s*"([^"]+)"/g,
    )) {
      if (gitRef[1] !== expectedRev) {
        errors.push(
          `vendor/${crate}/Cargo.toml pins zortax/zgui rev ${gitRef[1]} !== ${expectedRev}`,
        );
      }
    }
    const cratePatches = parsePatchSection(crateToml);
    for (const [patchedName, relTarget] of cratePatches) {
      const validSelf = patchedName === crate && relTarget === ".";
      const validSibling = relTarget === `../${patchedName}`;
      if (!vendorCrateSet.has(patchedName) || (!validSelf && !validSibling)) {
        errors.push(
          `vendor/${crate}/Cargo.toml invalid sibling patch: ${patchedName} = "${relTarget}"`,
        );
      }
    }
    const crateIoPatches = parseCratesIoPathPatches(crateToml);
    for (const [patchedName, relTarget] of crateIoPatches) {
      const validSelf = patchedName === crate && relTarget === ".";
      const validSibling = relTarget === `../${patchedName}`;
      if (!cratesIoForkSet.has(patchedName) || (!validSelf && !validSibling)) {
        errors.push(
          `vendor/${crate}/Cargo.toml invalid crates.io sibling patch: ${patchedName} = "${relTarget}"`,
        );
      }
    }
  }

  const recalcPath = path.join(root, "vendor/zgui-style/src/driver/recalc.rs");
  if (!existsSync(recalcPath)) {
    errors.push("Missing vendor/zgui-style/src/driver/recalc.rs");
  } else {
    const recalcHead = (await readFile(recalcPath, "utf8")).slice(0, 512);
    if (!recalcHead.includes("MPL-2.0") && !recalcHead.includes("Mozilla Public License")) {
      errors.push("vendor/zgui-style/src/driver/recalc.rs must retain its MPL-2.0 header");
    }
  }

  const niriXmlPath = path.join(root, NIRI_BLUR_XML_REL);
  if (!existsSync(niriXmlPath)) {
    errors.push(`Missing ${NIRI_BLUR_XML_REL}`);
  } else {
    const actualDigest = sha256Hex(await readFile(niriXmlPath));
    if (actualDigest !== NIRI_BLUR_XML_SHA256) {
      errors.push(
        `${NIRI_BLUR_XML_REL} SHA-256 mismatch: expected ${NIRI_BLUR_XML_SHA256}, got ${actualDigest}`,
      );
    }
  }

  const {
    upstreamDir: metadataUpstream,
    duplicatePackages,
    unpatchedPackages,
  } = resolveMetadataAndUpstream(root, vendorCrateSet, cratesIoForkSet);
  for (const dup of duplicatePackages) {
    errors.push(`Duplicate vendored package in cargo metadata graph: ${dup}`);
  }
  for (const unpatched of unpatchedPackages) {
    errors.push(`Unpatched vendored package in cargo metadata graph: ${unpatched}`);
  }
  for (const crate of allVendorDirs) {
    const vendorAudit = auditVendorWorkspaceMetadata(root, crate, vendorCrateSet, cratesIoForkSet);
    if (vendorAudit.error) errors.push(vendorAudit.error);
    for (const dup of vendorAudit.duplicatePackages) {
      errors.push(`Duplicate vendored package in cargo metadata graph: ${dup}`);
    }
    for (const unpatched of vendorAudit.unpatchedPackages) {
      errors.push(unpatched);
    }
  }
  const upstreamDir = explicitUpstreamDir ? path.resolve(explicitUpstreamDir) : metadataUpstream;
  if (!upstreamDir || !existsSync(path.join(upstreamDir, "crates"))) {
    errors.push("Unable to locate pinned upstream zortax/zgui checkout");
    return { ok: false, errors, stats: null };
  }

  let baselineEntries = {};
  if (!writeBaseline && existsSync(baselinePath)) {
    const parsed = JSON.parse(await readFile(baselinePath, "utf8"));
    baselineEntries = parsed.files ?? {};
  }

  const observedDrift = {};
  let extFilesCount = 0;
  let thinHookFilesCount = 0;
  let identicalFilesCount = 0;
  let totalAdded = 0;
  let totalRemoved = 0;

  for (const crate of vendorCrates) {
    const vendorSrc = path.join(vendorDir, crate, "src");
    const upstreamSrc = path.join(upstreamDir, "crates", crate, "src");
    const crateHasExt =
      existsSync(path.join(vendorSrc, "ext")) || existsSync(path.join(vendorSrc, "ext.rs"));
    const files = await listFilesRecursive(vendorSrc);
    const vendorRelSet = new Set(files.map(f => path.relative(vendorSrc, f)));

    for (const fullPath of files) {
      const subRel = path.relative(vendorSrc, fullPath).replace(/\\/g, "/");
      const repoRel = `vendor/${crate}/src/${subRel}`;
      const isRust = subRel.endsWith(".rs");
      const inExt = subRel === "ext.rs" || subRel.startsWith("ext/");
      const sourceText = isRust ? await readFile(fullPath, "utf8") : "";

      if (isRust && /\buse\s+(?:crate|super|self)?(?:::[A-Za-z0-9_]+)*::ext::\*/.test(sourceText)) {
        errors.push(`${repoRel}: glob import from ext::* is forbidden`);
      }

      if (inExt) {
        extFilesCount += 1;
        continue;
      }

      if (isRust) {
        for (const useMatch of sourceText.matchAll(
          /^\s*(pub(?:\([^)]+\))?\s+)?use\s+crate::ext::/gm,
        )) {
          // Only crate root `src/lib.rs` may publicly re-export specific `crate::ext::...` items.
          if (subRel !== "lib.rs" || useMatch[1]?.trim() !== "pub") {
            errors.push(
              `${repoRel}: files outside src/ext/ must call crate::ext::... by full path instead of importing it`,
            );
            break;
          }
        }
      }

      const upstreamFile = path.join(upstreamSrc, subRel);
      if (!existsSync(upstreamFile)) {
        const lines = isRust
          ? sourceText.split("\n").length
          : (await readFile(fullPath)).byteLength;
        totalAdded += lines;
        observedDrift[repoRel] = {
          status: "added",
          track: baselineEntries[repoRel]?.track ?? classifyDefaultTrack(repoRel),
          maxAdded: lines,
          maxRemoved: 0,
        };
        if (!writeBaseline) {
          const allowed = baselineEntries[repoRel];
          if (!allowed || allowed.status !== "added") {
            errors.push(
              `${repoRel}: new files in vendor/*/src/ must live under src/ext/ (or crates/zgui-static-core)`,
            );
          } else if (lines > allowed.maxAdded) {
            errors.push(
              `${repoRel}: added file grew beyond baseline (${lines} > ${allowed.maxAdded})`,
            );
          }
        }
        continue;
      }

      const [vendorBytes, upstreamBytes] = await Promise.all([
        readFile(fullPath),
        readFile(upstreamFile),
      ]);
      if (Buffer.compare(vendorBytes, upstreamBytes) === 0) {
        identicalFilesCount += 1;
        continue;
      }

      const diff = computeFileDiff(upstreamFile, fullPath);
      totalAdded += diff.added;
      totalRemoved += diff.removed;

      const passesThinHook =
        isRust &&
        crateHasExt &&
        diff.maxHunkAdded <= THIN_HOOK_MAX_HUNK &&
        diff.added <= THIN_HOOK_MAX_ADDED &&
        diff.removed <= THIN_HOOK_MAX_REMOVED &&
        diff.allHunksNameExt;

      if (passesThinHook) {
        thinHookFilesCount += 1;
        continue;
      }

      observedDrift[repoRel] = {
        status: "modified",
        track: baselineEntries[repoRel]?.track ?? classifyDefaultTrack(repoRel),
        maxAdded: diff.added,
        maxRemoved: diff.removed,
      };

      if (!writeBaseline) {
        const allowed = baselineEntries[repoRel];
        if (!allowed) {
          errors.push(
            `${repoRel}: modified upstream file exceeds src/ext/ thin-hook budget (+${diff.added}/-${diff.removed}, maxHunk=${diff.maxHunkAdded}, namesExt=${diff.allHunksNameExt})`,
          );
        } else if (diff.added > allowed.maxAdded || diff.removed > allowed.maxRemoved) {
          errors.push(
            `${repoRel}: patch drift exceeded baseline (+${diff.added}/-${diff.removed} vs ceiling +${allowed.maxAdded}/-${allowed.maxRemoved})`,
          );
        }
      }
    }

    for (const upstreamFull of await listFilesRecursive(upstreamSrc)) {
      const subRel = path.relative(upstreamSrc, upstreamFull).replace(/\\/g, "/");
      if (!vendorRelSet.has(subRel)) {
        const repoRel = `vendor/${crate}/src/${subRel}`;
        observedDrift[repoRel] = {
          status: "deleted",
          track: baselineEntries[repoRel]?.track ?? "track2-upstream-pr",
          maxAdded: 0,
          maxRemoved: 0,
        };
        if (!writeBaseline && baselineEntries[repoRel]?.status !== "deleted") {
          errors.push(`${repoRel}: upstream source file was deleted without allowlist record`);
        }
      }
    }
  }

  if (writeBaseline) {
    const sortedFiles = Object.fromEntries(
      Object.entries(observedDrift).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
    );
    const payload = {
      schemaVersion: 1,
      upstreamRepository: "https://github.com/zortax/zgui",
      upstreamRevision: expectedRev,
      files: sortedFiles,
    };
    await writeFile(baselinePath, `${JSON.stringify(payload, null, 2)}\n`, "utf8");
  }

  const stats = {
    upstreamRevision: expectedRev,
    upstreamDir,
    vendorCrates: vendorCrates.length,
    cratesIoForks: cratesIoForks.length,
    identicalFilesCount,
    extFilesCount,
    thinHookFilesCount,
    baselinedFilesCount: Object.keys(observedDrift).length,
    totalAdded,
    totalRemoved,
  };

  return { ok: errors.length === 0, errors, stats };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  let reportOnly = false;
  let writeBaseline = false;
  let upstreamDir;
  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (arg === "--report") reportOnly = true;
    else if (arg === "--write-baseline") writeBaseline = true;
    else if (arg === "--upstream" && i + 1 < args.length) {
      upstreamDir = args[i + 1];
      i += 1;
    } else {
      console.error(
        `Usage: bun tools/check-vendor-drift.mjs [--report] [--write-baseline] [--upstream <DIR>]`,
      );
      process.exit(2);
    }
  }

  const result = await checkVendorDrift({ upstreamDir, writeBaseline });
  if (result.stats) {
    const s = result.stats;
    console.log(
      `vendor-drift: crates=${s.vendorCrates} cratesIoForks=${s.cratesIoForks} identical=${s.identicalFilesCount} ext=${s.extFilesCount} thinHooks=${s.thinHookFilesCount} baselined=${s.baselinedFilesCount} (+${s.totalAdded}/-${s.totalRemoved}) rev=${s.upstreamRevision.slice(0, 8)}`,
    );
  }
  if (!result.ok) {
    for (const err of result.errors) console.error(`  - ${err}`);
    if (!reportOnly) process.exit(1);
  }
}
