# Changelog

All notable changes to `zgui-js` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and all published
packages version in lockstep using [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.3.2] - 2026-12-13

> Note: `0.3.0` and `0.3.1` were skipped prior to npm publication (`v0.3.2` includes all changes since `0.2.3`).

### Fixed

- Wait past Frame 0's `paint_and_draw` Lavapipe shader compilation before arming the measurement timer in `headless_multi_raf_callbacks_pace_to_refresh_without_busy_spin`, preventing slow software-Vulkan cold frames from expiring the stop timer before Frame 1's rAF batch runs.

## [0.3.1] - 2026-12-13

> Note: `0.3.0` was skipped prior to npm publication (`v0.3.1` includes all changes since `0.2.3`).

### Fixed

- Raise default `RuntimeLimits.diagnostic_timeout` from `5 ms` to `25 ms` across UI sessions and compute workers so unhandled-rejection diagnostic getters are not spuriously preempted on 4-core CI runners.
- Handle `EINTR` in `DevInspectorServer`'s accept loop and widen dev-inspector socket timeouts and test deadlines so parallel software-Vulkan (`offscreen_capture`) execution in the same test binary does not starve inspector round-trips.

## [0.3.0] - 2026-12-13

### Added

- Add interruptible native layout and content transitions in `@hewel/zgui`, projected across `ui-bridge` and `zgui-host`.
- Add `VirtualSection`, lazy `VirtualList` data sources, radix sorting, and hardened pooled slot focus tracking in `@hewel/zgui`.
- Add tiered JS turn timeout profiles (`standard`, `extended`, `shell`) and compute worker timeout overrides across `js-runtime`, `zgui-host`, `host-services`, and `@hewel/zgui-cli`.
- Enable native `Intl` and system time zone rules in Ibex UI sessions and compute workers, raise bundled module function capacity to 32,768, and add an Ibex support matrix with V8 differential conformance verification.
- Add `mode=canary` prerelease publishing and version stamping (`bun run release:version -- --canary`) in `.github/workflows/release.yml` and `tools/release.ts`.
- Add native bulk numeric index sorting (`DataTable` / `sortVirtualIndices`) and batch tree-order, nearest scroll-ancestor, and section-placement queries in `ui-bridge`.

### Changed

- **Breaking:** `zgui-host` and compute workers now run on the vendored **Ibex** JavaScript engine (`expo/ibex`, MIT) instead of V8. Rebuild V8 bytecode packages (`.v8bc`) as `.ibc` (`ibex-ibc-v1`) with patch-aware `engineAbi` verification. `zgui-js package` emits `.ibc` bytecode by default (`package --source` for ES modules); development and plain `build` still emit ES modules, and `build --bytecode` explicitly emits `.ibc`.
- **Breaking:** Disable guest `eval()` and dynamic `Function` / `AsyncFunction` / `GeneratorFunction` / `AsyncGeneratorFunction` constructors by default (`RuntimeLimits.allow_eval = false`); host scripts remain unaffected and guests requiring dynamic code generation must explicitly opt in.
- Eliminate per-event native closure allocations in `ui-bridge`, cache geometry property keys, and narrow `VirtualList` row observations to `borderSize` with no-op flush skipping.
- Batch template slots over a compact `NodeRegistry`, enable SDK bundle tree-shaking (`sideEffects: false`), reuse `ThemeProvider` stylesheets in portals, audit inline styles incrementally, and gate runtime font validation.
- Accelerate parallel layout, hit order, raw text runs, and twin-gated `vendor/cephal` + `vendor/parley` layout and text-shaping fast paths alongside automated vendor drift checks.

### Fixed

- Harden Ibex GC, heap accounting, and lifecycle guarantees: charge module metadata and inline caches against the shared heap budget, reclaim heap on active code loads, invalidate `WeakMap`/`WeakSet` hash indices on GC compaction, enforce `WeakRef` job retention and bounded finalization, root `Intl` reads across moving GC, align stack caps and callback sweeping, distinguish OOM/interrupt causes cleanly, share turn deadlines with compute worker exit tracking, exclude native module compilation from `max_entry_duration`, and eliminate `Array.from` numeric-atom leaks.
- Isolate compiled JSX child slots from sibling prop effects in `@hewel/zgui-build`, wait for dimension probes before decoding `cover`/`none` images in `vendor/zgui-runtime`, and converge probed validation frames with sibling surface redraws on shared visual changes.
- Relax debug-build `entry_timeout` ceilings in bulk `URLSearchParams` and memory-budget integration tests to avoid false timeouts on 4-core CI runners.

