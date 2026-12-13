# Runtime and build specification

This specification defines the build pipeline, sealed package format, Ibex execution contract, resource profiles, memory guardrails, development loop, and visual inspector.

## Build pipeline and package sealing

`@hewel/zgui-build` compiles applications into immutable directories under `.zgui-generations/` and atomically updates the `dist` symlink on success. After activation, `publishGeneration` prunes older unreferenced UUID generations down to a bounded retention window (default 3, configurable via `retainGenerations`) while preserving the active `dist` target, immediate predecessor, and any in-flight `.building-*` staging directories. Editing files inside an already published directory is unsupported.

1. **JSX lowering.** `@solidjs/compiler` compiles JSX and TSX modules with `generate: "universal"`, `moduleName: "@hewel/zgui/renderer"`, and `sourceMap: true`. Plain `.ts` and `.js` modules skip JSX compilation.
2. **TypeScript stripping, template lowering, and bundling.** Rolldown strips TypeScript with `onlyRemoveTypeImports: true`, runs `zgui-static-templates` (`packages/build/src/static-templates.ts`) to fold static JSX subtrees into native `instantiateTemplate` and `createElementWithText` calls with composed v3 source maps, emits ES2022 modules, and preserves a single physical `solid-js` graph. Duplicate `solid-js` copies fail the build.
3. **Two-stage AST validation.** `packages/build/src/validate.ts` uses `parseSync` from `rolldown/utils`. Stage 1 rejects forbidden runtime imports, `require`, and top-level `await` before tree shaking while allowing erased `import type` declarations. Stage 2 checks final chunks for undeclared globals, `hostApiVersion = 1`, and synchronous `mount`.
4. **Static CSS merging.** All reachable `components.css`, `src/app.css`, and `*.module.css` rules merge into static packaged stylesheets at build time, even when JavaScript uses code-splitting lazy chunks.
5. **Typechecking.** `packages/build/src/typecheck.ts` syncs `*.module.css.d.ts` declarations and runs the local pinned `tsrs --noEmit`. One-shot builds, previews, and `zgui-js dev --strict-typecheck` gate publication on `tsrs`. Default `zgui-js dev` runs `tsrs` asynchronously and cancels superseded runs on newer edits.
6. **Manifest sealing.** Every package seals `manifest.json` against `schemas/package.schema.json` with SHA-256 `artifactDigests`, chunk graph edges, declared compute workers, fonts, assets, capabilities, `resourceProfile`, and a deterministic `buildId`. Two checkouts of the same source produce byte-identical CSS, JS, and `buildId`.

### Code splitting and Ibex bytecode

Rolldown emits a closed chunk graph with literal import edges, per-chunk SHA-256 digests, and per-chunk source maps. `zgui-host` verifies the entire chunk graph before native acceptance and loads lazy chunks only from sealed package bytes.

`zgui-js package` ships entry, lazy chunk, and worker modules as `.ibc` containers by default. Use `zgui-js package --source` to ship ES modules instead. `zgui-js dev` and `zgui-js build` emit ES modules by default; `zgui-js build --bytecode` opts into IBC.

- `zgui-host compile-bytecode` emits an IBC container with the canonical `.mjs` module name, UTF-8 source for diagnostics, and verified Ibex bytecode. The host executes the bytecode directly, not by recompiling the source in a sealed IBC package. Paired `.mjs.map` files retain original source coordinates. Separate `.mjs` modules are omitted only after compilation succeeds; IBC packages are not a way to hide source code.
- `manifest.json` seals `bytecodeFormat: "ibex-ibc-v1"`, the exact `engineAbi`, and per-artifact digests. The ABI incorporates the upstream Ibex revision, a fingerprint of local patches and the host protocol, the `esm1` module ABI, and the host target. Rebuild packages compiled for a different ABI. Each declared `.ibc` module may be up to 96 MiB; other package resources keep the 64 MiB cap.
- The CLI requires an Ibex host matching the SDK's vendored revision for packaging, including `--source`. `zgui-js doctor` reports the linked engine and revision.
- The optional private `.zgbc` cache keys by ABI, module identity, source digest, and import graph. The default LRU budget is 128 MiB with a 48 MiB per-record limit. Incompatible entries are not reused.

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

## Ibex execution model

Each application generation runs in one embedded Ibex VM on the Rust host's owner thread. Compute workers each run in their own VM. See [the vendored revision](architecture.md#pinned-toolchain-and-dependency-baseline).

