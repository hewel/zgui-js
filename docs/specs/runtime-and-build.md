# Runtime and build specification

This specification defines the build pipeline, sealed package format, QuickJS execution contract, resource profiles, memory guardrails, development loop, and visual inspector.

## Build pipeline and package sealing

`@hewel/zgui-build` compiles applications into immutable directories under `.zgui-generations/` and atomically updates the `dist` symlink on success. Editing files inside an already published directory is unsupported.

1. **JSX lowering.** `@solidjs/compiler` compiles JSX and TSX modules with `generate: "universal"`, `moduleName: "@hewel/zgui/renderer"`, and `sourceMap: true`. Plain `.ts` and `.js` modules skip JSX compilation.
2. **TypeScript stripping and bundling.** Rolldown strips TypeScript with `onlyRemoveTypeImports: true`, emits ES2022 modules, and preserves a single physical `solid-js` graph. Duplicate `solid-js` copies fail the build.
3. **Two-stage AST validation.** `packages/build/src/validate.ts` uses `parseSync` from `rolldown/utils`. Stage 1 rejects forbidden runtime imports, `require`, and top-level `await` before tree shaking while allowing erased `import type` declarations. Stage 2 checks final chunks for undeclared globals, `hostApiVersion = 1`, and synchronous `mount`.
4. **Static CSS merging.** All reachable `components.css`, `src/app.css`, and `*.module.css` rules merge into static packaged stylesheets at build time, even when JavaScript uses code-splitting lazy chunks.
5. **Typechecking.** `packages/build/src/typecheck.ts` syncs `*.module.css.d.ts` declarations and runs the local pinned `tsrs --noEmit`. One-shot builds, previews, and `zgui-js dev --strict-typecheck` gate publication on `tsrs`. Default `zgui-js dev` runs `tsrs` asynchronously and cancels superseded runs on newer edits.
6. **Manifest sealing.** Every package seals `manifest.json` against `schemas/package.schema.json` with SHA-256 `artifactDigests`, chunk graph edges, declared compute workers, fonts, assets, capabilities, `resourceProfile`, and a deterministic `buildId`. Two checkouts of the same source produce byte-identical CSS, JS, and `buildId`.

### Code splitting and QuickJS bytecode

Rolldown emits a closed chunk graph with literal import edges, per-chunk SHA-256 digests, and per-chunk source maps. `zgui-host` verifies the entire chunk graph before native acceptance and loads lazy chunks only from sealed package bytes.

Passing `--bytecode` to `zgui-js build` or `zgui-js package` compiles entry, lazy chunk, and worker modules into `.qjsb` payloads through `zgui-host compile-bytecode`.

- Compilation uses `strip_source: true` and `strip_debug: false` so sidecar `.mjs.map` stack remapping keeps exact `.tsx` file, line, and column coordinates.
- `--source-dir` confines static sibling chunk resolution deterministically.
- `manifest.json` seals `bytecodeFormat`, `quickjsAbi`, and per-artifact digests. `zgui-host` checks ABI and digests before calling `Module::read_object`.

### Package preflight

`zgui-host preflight --bundle <DIR>` verifies a sealed package without opening Wayland or Vulkan:

1. Verifies `manifest.json`, digests, packaged stylesheets (`zgui_style::preflight_stylesheet`), and declared font families.
2. Evaluates top-level entry code and declares every lazy chunk in a `JsRuntime` bounded by the package's `resourceProfile`, remapping any error through sidecar source maps.
3. Initializes every declared compute worker entry in an isolated `WorkerEngine` within the package's worker budget.

`zgui-js build` and `zgui-js package` run preflight automatically when a compatible prebuilt host is present (`preflight: "auto"`). Pass `--preflight` to require preflight and fail if no host is available.

### Host binary resolution

`@hewel/zgui-build` and `@hewel/zgui-cli` resolve `zgui-host` in this exact order:

1. `--host-executable` flag or `ZGUI_JS_HOST_EXECUTABLE` environment variable.
2. Explicit `--host-root` directory (builds via Cargo).
3. Installed platform package (`@hewel/zgui-host-<os>-<arch>`) verified against `host-manifest.json` and ABI version.
4. Autodetected local Cargo checkout containing `crates/zgui-host`.

## QuickJS execution model