## [0.2.3] - 2026-12-06

> Note: `0.2.2` was skipped prior to npm publication (`v0.2.3` includes all changes since `0.2.1`).

### Fixed

- Wait for initial headless frame and virtual-clock warmup before starting the measurement window in the `headless_multi_raf_callbacks_pace_to_refresh_without_busy_spin` CLI regression test under software Lavapipe.

## [0.2.2] - 2026-12-06

### Fixed

- Fix multi-`requestAnimationFrame` busy-spin regression (`dt = 0` `E_JOB_BUDGET` in preview and 100% CPU spin in `--headless` when two or more self-rearming rAF callbacks overlap on the same target): raise `Session::checkpoint_work`'s `MICROTASK_PHASE` budget to match the slice's macro-step budget so sibling callbacks and their microtasks settle in-frame, switch `Session::wake_owner()` to `WakeReason::AppWork`, and split `CheckpointOutcome { worked, needs_frame }` so empty V8 checkpoints no longer broadcast spurious redraws.
- Gate `Window::run_frame_callbacks` in `vendor/zgui-runtime` with a dedicated `raf_cadence: AnimationCadence` (preserving 1/4-interval vsync jitter tolerance on Wayland `PresentPacing::Platform` and exact refresh cadence on `PresentPacing::Display`), preventing early out-of-band redraws from consuming the next refresh's rAF batch while parking cleanly when callbacks stop, cancel, or occlude.

## [0.2.1] - 2026-12-06

> Note: `0.2.0` was skipped prior to npm publication (`v0.2.1` includes all changes since `0.1.8`).

### Fixed

- Bulk-copy newly allocated `Uint8Array` backing stores in `js-runtime` (`alloc_bytes`) instead of writing byte-by-byte, and honor `RuntimeLimits::standard()` debug entry budgets in `web_globals` multi-megabyte `TextDecoder` tests.
- Disconnect `LiveWorkerHandle` outbound channel before closing inbound admission so callers observing `E_WORKER_CLOSED` immediately see terminal startup/exit errors via `try_recv()`.
- Stabilize parallel `host-services` command `ETXTBSY` and malformed `frame_stream_socket` early-close `BrokenPipe` races on Linux CI runners.

## [0.2.0] - 2026-12-06

### Added

- Add `createCanvasBuffer()` (`@hewel/zgui` and worker-safe `@hewel/zgui/canvas-buffer`) for packed `ZCV1` binary canvas scene commands, plus binary `Uint8Array` and raw RGBA8 `postImagePixels` (`WorkerImageHandle`) channels on compute workers.
- Add `connectTypedUnixSocket` and `createUnixSocketRpc` in `@hewel/zgui-services` for runtime-validated text frames and bounded multiplexed RPC over `"length"`-framed Unix sockets while preserving binary side channels.
- Add cross-surface `MemoryLedger` snapshots (`zgui-js inspect --op memory`, `zgui-js inspect --op snapshot`, and preview `metrics.json`) with process USS/PSS/RSS, JS, deduplicated CPU asset/image buffers, GPU targets/atlases, and session-lock redaction.
- Add subtree filtering (`--root`, `--root-test-id`, `--test-id`, `--role`, `--kind`), `--max-depth`, `--offset`/`--limit` pagination, and `--compact` output to `--dev-inspect --op tree` and `snapshot` so large DOM trees can be inspected within the 512 KiB response cap.
- Add automatic post-activation pruning of stale `.zgui-generations/<uuid>` directories in `@hewel/zgui-build` (`publishGeneration`, retaining 3 generations by default, configurable via `retainGenerations`) while preserving active symlink targets and in-flight `.building-*` staging directories.
- Add per-step and run-level `workCounts` telemetry in preview (`bridgeCalls`, `nodesCreated`, `nodesRemoved`, `bridgesEntered`, `docsMutated`, image scan/decode counters, `monitorTopologyRebuilds`, `surfacesPresented`).
- Add Rolldown static JSX subtree lowering (`zgui-static-templates`) backed by native `compileTemplate`, `instantiateTemplate`, and `createElementWithText` fast paths in `crates/ui-bridge`.