`bun tools/ibex-bench/compute.mjs` compares synchronous JavaScript calls in Node/V8 and a Clang release build of Ibex on Linux. `--pgo` also trains and measures the Ibex C dispatch kernel with Clang and `llvm-profdata`. The suite checks matching results before reporting timings. It excludes compilation, input preparation, worker messaging, rendering, and explicit post-run garbage collection. Process memory includes the retained inputs; it is not a per-call allocation count.

### Conformance and support matrix

ES2022 is the bundle target, not a guarantee of complete browser or Node compatibility. The [conformance corpus](../../tests/fixtures/ibex-conformance.json) pins representative behavior. Run `cargo test -p js-runtime --offline --test integration -- conformance` for Ibex alone or `bun run test:conformance` for the nightly Node/V8 comparison. `supported` cases share one expected JSON result; `unsupported` cases pin Ibex rejections or missing APIs. `knownDiff` records separate results and an owner and reason; promote the case when the engines agree.

| Area                 | Supported                                                                                                                                                                                | Boundaries                                                                                                                                                                                       |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Language             | Classes, private fields and methods, closures, destructuring, async/await, generators and async generators, iterators, Proxy/Reflect, BigInt, Symbols                                    | `with` fails compilation. Guest `eval`, `Function(...)` and `new Function(...)` are disabled by default; see the dependency exception below.                                                     |
| Binary data          | ArrayBuffer, DataView, Int8/Uint8/Uint8Clamped, Int16/Uint16, Int32/Uint32, Float32/Float64 and BigInt64/BigUint64 typed arrays                                                          | No `Float16Array` or `Atomics.waitAsync`.                                                                                                                                                        |
| Collections and jobs | Map, Set, WeakMap, WeakSet, WeakRef, FinalizationRegistry; Promise `all`, `allSettled`, `race`, `any`, `withResolvers`                                                                   | Collection and finalization timing is not deterministic.                                                                                                                                         |
| RegExp               | Pure-Rust backtracking NFA, `dgimsuy`, lookahead, lookbehind, named captures and a [compact Unicode property subset](../../vendor/ibex/crates/ibex-vm/src/regexp_unicode.rs) for `\p{…}` | 512 captures. Exceeding the execution budget (4,000,000 steps or 65,536 backtracking stack entries) throws `RangeError`.                                                                         |
| Date and Intl        | ES2024 `Date` with DST-aware system time via `jiff`; `Intl.getCanonicalLocales`, `Intl.NumberFormat` and `Intl.DateTimeFormat`                                                           | Preview and preflight default to UTC and `en-US`. Formatters expose `format` and `resolvedOptions`, not `formatToParts`. No `Intl.Collator`, `PluralRules`, `RelativeTimeFormat` or `Segmenter`. |
| ESM                  | Live bindings, cycles, namespace objects, re-exports and dynamic `import()` within the sealed chunk graph                                                                                | No CommonJS `require` or import attributes (`import(x, { with: … })`). The engine loader supports top-level `await`; app build validation rejects it.                                            |
| Web APIs             | URL, encoding, events, abort signals and crypto in UI and workers; scheduling in UI only (see below)                                                                                     | No browser DOM, `fetch` or Node globals.                                                                                                                                                         |

`Intl.NumberFormat` accepts `style`, `currency`, `useGrouping`, `minimumFractionDigits` and `maximumFractionDigits`. `Intl.DateTimeFormat` accepts `dateStyle`, `timeStyle`, `year`, `month`, `day`, `hour`, `minute`, `second` and `timeZone`. Use the `@hewel/zgui-services` locale APIs as the authoritative source for application localization and collation.

