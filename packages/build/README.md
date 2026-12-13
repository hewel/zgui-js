# `@hewel/zgui-build`

Programmatic build, watch, typecheck, dev, preview, host lookup, and packaging APIs for `zgui-js` on Bun (`>= 1.4.4`). Importing this package has no side effects and does not run the CLI or install signal handlers.

## Build and watch

```ts
import {
  buildApplication,
  resolveApplication,
  syncCssModuleTypes,
  watchApplication,
} from "@hewel/zgui-build";

const app = await resolveApplication("./my-app");
const options = {
  ...app,
  extraCapabilities: { namedSockets: ["status"] },
  capabilitiesFile: "./generated/plugin-capabilities.json",
  cssModuleInclude: ["../../packages/sdk/src", "../../plugins/*/src"],
};

await syncCssModuleTypes({ project: "./my-app/tsconfig.json", include: options.cssModuleInclude });
const { dist, manifest } = await buildApplication(app.app, options);

const watcher = watchApplication(app.app, {
  ...options,
  onSuccess: ({ manifest }) => console.log(manifest.buildId),
  onError: error => console.error(error),
});
await watcher.close();
```

`buildApplication` typechecks and publishes once. `watchApplication` runs an initial build and publishes each valid rebuild without replacing the last valid `dist` on failure. Call `watcher.close()` to release resources. Passing `bytecode: true` uses the resolved `zgui-host` to compile Ibex bytecode containers (`.ibc`) instead of shipping ES modules. The package requires a host with the matching `engineAbi`. Passing `preflight: true` requires windowless `zgui-host preflight`; `"auto"` runs it when a compatible prebuilt host is available.

## Dev, preview, and packaging

```ts
import { devApplication, previewApplication, resolveApplication } from "@hewel/zgui-build";

const app = await resolveApplication("./my-app");
const host = { hostRoot: "/path/to/zgui-js" };

await devApplication(app.app, { ...app, ...host, hostArgs: ["--exit-after-ms", "5000"] });
const status = await previewApplication(app.app, { ...app, ...host, out: "./preview-output" });
```

Both functions return the host process exit code and accept an `AbortSignal`. `previewApplication` rejects on build or host setup errors and requires a non-existent `out` path. `packageApplication` bundles the verified `zgui-host` executable, sealed package, launcher script, optional `.desktop` entry, and `licenses/` directory. It emits `.ibc` modules by default; set `bytecode: false` to package ES modules.

## Identity and capability overlays

If `package.json` omits `zgui.id`, the builder assigns `dev.example.<app>`. Explicit IDs must be nonempty strings without surrounding whitespace or control characters.

`extraCapabilities` and `capabilitiesFile` merge validated capabilities into the sealed manifest and build ID. Only the app's base `package.json` can set `sessionLock: true` or `singleInstance: true`. Build-time overlays setting either flag to `true` fail the build.

## Host lookup order

`resolveNativeHost` selects `zgui-host` in this order:

1. `hostExecutable` or `ZGUI_JS_HOST_EXECUTABLE`.
2. Explicit `hostRoot` (compiles via Cargo).
3. Installed `@hewel/zgui-host-<os>-<arch>` package verified against `host-manifest.json` and ABI version.
4. Autodetected local Cargo checkout containing `crates/zgui-host`.

See [Release and consumer verification guide](https://github.com/hewel/zgui-js/blob/main/docs/specs/release.md) for local two-repo `link:` development and `.tgz` snapshot testing.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