Each application generation runs in one embedded QuickJS-NG `Runtime` on the Rust host's UI thread.

### Runtime globals

JavaScript executes ES2022 and ES2023 array and collection APIs without `window`, `document`, `fetch`, `process`, or `Intl`. Both UI sessions and compute workers expose these zero-authority Web globals:

- `URL` and `URLSearchParams`
- `TextEncoder` and streaming UTF-8 `TextDecoder` (backed by Rust UTF-8 decoding)
- `DOMException`, `Event`, `CustomEvent`, and `EventTarget`
- `AbortController` and `AbortSignal`
- `crypto.getRandomValues` and `crypto.randomUUID` (OS CSPRNG in live runs, and seeded `splitmix64-v1` in virtual-time preview)

UI sessions also expose `performance.now()`, `setTimeout`, `clearTimeout`, `setInterval`, `clearInterval`, `requestAnimationFrame`, `cancelAnimationFrame`, `queueMicrotask`, and host-backed `AbortSignal.timeout(ms)`. Repeating intervals clamp delays below 1 ms to 1 ms with single-in-flight coalescing. `AbortSignal.timeout(ms)` throws `DOMException` with name `NotSupportedError` in timerless compute workers. Application components should prefer owner-scoped `createDelay`, `createTimeout`, and `createInterval` from `@hewel/zgui`.

### Bridge turns, scheduling, and lifecycle

- **Mount entry.** Standard apps export `hostApiVersion = 1` and synchronous `mount(root)` returning the disposer from `renderApp`. Pure-shell apps run with `--pure-shell` and export synchronous `mount()` returning the disposer from `renderShell`.
- **Solid 2.0 staged commits.** Microtask-staged reactive writes drain during `Session::checkpoint`. Synchronous `flush()` runs only for initial mount and disposal, intra-frame `observeGeometry` callbacks, and explicit test boundaries.
- **Bridge turn ownership.** Detached native nodes become invalid when the turn completes. An uncaught turn fault or unhandled rejection under strict rejection policy retires the session's ownership of its mount regions.
- **Fair soft-sliced checkpoints.** Each session permits at most 1,024 scheduled callbacks and 64 outstanding asset requests. One owner `Session::checkpoint` interleaves completions, scheduled callbacks, deferred notifications (up to 32 entries per class), host I/O, network, workers, and up to `max_jobs_per_pump` (256) Promise jobs. Live sessions apply a soft wall-clock macro admission budget (6 ms release / 12 ms debug, checked only between complete steps and never passed to QuickJS as an interrupt) followed by a bounded microtask tail (3 ms release / 6 ms debug) sharing the same per-checkpoint job budget; virtual-time preview yields deterministically after a fixed macro-step quota (192 steps) rather than wall clock. When a checkpoint soft-yields with pending Promise jobs, `RejectionPolicy::Strict` defers unhandled-rejection checks across bounded consecutive slices (at most 8) so a later queued `.catch()` is not falsely faulted. Remaining work schedules a coalesced owner wake (`PingWaker`).
- **Occluded frame callbacks.** `requestAnimationFrame` callbacks stay pending while a window is occluded and drain before layout on visibility resume. Native timers and host service completions continue while occluded.
- **Bounded array and console reads.** Rust reads inbound JS array lengths with one bounded `u32` snapshot before allocation. `console.*` formatting is bounded and never invokes application getters or `toString`.
- **Idempotent shutdown.** Stopping first rejects new nodes, listeners, and async work while allowing cleanup. The JS disposer runs under a deadline, and a cleanup throw never skips native lease cancellation, root release, or engine destruction.

## Resource profiles and memory guardrails

Base packages may declare a top-level `zgui.resourceProfile` field outside `capabilities`. Extension overlays cannot escalate it. Changing `resourceProfile` forces a full session reload in dev mode.

| Tier                   | UI JS heap | UI JS stack | Default worker heap | Max worker heap | Session worker pool | Worker binary message | JS bundle warn | JS bundle error |
| ---------------------- | ---------: | ----------: | ------------------: | --------------: | ------------------: | --------------------: | -------------: | --------------: |
| `"standard"` (default) |     64 MiB |       1 MiB |              32 MiB |          64 MiB |              64 MiB |                 4 MiB |          2 MiB |           6 MiB |
| `"extended"`           |    256 MiB |       2 MiB |              32 MiB |         128 MiB |             256 MiB |                16 MiB |          6 MiB |          16 MiB |

