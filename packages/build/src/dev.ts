import type { ApplicationWatcher, DevApplicationOptions } from "./index.ts";
import path from "node:path";
import type { EventEmitter } from "node:events";
import { prepareNativeHost, resolveNativeHost, runNativeHost } from "./host.ts";
import { workspaceRoot } from "./sdk.ts";
import { watchApplication } from "./watch.ts";

interface DevDependencies {
  watch?: typeof watchApplication;
  prepare?: typeof prepareNativeHost;
  run?: typeof runNativeHost;
  signals?: Pick<EventEmitter, "on" | "removeListener">;
  log?: (message: unknown) => void;
}

function errorMessage(error: unknown) {
  return (
    (error !== null && typeof error === "object" && "message" in error
      ? error.message
      : undefined) ?? String(error)
  );
}

/** Own one publication watcher and one native session; return only after both have stopped.
 * The optional third argument supplies lifecycle boundaries for deterministic embedding/tests.
 */
export async function devApplication(
  app: string,
  {
    root = workspaceRoot,
    appDirectory = path.join(root, "apps/examples", app),
    hostArgs = [],
    hostCwd,
    hostRoot,
    hostExecutable,
    hostSearchFrom,
    preflight,
    strictTypecheck = false,
    headless = false,
    mode = "desktop",
    extraCapabilities,
    capabilitiesFile,
    cssModuleInclude,
    signal,
  }: DevApplicationOptions = {},
  {
    watch = watchApplication,
    prepare = prepareNativeHost,
    run = runNativeHost,
    signals,
    log = message => console.error(message),
  }: DevDependencies = {},
) {
  const explicitHostRoot = hostRoot === undefined ? undefined : path.resolve(hostRoot);
  const defaultRunRoot = explicitHostRoot ?? path.resolve(root);
  appDirectory = path.resolve(appDirectory);
  const controller = new AbortController();
  const published = Promise.withResolvers<string>();
  const stopped = Promise.withResolvers<void>();
  let exitCode: number | undefined;
  let watcher: ApplicationWatcher | undefined;
  let startup: Promise<void> | undefined;
  const stop = (code: number, reason?: unknown) => {
    if (exitCode !== undefined) return;
    exitCode = code;
    controller.abort(reason);
    stopped.resolve();
  };
  const interrupt = () => stop(130, "SIGINT");
  const terminate = () => stop(143, "SIGTERM");
  const abort = () => stop(signal?.reason === "SIGINT" ? 130 : 143, signal?.reason);
  const fail = (error: unknown) => {
    if (controller.signal.aborted) return;
    log(errorMessage(error));
    stop(
      error !== null &&
        typeof error === "object" &&
        "exitCode" in error &&
        typeof error.exitCode === "number"
        ? error.exitCode
        : 1,
    );
  };
  signal?.addEventListener("abort", abort, { once: true });
  signals?.on("SIGINT", interrupt);
  signals?.on("SIGTERM", terminate);
  if (signal?.aborted) abort();
  try {
    if (controller.signal.aborted) return exitCode ?? 143;
    if (mode !== "desktop" && mode !== "preview")
      throw new Error(`Unknown development mode: ${String(mode)}`);
    if (headless && mode !== "desktop")
      throw new Error("--headless cannot be combined with preview development mode");
    watcher = watch(app, {
      root,
      appDirectory,
      development: mode === "desktop",
      strictTypecheck,
      preflight,
      hostRoot,
      hostExecutable,
      hostSearchFrom,
      extraCapabilities,
      capabilitiesFile,
      cssModuleInclude,
      signal: controller.signal,
      onSuccess(result) {
        if (controller.signal.aborted) return;
        log(`Published ${result.dist} ${result.manifest.buildId}`);
        published.resolve(result.dist);
      },
      onError(error) {
        if (!controller.signal.aborted) log(errorMessage(error));
      },
      onTypecheck(event) {
        if (controller.signal.aborted) return;
        if (event.status === "failed") {
          log(`[typecheck] ${event.diagnostics}`);
        }
      },
    });
    startup = (async () => {
      try {
        if (controller.signal.aborted) return;
        let executable: string;
        let runRoot = defaultRunRoot;
        if (hostExecutable === undefined && prepare !== prepareNativeHost) {
          executable = await prepare({ root: defaultRunRoot, signal: controller.signal });
        } else {
          const resolvedHost = await resolveNativeHost({
            hostExecutable,
            hostRoot: explicitHostRoot,
            root,
            cwd: appDirectory,
            searchFrom: hostSearchFrom,
            signal: controller.signal,
          });
          executable = resolvedHost.executable;
          runRoot = resolvedHost.runRoot;
        }
        if (controller.signal.aborted) return;
        const dist = await Promise.race([published.promise, stopped.promise]);
        if (controller.signal.aborted) return;
        // Launch from this single startup path, never from a rebuild callback.
        const extraHostArgs =
          headless && !hostArgs.includes("--headless") ? ["--headless", ...hostArgs] : hostArgs;
        const args =
          mode === "preview"
            ? ["preview", "watch", "--bundle", dist!, ...extraHostArgs]
            : ["--bundle", dist!, "--watch", ...extraHostArgs];
        stop(await run(executable, args, { root: hostCwd ?? runRoot, signal: controller.signal }));
      } catch (error) {
        fail(error);
      }
    })();
    await stopped.promise;
  } catch (error) {
    fail(error);
  } finally {
    controller.abort();
    const cleanup = await Promise.allSettled([
      startup,
      Promise.resolve().then(() => watcher?.close()),
    ]);
    for (const result of cleanup) {
      if (result.status === "rejected") {
        log(errorMessage(result.reason));
        if (exitCode === 0 || exitCode === undefined) exitCode = 1;
      }
    }
    signal?.removeEventListener("abort", abort);
    signals?.removeListener("SIGINT", interrupt);
    signals?.removeListener("SIGTERM", terminate);
  }
  return exitCode ?? 1;
}
