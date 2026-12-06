import { randomUUID } from "node:crypto";
import { lstat, mkdir, readdir, realpath, rename, rm, symlink, writeFile } from "node:fs/promises";
import path from "node:path";

export const BUILD_STATUS_FILE = ".zgui-build-status.json";
export const NATIVE_STATUS_FILE = ".zgui-native-status.json";
export const DEFAULT_RETAIN_GENERATIONS = 3;

const GENERATION_UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export type TypecheckStatus =
  | { status: "running"; diagnostics: null }
  | { status: "passed"; diagnostics: null }
  | { status: "failed"; diagnostics: string };

type BuildAttempt = {
  schemaVersion: 1;
  attemptId: string;
  app: string;
  previousDirectory: string | null;
  typecheck?: TypecheckStatus;
};

export type BuildStatus = BuildAttempt &
  (
    | { status: "building"; publicationDirectory: null; buildId: null; error: null }
    | { status: "published"; publicationDirectory: string; buildId: string; error: null }
    | {
        status: "failed";
        publicationDirectory: null;
        buildId: null;
        error: { code: "E_BUILD"; message: string };
      }
  );

export function resourcePath(name: string): string {
  if (
    !name ||
    name.includes("\\") ||
    name.includes("\0") ||
    name.startsWith("/") ||
    name.split("/").some(part => !part || part === "." || part === "..")
  ) {
    throw new Error(`Non-canonical resource path: ${name}`);
  }
  return name;
}

export async function activatePublication(
  appDirectory: string,
  packageDirectory: string,
): Promise<string> {
  const token = randomUUID();
  const link = path.join(appDirectory, `.dist-${token}`);
  const dist = path.join(appDirectory, "dist");
  try {
    try {
      const existing = await lstat(dist);
      if (!existing.isSymbolicLink())
        throw new Error("dist must be absent or a package symlink; refusing to overwrite it");
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    await symlink(path.relative(appDirectory, packageDirectory), link, "dir");
    // Linux rename replaces the symlink atomically. Prior candidates remain pinned for active readers.
    await rename(link, dist);
    return dist;
  } finally {
    await rm(link, { force: true });
  }
}

async function tryRealpath(target: string): Promise<string | null> {
  try {
    return await realpath(target);
  } catch {
    return null;
  }
}

function validateRetainGenerations(value: number | undefined): number {
  const retain = value ?? DEFAULT_RETAIN_GENERATIONS;
  if (!Number.isInteger(retain) || retain < 1) {
    throw new RangeError(`retainGenerations must be a positive integer (got ${String(value)})`);
  }
  return retain;
}

/**
 * Best-effort pruning of older `.zgui-generations/<uuid>` directories after a successful
 * activation. Never touches `.building-*` staging directories, non-UUID entries, symlinks,
 * the active `dist` target, or caller-pinned directories (such as the just-published and
 * immediate predecessor generations).
 */
export async function pruneGenerations(
  appDirectory: string,
  options?: {
    retainGenerations?: number | undefined;
    keep?: readonly (string | null | undefined)[] | undefined;
  },
): Promise<string[]> {
  const retain = validateRetainGenerations(options?.retainGenerations);
  const generations = path.join(appDirectory, ".zgui-generations");
  const generationsReal = await tryRealpath(generations);
  if (!generationsReal) return [];

  const pinned = new Set<string>();
  const pinDirectory = async (candidate: string | null | undefined): Promise<void> => {
    if (!candidate) return;
    const resolved = (await tryRealpath(candidate)) ?? path.resolve(candidate);
    if (path.dirname(resolved) === generationsReal) {
      pinned.add(path.basename(resolved));
    }
  };

  await pinDirectory(path.join(appDirectory, "dist"));
  for (const item of options?.keep ?? []) {
    await pinDirectory(item);
  }

  let entries;
  try {
    entries = await readdir(generationsReal, { withFileTypes: true });
  } catch {
    return [];
  }

  type Candidate = {
    name: string;
    fullPath: string;
    mtimeNs: bigint;
    ctimeNs: bigint;
  };
  const unpinned: Candidate[] = [];
  let pinnedPresent = 0;

  for (const entry of entries) {
    if (!entry.isDirectory() || !GENERATION_UUID_RE.test(entry.name)) continue;
    if (pinned.has(entry.name)) {
      pinnedPresent += 1;
      continue;
    }
    const fullPath = path.join(generationsReal, entry.name);
    try {
      const stats = await lstat(fullPath, { bigint: true });
      if (!stats.isDirectory()) continue;
      unpinned.push({
        name: entry.name,
        fullPath,
        mtimeNs: stats.mtimeNs,
        ctimeNs: stats.ctimeNs,
      });
    } catch {
      // Entry disappeared concurrently; ignore.
    }
  }

  unpinned.sort((a, b) => {
    if (a.mtimeNs !== b.mtimeNs) return a.mtimeNs > b.mtimeNs ? -1 : 1;
    if (a.ctimeNs !== b.ctimeNs) return a.ctimeNs > b.ctimeNs ? -1 : 1;
    return a.name > b.name ? -1 : a.name < b.name ? 1 : 0;
  });

  const keepUnpinned = Math.max(0, retain - pinnedPresent);
  const removed: string[] = [];
  for (const stale of unpinned.slice(keepUnpinned)) {
    try {
      await rm(stale.fullPath, { recursive: true, force: true });
      removed.push(stale.fullPath);
    } catch {
      // Best-effort GC must never fail an already-activated publication.
    }
  }
  return removed;
}

export async function publishGeneration(
  appDirectory: string,
  files: ReadonlyMap<string, Uint8Array>,
  options?: {
    verify?: ((packageDirectory: string) => Promise<void>) | undefined;
    retainGenerations?: number | undefined;
  },
): Promise<string> {
  const retain = validateRetainGenerations(options?.retainGenerations);
  const generations = path.join(appDirectory, ".zgui-generations");
  await mkdir(generations, { recursive: true });
  const token = randomUUID();
  const staging = path.join(generations, `.building-${token}`);
  const generation = path.join(generations, token);
  let published = false;
  let previousTarget: string | null = null;
  try {
    await mkdir(staging);
    for (const [name, bytes] of files) {
      resourcePath(name);
      const destination = path.join(staging, name);
      await mkdir(path.dirname(destination), { recursive: true });
      await writeFile(destination, bytes, { flag: "wx" });
    }
    await rename(staging, generation);
    await options?.verify?.(generation);
    previousTarget = await tryRealpath(path.join(appDirectory, "dist"));
    const dist = await activatePublication(appDirectory, generation);
    published = true;
    try {
      await pruneGenerations(appDirectory, {
        retainGenerations: retain,
        keep: retain >= 2 ? [generation, previousTarget] : [generation],
      });
    } catch {
      // Best-effort pruning never invalidates a completed activation.
    }
    return dist;
  } finally {
    await rm(staging, { recursive: true, force: true });
    if (!published) await rm(generation, { recursive: true, force: true });
  }
}

export async function publishBuildStatus(appDirectory: string, status: BuildStatus): Promise<void> {
  const bytes = JSON.stringify(status) + "\n";
  if (Buffer.byteLength(bytes) > 16 * 1024) throw new Error("Build status exceeds 16 KiB");
  const temporary = path.join(appDirectory, `${BUILD_STATUS_FILE}.${randomUUID()}.tmp`);
  try {
    await writeFile(temporary, bytes, { flag: "wx" });
    await rename(temporary, path.join(appDirectory, BUILD_STATUS_FILE));
  } finally {
    await rm(temporary, { force: true });
  }
}