Worker OS threads allocate a 4 MiB thread stack so debug Rust frames and QuickJS C frames do not hit guard pages. Stack limits stay identical across debug and release builds so preview metrics stay deterministic.

### Engine GC hygiene and boundary caps

- At turn and job-pump exit, `js-runtime` clamps QuickJS's auto-updated GC threshold to an 85% high-water mark so 1.5x threshold growth does not hit `malloc_limit` before cycle collection runs. Bulk host-to-JS `TypedArray` and `String` allocations retry once after `run_gc()`.
- Whole-body `HttpResponse.bytes()`, `text()`, and `json()` materialization and HTTP request bodies cap at 16 MiB with Rust-side UTF-8 and JSON parsing. Streaming `readChunk()` supports responses up to 64 MiB.
- Bytecode compilation uses the `extended` ceiling (256 MiB heap and 2 MiB stack) so modules up to 16 MiB compile without exhausting memory.

### Four-layer memory guardrails

1. **Static lint (`@hewel/zgui/oxlint/recommended`).** Three rules run as errors with zero false positives:
   - `zgui/no-unowned-disposable-call` rejects discarded disposable handles inside event handlers, after `await` in `async` functions, and inside the `apply` callback of `createEffect` or `createRenderEffect`.
   - `zgui/no-oversized-inline-literal` rejects string or template literals over 128 KiB UTF-8 and array literals over 2,000 elements.
   - `zgui/no-unbounded-effect-append` rejects unbounded reactive array appends inside `createEffect` when the same effect tracks the signal.
2. **Build and preflight caps.** Static `.json` imports fail above 128 KiB. Emitted `.mjs` bundles check the tier table above. `zgui-host preflight` validates top-level module and worker initialization within the tier limits.
3. **Dev-mode watermarks (`--watch`).** Crossing 75% (Warning, amber banner) or 85% (Critical, crimson banner) of `js_memory_limit_bytes` logs one diagnostic per generation with live heap, node, callback, and service handle counts. Attaching more than 500 direct children to one parent logs one warning citing `data-zgui-source` and recommending `VirtualList`, `VirtualGrid`, or `DataTable`. Retiring a dev session with post-dispose residual heap above 25% of the limit logs a leak warning.
4. **Preview heap gates.** Profiles and CLI flags (`--max-js-heap-used-bytes`, `--max-js-heap-post-dispose-bytes`) enforce peak heap (`E_MEMORY_BUDGET`, exit 5) and post-dispose heap (`E_TEARDOWN`, exit 8).

## Development loop and visual inspector

`zgui-js dev` watches source files, compiles into immutable generations, writes `.zgui-build-status.json`, and drives one `zgui-host --watch` process.

- **CSS-only live reload.** When a new generation matches the active JS entry, chunks, workers, capabilities, `resourceProfile`, and `hostApiVersion`, `zgui-host` preflights and replaces packaged Stylo stylesheets in place without restarting QuickJS or losing signal state, focus, selection, or scroll offsets.
- **Atomic staged JS reload.** On JS changes, `zgui-host` evaluates and preflights the candidate off the active session. A failed candidate leaves the active session untouched and surfaces a dismissible native dev error banner with the remapped file, line, and column. A valid candidate replaces the old session atomically and hydrates opt-in plain-data `createDevState(key, initial)` snapshots and `@hewel/zgui/router` location state. Faulted or session-locked generations never snapshot dev state.
- **Dev overlays and lock isolation.** `DevBanner` and `PickerOverlay` are Rust-owned overlays (`host-dev-*` stylesheets). They never evaluate app JS getters, redact secure inputs, remain disabled outside dev mode, and are forbidden on `SessionLockSurface`.
- **Visual inspector (`--dev-inspect PATH`).** Exposes a read-only `0600` Unix socket for `zgui-js inspect --op tree`, `zgui-js inspect --op profile`, `zgui-js inspect pick` (or `Ctrl+Shift+I` in window), and the self-hosted Inspector window (`zgui-js inspect --ui`). Development builds attach `data-zgui-source` coordinates, and production builds strip them.