### Changed

- **Breaking:** Migrate the embedded JavaScript engine from QuickJS-NG (`rquickjs`) to V8 158 (`v8` `158.0.0`) with pointer compression enabled (`v8_enable_pointer_compression`). Replace `.qjsb` (`qjs-bytecode-v1`) artifacts with source-inclusive `ZGV8` (`.v8bc`, `v8-codecache-v1`) code-cache containers and `.zv8r` host caches (128 MiB LRU, 48 MiB per entry) keyed by `engineAbi`.
- Unify managed JS heap and external `ArrayBuffer` backing-store limits into one shared budget: 128 MiB UI / 32 MiB default worker / 128 MiB worker pool / 32 MiB per-direction mailbox (`standard`), and 256 MiB / 64 MiB / 256 MiB / 64 MiB (`extended`), with CLI bounds 16 MiB–1 GiB heap and 32 KiB–16 MiB stack.
- Link static `jemalloc` (`tikv-jemallocator`, `narenas:4,dirty_decay_ms:1000,muzzy_decay_ms:0`) as the Linux glibc host global allocator to bypass `rusty_v8`'s uninitialized PartitionAlloc libc shim.
- Upgrade pinned upstream `zortax/zgui` from `b985e192` to `e5ee44fb` (`xdg-dialog-v1` parent window and modal dialog hints, non-reactive event listener zones, `dynamic_linking`, and full-damage retry after recovered or outdated surface outcomes).
- Defer off-screen image decodes by viewport visibility in `vendor/zgui-runtime` (`ImageLoader`), allow unuploaded off-screen CPU image buffers to be evicted under budget pressure or after a 2 s idle trim, and re-decode seamlessly when scrolled back into view.
- Adopt fair soft-sliced owner-thread checkpoints (`Session::checkpoint`), lazy per-bridge turn activation with RAII `WriteBatchGuard`s, JS parent topology caching (`knownParents`) with native retirement epochs, and O(1) `sync_monitors` and `ImageLoader` idle gating.
- Pass premultiplied raw RGBA8 frames (`registerImagePixels`, `postImagePixels`, and sealed `memfd` Unix sockets) zero-copy into decoded image texels via exact-capacity `Arc<Vec<u8>>`.
- Eliminate O(N²) wide-tree fragment diffs in `vendor/zgui-layout` with a forward-only sibling cursor and `SmallVec` inline STR R-tree nodes; add narrow `composed_size_class` targets (64 / 128 / 256·k), progressive 256 px initial atlases for small `LayerSurface` and compact `PopupSurface` surfaces, 2 s idle scratch release, and 5 s `OccludedTrim` cold surface eviction.
- Initialize `usvg::fontdb::Database` lazily on first SVG parse in `crates/zgui-static-core`, and deduplicate preview font alias buffers across shared `Arc` storage.

### Fixed

- Retain active GPU image tiles across asynchronous `src` swaps in `vendor/zgui-runtime` and `vendor/zgui-paint` to avoid blank-frame flashes.
- Serialize internal preview recovery checkpoints and progress files as compact JSON with concise canonical frame outcome labels to stay within output size budgets.
- Traverse relative path components in Unix `bounded_fs::open_contained` via anchored `openat(..., O_NOFOLLOW)` to close intermediate-symlink TOCTOU windows.

## [0.1.8] - 2026-12-02

### Added