Per module, allow at most 16 MiB of source, 32,768 compiled functions and 96 MiB of `.ibc` data. Each runtime has 32,768 native callback IDs. [Stack limits](#stack-limits) apply independently: 4,096 JS frames at Standard up to a ceiling of 16,384, 65,536 shared register slots and a native window bounded by the remaining OS stack minus 128 KiB.

### Runtime globals

UI sessions and compute workers disable guest dynamic code generation in both resource profiles. Direct and indirect `eval`, `Function(...)`, `new Function(...)`, and constructors reached through ordinary, async, or generator functions throw `TypeError`. Use closures instead. `instanceof Function` and methods such as `Function.prototype.bind` remain available.

The build validator rejects references to global `eval` and direct calls or construction of global `Function` before tree shaking and in emitted chunks. For third-party `node_modules` dependencies, the bundler lowers the exact unshadowed ES5 idiom `Function("return this")()` / `new Function("return this")()` to `globalThis` before validation while continuing to reject all other dynamic code. The VM also enforces the policy for aliases and computed access. Rust embedders can opt in with `RuntimeLimits::allow_eval`; this does not relax build validation. Host `Scope::eval` and `JsRuntime::evaluate_script` work independently of this setting.

Date formatting accepts IANA time zones, UTC and numeric offsets. Compared with Node/V8, Ibex can omit leading zeros for `2-digit` date fields and reports `useGrouping: true` rather than `"always"` in `resolvedOptions()`. Module namespace exports also use getter descriptors rather than writable data descriptors; assignments fail in both engines.

Live `Intl` defaults to the desktop locale. `Date` and `Intl.DateTimeFormat` use the system time zone, including daylight saving rules for the date being formatted. Preview and package preflight pin JavaScript defaults to `en-US` and UTC. Virtual time applies to both `new Date()` and `Intl.DateTimeFormat().format()`. Fixture `locale` and `timeZone` overrides apply to the locale services only.

The host runs ES2022 bundles without browser or Node globals such as `window`, `document`, `fetch`, and `process`. Both UI sessions and compute workers expose these zero-authority Web globals:

- `URL` and `URLSearchParams`
- `TextEncoder` and streaming UTF-8 `TextDecoder` (backed by Rust UTF-8 decoding)
- `DOMException`, `Event`, `CustomEvent`, and `EventTarget`
- `AbortController` and `AbortSignal`
- `crypto.getRandomValues` and `crypto.randomUUID` (OS CSPRNG in live runs, and seeded `splitmix64-v1` in virtual-time preview)

UI sessions also expose `performance.now()`, `setTimeout`, `clearTimeout`, `setInterval`, `clearInterval`, `requestAnimationFrame`, `cancelAnimationFrame`, `queueMicrotask`, and host-backed `AbortSignal.timeout(ms)`. Repeating intervals clamp delays below 1 ms to 1 ms with single-in-flight coalescing. `AbortSignal.timeout(ms)` throws `DOMException` with name `NotSupportedError` in timerless compute workers. Application components should prefer owner-scoped `createDelay`, `createTimeout`, and `createInterval` from `@hewel/zgui`.

### Bridge turns, scheduling, and lifecycle

- **Mount entry.** Standard apps export `hostApiVersion = 1` and synchronous `mount(root)` returning the disposer from `renderApp`. Pure-shell apps run with `--pure-shell` and export synchronous `mount()` returning the disposer from `renderShell`.
- **Solid 2.0 staged commits.** Microtask-staged reactive writes drain during `Session::checkpoint`. Synchronous `flush()` runs only for initial mount and disposal, intra-frame `observeGeometry` callbacks, and explicit test boundaries.
- **Bridge turn ownership and lazy entry.** `BridgeGroup` activates member bridges lazily on their first write, mutation, or cancellation in a turn, opening RAII DOM `WriteBatchGuard`s only for touched surfaces rather than eagerly nesting batches across untouched sibling surfaces. Detached native nodes become invalid when the turn completes, and `@hewel/zgui`'s per-bridge `knownParents` cache synchronizes with native retirement and topology epochs to skip redundant `getParentNode` FFI round-trips without weakening `StaleHandle` or `Disposed` checks. An uncaught turn fault or unhandled rejection under strict rejection policy retires the session's ownership of its mount regions.
- **Fair soft-sliced checkpoints.** Each session permits at most 1,024 scheduled callbacks and 64 outstanding asset requests. One owner `Session::checkpoint` interleaves ready callbacks, completions, deferred notifications, worker events, and queued JS jobs. Live sessions apply a soft macro admission budget (6 ms release / 12 ms debug) between complete steps and a bounded microtask tail (3 ms release / 6 ms debug). Virtual-time preview uses a fixed macro-step quota (192 steps). Strict rejection checks can defer across at most eight consecutive slices with pending jobs. Remaining work, including jobs queued by cleanup callbacks, schedules a coalesced owner wake.
- **Occluded frame callbacks.** `requestAnimationFrame` callbacks stay pending while a window is occluded and drain before layout on visibility resume. Native timers and host service completions continue while occluded.
- **Bounded array and console reads.** Rust reads inbound JS array lengths with one bounded `u32` snapshot before allocation. `console.*` formatting is bounded and never invokes application getters or `toString`.
- **Idempotent shutdown.** Stopping first rejects new nodes, listeners, and async work while allowing cleanup. The JS disposer runs under a unified 500 ms deadline (`cleanup_timeout`), and a cleanup throw never skips native lease cancellation, root release, or engine destruction.

## Resource profiles and memory guardrails

Base packages may declare a top-level `zgui.resourceProfile` field outside `capabilities`. Extension overlays cannot escalate it. Changing `resourceProfile` forces a full session reload in dev mode.

| Tier                   | UI JS budget | UI JS stack | Desktop UI turn / mount | Shell / lock / overlay turn | Worker turn default | Default worker budget | Max worker budget | Session worker pool | Mailbox per direction | Worker binary message | JS bundle warn | JS bundle error |
| ---------------------- | -----------: | ----------: | ----------------------: | --------------------------: | ------------------: | --------------------: | ----------------: | ------------------: | --------------------: | --------------------: | -------------: | --------------: |
| `"standard"` (default) |      128 MiB |       1 MiB |               2 s / 2 s |                         1 s |                10 s |                32 MiB |            64 MiB |             128 MiB |                32 MiB |                 4 MiB |          2 MiB |           6 MiB |
| `"extended"`           |      256 MiB |       2 MiB |               5 s / 5 s |                         1 s |                30 s |                64 MiB |           128 MiB |             256 MiB |                64 MiB |                16 MiB |          6 MiB |          16 MiB |

The live host and preview accept JS memory overrides of 16 MiB–1 GiB and stack overrides of 32 KiB–16 MiB, inclusive. The live host (`zgui-host` / `zgui-js dev`) also accepts `--max-js-turn-ms` (50–60,000 ms) to override the live UI turn watchdog timeout (`entry_timeout` and `job_timeout`). Initial `mount()` and module evaluation use an independent `mount_timeout` (2 s Standard / 5 s Extended) so cold tree construction is not constrained by the 1 s shell runtime cap. Pure-shell (`--pure-shell`), `sessionLock`, and `--extensions-overlay` sessions cap runtime UI turns (`entry_timeout` and `job_timeout`) at 1 s regardless of `resourceProfile` unless overridden explicitly on the CLI. Cleanup (`cleanup_timeout`) is 500 ms across UI and workers. Compute workers initialize within 2 s and allow per-worker `spawnWorker(name, { turnTimeoutMs })` overrides in 100–300,000 ms. The effective stack window is also bounded by the native thread's available stack. Workers have a 1 MiB JS stack on 4 MiB OS thread stacks. Each worker mailbox direction holds at most 32 messages and independently enforces the profile's queued payload byte cap. The mailbox budget is outside the JS budget.

For a process-wide memory ceiling, use systemd/cgroup `MemoryMax=` sized for the UI, workers, and native resources (including renderer and I/O). `LimitAS=` bounds virtual address space, not resident memory.

### Stack limits

`JsRuntime::stack_metrics()` reports the byte budget, JS frame capacity and register slots. Recursion stops at the first bound reached, with `RangeError: Maximum call stack size exceeded`.

- **JS frames.** Each 256 bytes of `--max-js-stack-bytes` buys one logical frame, including the entry frame. Standard allows 4,096 frames and Extended 8,192. The ceiling is 16,384 frames (4 MiB); larger overrides can only increase the native window.
- **Registers.** All active frames share 65,536 register slots. Functions with many locals or temporaries can exhaust these before the frame limit.
- **Native stack.** At each entry, native calls and reentry into JS have at most the byte budget or the remaining OS thread stack minus a 128 KiB reserve, whichever is smaller. This window does not reduce the VM's JS frame capacity.

### Engine GC hygiene and boundary caps

- The managed heap and `ArrayBuffer` backing stores share the JS memory budget. If the runtime cannot stay within budget after collecting unreachable values, it faults the affected session or worker.
- Whole-body `HttpResponse.bytes()`, `text()`, and `json()` materialization and HTTP request bodies cap at 16 MiB with Rust-side UTF-8 and JSON parsing. Streaming `readChunk()` supports responses up to 64 MiB.
- Native callbacks share 32,768 IDs per runtime. `JsRuntime::callback_metrics()` reports occupied, allocated and free slots, peak occupancy and the limit. Occupancy includes collected callbacks until a sweep reclaims their IDs. At capacity, the runtime checks all slots before reporting exhaustion.
- Source loading and build-time IBC compilation accept up to 16 MiB of source and 32,768 compiled functions per module. Closures, JSX-generated functions and generators count toward the function limit. Split oversized bundles into lazy chunks with dynamic `import()`; increasing the resource profile can raise the byte budget but not the per-module function limit.

### Four-layer memory guardrails

1. **Static lint (`@hewel/zgui/oxlint/recommended`).** Three rules run as errors with zero false positives:
   - `zgui/no-unowned-disposable-call` rejects discarded disposable handles inside event handlers, after `await` in `async` functions, and inside the `apply` callback of `createEffect` or `createRenderEffect`.
   - `zgui/no-oversized-inline-literal` rejects string or template literals over 128 KiB UTF-8 and array literals over 2,000 elements.
   - `zgui/no-unbounded-effect-append` rejects unbounded reactive array appends inside `createEffect` when the same effect tracks the signal.
2. **Build and preflight caps.** Static `.json` imports fail above 128 KiB. Emitted `.mjs` bundles check the tier table above. `zgui-host preflight` validates top-level module and worker initialization within the tier limits.
3. **Dev-mode watermarks (`--watch`).** Retained JS memory after garbage collection triggers a Warning (amber) at 65% or Critical (crimson) at 80% of the session limit. Each severity is reported at most once per generation with memory, node, callback, and service handle counts. Attaching more than 500 direct children to one parent logs a warning recommending `VirtualList`, `VirtualGrid`, or `DataTable`. A completed UI turn (`mount`, `event`, or `checkpoint`) exceeding 100 ms logs a throttled non-fatal `dev-slow-turn` warning and soft banner without terminating the session. After disposal, dev mode logs a leak warning above one quarter of the effective memory limit, capped at 16 MiB for Standard and 32 MiB for Extended.
4. **Preview heap gates.** Profiles and CLI flags (`--max-js-heap-used-bytes`, `--max-js-heap-post-dispose-bytes`) enforce peak heap (`E_MEMORY_BUDGET`, exit 5) and post-dispose heap (`E_TEARDOWN`, exit 8).

## Development loop and visual inspector

`zgui-js dev` watches source files, compiles into immutable generations, writes `.zgui-build-status.json`, and drives one `zgui-host --watch` process.

- **CSS-only live reload.** When a new generation matches the active JS entry, chunks, workers, capabilities, `resourceProfile`, and `hostApiVersion`, `zgui-host` preflights and replaces packaged Stylo stylesheets in place without restarting the session or losing signal state, focus, selection, or scroll offsets.
- **Atomic staged JS reload.** On JS changes, `zgui-host` evaluates and preflights the candidate off the active session. A failed candidate leaves the active session untouched and surfaces a dismissible native dev error banner with the remapped file, line, and column. A valid candidate replaces the old session atomically and hydrates opt-in plain-data `createDevState(key, initial)` snapshots and `@hewel/zgui/router` location state. Faulted or session-locked generations never snapshot dev state.
- **Dev overlays and lock isolation.** `DevBanner` and `PickerOverlay` are Rust-owned overlays (`host-dev-*` stylesheets). They never evaluate app JS getters, redact secure inputs, remain disabled outside dev mode, and are forbidden on `SessionLockSurface`.
- **Visual inspector (`--dev-inspect PATH`).** Exposes a read-only `0600` Unix socket for `zgui-js inspect --op snapshot`, `zgui-js inspect --op tree` (with optional subtree/filter/pagination flags `--root`, `--root-test-id`, `--test-id`, `--role`, `--kind`, `--max-depth`, `--offset`, `--limit`, and `--compact` to inspect large trees within the 512 KiB response byte budget), `zgui-js inspect --op profile`, `zgui-js inspect --op memory` (cross-surface `MemoryLedger` covering process RSS/PSS/USS, JS, `BufferIdentity`-deduplicated CPU assets/images, and GPU targets/atlases with session-lock redaction), `zgui-js inspect pick` (or `Ctrl+Shift+I` in window), and the self-hosted Inspector window (`zgui-js inspect --ui`). Development builds attach `data-zgui-source` coordinates, and production builds strip them.