- Expose reactive `BackgroundBlurMode` (`"none" | "region" | "shape" | "unknown"`) across
  `zgui-platform`, `ui-bridge`, `zgui-host`, and `@hewel/zgui`'s `getBackgroundBlurMode()`,
  deriving `getBackgroundBlurSupported()` without duplicate notifications on `region <-> shape`
  transitions while keeping `hostApiVersion = 1` (#108).

### Fixed

- Unify Wayland empty blur-region clearing behind protocol-agnostic `blur_ever_claimed` surface
  state so previously claimed surfaces emit a non-null empty `wl_region` on
  `ext_background_effect_v1` (or `clear` on `niri_blur_shape_v1`) across protocol switches, manager
  replacement, remaps, and failed presents, while untouched surfaces stay lazily unbound (#108).

## [0.1.7] - 2026-12-02

### Added

- Expose native `onDblClick` (`EventKind::DoubleClick`) pointer events through `ui-bridge` and
  `@hewel/zgui`.
- Expose prepared text layouts and drag/selection hit-testing in `zgui-static-render` (shared across
  native and socket rasterization without exposing secure text or pixels), alongside Mermaid
  flowchart rendering in `md-editor` and the `md-preview` example app.
- Add phase-aware bounded in-process retained-lock recovery (`LockRecovery`) and
  `--lock-fault-policy <park|exit>` in `zgui-host` (ADR-0014).

### Fixed

- Preserve keyed `VirtualList` (fixed-row-height) and `VirtualGrid` native row/cell nodes across
  `metrics` updates and scroll events by isolating the empty-list fallback gate behind a `hasItems`
  memo and memoizing scalar window/layout metrics, avoiding full-window remounts on data updates.
- Handle transient output and popup-parent disappearance without retiring active shell sessions:
  sync live `cx.monitors()` snapshots at outer host callbacks, emit typed
  `PlatformError::TargetUnavailable` and `CloseReason::OutputGone` across `zgui-platform*`, and
  defer unavailable lock/layer/popup realizations cleanly.

## [0.1.6] - 2026-12-01

> Note: `0.1.5` was skipped prior to npm publication (`v0.1.6` includes all changes since `0.1.4`).

### Added

- Add standard Web cancellation, event, and error globals (`DOMException`, `Event`, `CustomEvent`,
  `EventTarget`, `AbortController`, `AbortSignal` with `abort`, `WeakRef`-backed `any`, and
  host-timer `timeout`) across UI sessions and compute workers (with `AbortSignal.timeout`
  throwing `NotSupportedError` in timerless workers).
- Expose host-controlled `setInterval` and `clearInterval` in UI sessions sharing the unified
  monotonic timer ID pool with `setTimeout`/`clearTimeout`, `1 ms` minimum repeat cadence,
  single-in-flight coalesced re-arming across Window and Shell schedulers, and clean session
  retirement (while keeping raw `setInterval`/`clearInterval` flagged in `@hewel/zgui/oxlint`).
- Add clock-mode-routed `crypto.getRandomValues` and `crypto.randomUUID` in UI sessions and
  compute workers: Linux OS CSPRNG (`getrandom`, fail-closed) in live desktop sessions and
  wall-clock previews, and a domain-separated deterministic `splitmix64-v1` stream (independent of
  `Math.random()`) in virtual-time previews and preflight.
- Broaden `@hewel/zgui-build` static `typeof` guard validation to sound branch-local existence
  proofs (blocking unguarded reads/writes and cross-function propagation), extend native
  `tsconfig` `lib` declarations with `ES2023.Array` and `ES2023.Collection` (excluding
  `ES2023.Intl`), and declare ambient `performance`, `crypto`, `setInterval`/`clearInterval`, and
  cancellation/event types in `@hewel/zgui`.
- Load trusted WGSL shader effects at startup in `zgui-static-render` (resolving CSS shader names
  against a validated local manifest and preserving filter coordinates and sampling reach across
  cropped captures).

### Fixed

- Declare `console`, `performance`, and `crypto` as `var` inside `declare global` in `@hewel/zgui`
  so `typeof globalThis.{console,performance,crypto}` resolves cleanly for downstream libraries
  such as `effect`.
- Wait for initial headless frame/shader compilation to settle before measuring idle CPU ticks in
  `headless_runtime_cli`, preventing false positives under software Lavapipe on CI.

## [0.1.5] - 2026-12-01

### Added

- Hand off scoped file descriptors to explicitly allowlisted Unix socket peers and child
  processes. Treat command-line file operands and copy/cut clipboard selections as scoped
  system entries, without granting write access to uncovered paths.
- Add bounded system file reads, image registration, Freedesktop thumbnail publication,
  non-recursive directory watches, and same-directory batch rename with recovery reports.
- Add headless static renderer (`zgui-static-render`, shipped alongside `zgui-host` in
  `@hewel/zgui-host-linux-x64`), raw raster socket streaming, raw immutable RGBA8 image blobs,
  and headless runtime/introspection APIs.
- Add GPU surface cache, restyle-free imperative 2D transform overrides, Wayland pinch gesture
  delivery, and accelerated transform pan/zoom frame rendering.
- Add tiered resource profiles, compile-time and dev memory guardrails (ADR-0013), and
  `namedImagePrefixes` capability with inline preview image files.
- Add `MAX_EXTENT = 4,000,000` single-pane compressed sub-row scrolling and logical-to-physical
  scroll anchoring for `VirtualList` (fixed-stride and measured) and `VirtualGrid`.

### Changed

- Live and Preview use an edge-to-edge root canvas with lower-priority host CSS (ADR-0011).
  Mount content can fill fixed-size surfaces without preventing auto-height popups from
  shrinking to their content. The counter owns its demo styling.
- Upgrade pinned upstream `zortax/zgui` from `ee29c7dc` to `b985e192` (PR #100 `perf/cheap-mount`),
  add passive Bridge turn batching (`Document::batch_writes` / `Dom::batch_writes`) across
  `UiBridge` and `BridgeGroup`, extend `SharedBlocks` with isolated strict sharing for
  `replace_inline_style`, and cache thread-local preflight stylesheet summaries in `zgui-style`.

### Fixed

- Avoid Solid development-mode strict-read warnings when passing reactive JSX spread props to
  `PopoverTrigger`, while keeping prop overrides and defaults reactive.
- Keep `layout_metrics` `contentSize` and `textTruncated` scale-invariant, raise the standalone
  image atlas per-pool texture ceiling, release thread-local `SYNTHESISED` style arcs via
  `LayoutStore::recycle` in `zgui-static-render` `Frame::build`, and include `zgui-static-core`
  and `zgui-static-render` in lockstep release checks (`tools/release.ts`).

## [0.1.4] - 2026-11-28

### Added

- Add optional `namespace` passthrough on `<LayerSurface>` (`LayerSurfacePlacement` /
  `LayerSurfaceProps`) in `@hewel/zgui` through `zgui-host` (`openLayer`, `updateLayer`, and
  `--layer-config`) to Wayland `zwlr_layer_shell_v1.get_layer_surface` (falling back to
  `application_id`), recreating the shell surface on reactive `namespace` changes and exposing
  `frame.layer` metadata (including effective `namespace`) in headless preview `*.frame.json`.
- Vendor `zgui-render-wgpu` and add Linux Vulkan DMA-BUF zero-copy `FrameStreamHandle` binding on
  `<Image>`/`<image>` (RGBA8, BGRA8, and GPU-converted NV12 with memfd/Fixture software fallback)
  plus opt-in `SCM_RIGHTS` frame submission and GPU-completion release credits over Unix sockets.
- Add capability-gated `systemFiles` service (`lstat`, paginated ICU4X-collated `readDir`,
  streaming file/trash jobs with interactive `onConflict`, volume discovery, Freedesktop thumbnail
  `ImageHandle` lookup, and `openExternal`), Wayland `Copy | Move` and directory/outbound file DnD,
  `Breadcrumb`, and headless `createSelectionModel` / `createMarqueeSelection` primitives.
- Upgrade per-app grant store to schema v2 (`listGrants`, `revokeGrant`, `clearGrants`), add
  `Calendar` and `DatePicker` components, add single-instance Activation forwarding with inbound
  Wayland `XDG_ACTIVATION_TOKEN` redemption (`getInitialActivation`, `onActivation`), bridge
  Jiff/ICU4X timezone/locale/collation APIs and `URL`/`URLSearchParams`/`TextEncoder`/`TextDecoder`
  globals, and add variable-height `VirtualList`, `AlertDialog`, `Table`, and `DataTable`.

### Fixed

- Harden Wave 4 host, service, and UI contracts: preserve explicit `--host-root` working directory
  in `zgui-js dev`, verify primary `appId` greeting before single-instance Activation handoff,
  enforce runtime user-authorization provenance on `persistSystemGrant`, deliver confined
  `ev.systemEntries` on external drops, wire native `ariaSort` and scoped `Table` selectors, and
  reseal `preview/baselines/counter` metadata.

## [0.1.3] - 2026-11-27

### Added

- Export Wayland `xdg_activation_v1` external focus-handoff tokens (`requestActivationToken`,
  `ActivationTokenOptions`) and lock-modifier queries (`getCapsLock`, `useCapsLock`, plus
  queue-time `NativeEvent.modifiers.{capsLock,numLock}` and `SessionLockSurface` focus modifier
  replay) from `@hewel/zgui`, backed by unforgeable physical-input grants and fail-closed session
  revocation.
- Add `zgui-js typecheck` CLI command (enabled by default in `zgui-js init` templates), export
  multi-root `syncCssModuleTypes` and `SyncCssModuleTypesOptions` from `@hewel/zgui-build`, add
  `BuildApplicationOptions.cssModuleInclude`, and watch external `tsconfig.json` CSS Module roots
  during `zgui-js dev`.
- Integrate `eslint-plugin-solid` (`0.20.1`) into `@hewel/zgui/oxlint`, add the
  `@hewel/zgui/oxlint/strict` preset (`zgui/prefer-stylesheet`), enable
  `zgui/no-static-component-stylesheet` and `zgui/no-getter-object-spread` in
  `@hewel/zgui/oxlint/recommended`, and ship precompiled TypeScript Oxlint plugins under
  `@hewel/zgui` (`dist/oxlint/*.js`).

### Fixed

- Pure shells apply CSS-only live reloads only in dev mode. A failed live stylesheet swap falls
  back to staged replacement, preserving the last healthy generation if the candidate is rejected.
- Prioritize explicit `--host-root` ahead of installed `@hewel/zgui-host-*` packages (failing
  closed when missing or invalid) and report conflicting module paths when duplicate Solid runtimes
  are detected.
- Surface plain `Error` `name`/`message` properties and QuickJS `[[ErrorData]]` stack traces in
  `console.*` without invoking user-defined getters.
- Rasterize SVG images at exact device-pixel demand so scaled vector assets stay crisp on HiDPI
  outputs.
- Resolve Solid 2.0 dev-mode reactive scope warnings, Cargo checkout ABI probing and single-pass
  bytecode packaging in the host runner, and managed `ShellSurface` theme and reduced-motion signal
  propagation.

## [0.1.2] - 2026-11-26

> Note: `0.1.1` was skipped prior to npm publication (`v0.1.2` includes all changes since `0.1.0`).

### Added

- Align `schemas/package.schema.json` and `zgui-host` capability parsing (`clipboard`, `sqlite`,
  `files`, `network`), add lossless per-origin `NetworkCapabilities.originRules` enforced by
  `host-services` `OriginPolicy`, and add the base-shell `@hewel/zgui/shell-host` runtime extension
  overlay host (`--extensions-overlay` watcher with lock-screen deferral, bounded `<= 64 KiB`
  session handoff, 3-phase commit with observation window, anti-resurrection Safe Base Shell
  rollback, and `--bytecode-cache-dir` `ZSQB` LRU cache).
- Support Wayland `niri-blur-shape-v1` rounded blur masks with continuous opacity, disjoint strip
  fallback, commit-boundary protocol reconciliation, lock-surface isolation, and opt-in preview
  evidence.

### Fixed

- CLI and npm release tests use the workspace and packed versions instead of a fixed release number.
- Preview teardown leaves time for native shutdown and telemetry without removing the per-disposer
  JavaScript timeout. Debug builds default to 200 ms per disposer; release builds default to 20 ms.
- Heavy menu, dialog, and Markdown editor preview tests use the functional profile on Lavapipe.
  Timing-sensitive suites keep the default profile.
- Serialize headless `wgpu`/Lavapipe `Driver` unit tests inside `zgui-host` to prevent Mesa 24
  concurrent-teardown `SIGSEGV` and 4-vCPU startup budget exhaustion.

## [0.1.0] - 2026-11-25

Initial public npm release of `zgui-js` — native Linux/Wayland desktop apps and Wayland shells
written in TypeScript, Solid 2.0, and Lightning CSS Modules, rendered natively by Rust (`zgui`,
Stylo, Taffy, Parley, `wgpu`/Vello) and QuickJS-NG with no browser DOM or WebView.

### Published Packages

All 6 public packages publish in lockstep at `0.1.0`:

- `@hewel/zgui` — compiled ES2022 `.js` + `.d.ts` zero-DOM Solid 2.0 UI SDK, renderer, themed
  components (`@hewel/zgui/components`), headless primitives (`@hewel/zgui/primitives`), typed
  memory router (`@hewel/zgui/router`), vector icons (`@hewel/zgui/icons`), `tsconfig.native.json`,
  and `oxlint` preset (`@hewel/zgui/oxlint/recommended`).
- `@hewel/zgui-services` — compiled `.js` + `.d.ts` capability-gated host services SDK.
- `@hewel/zgui-build` — programmatic compiler (`@solidjs/compiler` Oxc, Lightning CSS Modules
  `lightningcss-v1`, Rolldown), `tsrs` typechecker, host resolver, and app packager.
- `@hewel/zgui-host-linux-x64` — prebuilt Linux `x86_64` GNU `glibc >= 2.39` (`ubuntu-24.04`)
  `zgui-host` binary installed automatically via `@hewel/zgui-cli` `optionalDependencies`.
- `@hewel/zgui-cli` — `zgui-js` CLI (`init`, `dev`, `build`, `preview`, `package`, `doctor`,
  `inspect`, `smoke`) with prebuilt read-only `inspector-bundle/`.
- `create-zgui-js` — standalone project scaffolder (`bun create zgui-js`).

### Highlights

- **Zero-DOM Solid 2.0 SDK & Styling:** Compiled `@hewel/zgui` and `@hewel/zgui-services` packages
  with `#solid` zero-DOM isolation compatible with strict `tsrs` and official `tsc`
  (`skipLibCheck: false`, `exactOptionalPropertyTypes: true`), static `components.css` hoisting,
  native `--zgui-scrollbar-mode: overlay` scrollbars, native `inert` subtree isolation, scalar
  `ariaActiveDescendant`, and IME-safe `NativeKeyEvent.isComposing`.
- **Headless Primitives & Motion:** Unstyled behavioral primitives decoupled from built-in styles
  (`createPresence`, `createRetainedPresence`, `createOverlayState`, `createDismissLayer`,
  `createRovingFocus`, `createVirtualFocus`, `RadioGroupPrimitive`/`RadioItemPrimitive`,
  `SliderPrimitive`, and `Menu*Primitive` including cross-`PopupSurface` submenus and DPI-aware
  `headingToward` hover corridors), plus `createSpring` with shared per-bridge rAF ticking.
- **Wayland Shell Surfaces:** Declarative `LayerSurface`, `PopupSurface` (with `geometryInsets`
  via `xdg_surface.set_window_geometry`), `WindowSurface`, `SessionLockSurface`, reactive
  `useMonitors()` and `getBackgroundBlurSupported()`, and native frame-synchronous `blurRegion`
  resolution via `ext_background_effect_v1`.
- **Capability-Gated Host Services:** Manifest-declared HTTP/SSE/WebSocket, SQLite/KV (with
  `createKvState`), reactive `createHostQuery`, local files/bookmarks & XDG portals, clipboard,
  Unix sockets, commands, control channel, image handles, and isolated compute workers.
- **Fast Dev Loop, Packaging & Headless Preview:** Non-blocking async `tsrs`, CSS-only hot-swap,
  atomic staged reload with `createDevState`, self-hosted visual Inspector (`zgui-js inspect --ui`),
  self-contained bytecode app packaging (`zgui-js package --bytecode --desktop-entry` with
  redistributed `licenses/`), and deterministic headless Vulkan (`wgpu`/Lavapipe) offscreen preview
  verification.
- **Release Infrastructure:** Automated `ubuntu-24.04` GitHub Actions release pipeline with parallel
  Rust/vendor verification, `ldd`/glibc audit, isolated clean-runner installation verification,
  idempotent fail-closed SRI publishing, and npm Trusted Publishing (OIDC `--provenance`).

[Unreleased]: https://github.com/hewel/zgui-js/compare/v0.2.3...HEAD
[0.2.3]: https://github.com/hewel/zgui-js/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/hewel/zgui-js/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/hewel/zgui-js/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/hewel/zgui-js/compare/v0.1.8...v0.2.0
[0.1.8]: https://github.com/hewel/zgui-js/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/hewel/zgui-js/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/hewel/zgui-js/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/hewel/zgui-js/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/hewel/zgui-js/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/hewel/zgui-js/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/hewel/zgui-js/compare/v0.1.0...v0.1.2
[0.1.0]: https://github.com/hewel/zgui-js/releases/tag/v0.1.0
