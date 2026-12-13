# Architecture

`zgui-js` runs TypeScript and TSX applications natively on Linux without a WebView or a browser DOM. Bun compiles application code at build time into a SHA-256 sealed package. At runtime, a single Rust `zgui-host` process executes the package in Ibex and drives the native `zgui` engine for styling, layout, text, input, and GPU rendering.

## System boundaries

The runtime splits work across three processes and layers.

```text
packages/ui (TSX, Solid 2.0, styles.d.ts, primitives, components)
  packages/build (@solidjs/compiler Oxc, Lightning CSS Modules, Rolldown)
  packages/cli (zgui-js CLI, @hewel/zgui-host-* binary lookup)
  crates/zgui-host (package loader, Wayland and headless hosting, reload, inspector, preview)
  crates/js-runtime (Ibex VM, verified ES modules and .ibc bytecode, watchdog and turn guards)
  crates/ui-bridge (JS to DOM operations, properties.rs, canvas.rs, events.rs)
  crates/host-services (network, SQLite, files, sockets, commands, clipboard, workers)
  vendor/ibex (JavaScript compiler, bytecode verifier, VM, heap, and values)
  vendor/zgui-*, vendor/cephal, vendor/parley (DOM arena, Stylo cascade, Cephal layout, Parley text, Vello and wgpu paint)
```

Live desktop windows, multi-surface Wayland shells, and headless offscreen previews share the package loader, Ibex engine, `ui-bridge`, layout, and GPU renderer. Preview replaces only the platform backend (`zgui-platform-headless`) and external I/O providers (`Fixture runtime`).

## Design decisions

Each boundary below reflects an explicit engineering tradeoff.

- **No browser DOM or WebView.** Application code mutates opaque native node handles through `crates/ui-bridge`. There is no `window`, `document`, `fetch`, or `process`.
- **Single JS session across all surfaces.** A desktop shell with multiple monitors, bars, popups, and lock screens shares one Solid 2.0 reactive graph, one theme state, and one IPC pool. Splitting surfaces into separate JS runtimes would force JSON serialization across theme and selection updates.
- **Domain-agnostic runtime.** `zgui-js` owns pixel, input, layer-shell, popup, and session-lock protocols plus generic IPC transports (Unix sockets, allowlisted commands, control messages, and DMA-BUF frame streams). Desktop daemons such as NetworkManager, BlueZ, PipeWire, PAM, CalDAV sync, and media codecs live outside `zgui-host` in separate processes.
- **No AST hot module replacement.** Live AST signal patching cannot preserve native node handles, focus traps, scroll locks, or host service leases across arbitrary edits. `zgui-host` hot-swaps CSS-only edits in place and uses atomic staged reload with opt-in `createDevState` snapshots for JS edits.
- **Native host time, locale, and media outside JS heap.** IANA time zones (`jiff`), locale formatting and natural collation (`icu4x`), encoded images (`Image handle`), and video frames (`Frame stream`) stay in Rust memory so they do not exhaust JS heap and turn budgets.
- **Bun and Rust native toolchain.** All build, typecheck, lint, and formatting stages use native tools: Bun, Rolldown, `@solidjs/compiler` (Oxc with WASI fallback), Lightning CSS, `tsrs`, `oxlint`, `oxfmt`, and Cargo. Babel and StyleX are not used.

## Workspace packages, apps, and crates

| Path                        | Owns                                                                                                                                                                                                                  |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `packages/ui`               | `@hewel/zgui` renderer, intrinsic elements, shell APIs, `@hewel/zgui/router`, `@hewel/zgui/primitives`, `@hewel/zgui/components`, `@hewel/zgui/icons`, `@hewel/zgui/shell-host`, and `@hewel/zgui/oxlint`             |
| `packages/services`         | `@hewel/zgui-services` typed host-service client APIs                                                                                                                                                                 |
| `packages/build`            | `@hewel/zgui-build` programmatic compiler, validator, `tsrs` runner, host resolver, and app packager                                                                                                                  |
| `packages/cli`              | `@hewel/zgui-cli` npm CLI (`zgui-js`) and bundled Inspector UI                                                                                                                                                        |
| `packages/create-zgui-js`   | `create-zgui-js` project scaffolder (`bun create zgui-js`)                                                                                                                                                            |
| `packages/host-linux-x64`   | Prebuilt Linux `x86_64` glibc `zgui-host` and `zgui-static-render` binaries                                                                                                                                           |
| `packages/host-linux-arm64` | Reserved private Linux `aarch64` host package                                                                                                                                                                         |
| `apps/devtools/inspector`   | Self-hosted `zgui-js` visual Inspector window (`zgui-js inspect --ui`)                                                                                                                                                |
| `apps/examples/*`           | Runnable example applications, including `counter`, `css-modules`, `md-editor`, `md-preview`, `gallery`, `motion-lab`, `sysmon`, and `workspace`                                                                      |
| `crates/zgui-host`          | Package and bytecode loader, Wayland and headless host, atomic and CSS-only reload, dev banner, visual inspector, memory ledger, and preview runner                                                                   |
| `crates/js-runtime`         | Embedded Ibex engine, verified module and `.ibc` bytecode loader, watchdog and turn guards, and Web globals                                                                                                           |
| `crates/ui-bridge`          | JS to native DOM bridge (`properties.rs`, compiled templates and initial slot hydration, generational node arena, lazy turns, `canvas.rs`, `events.rs`, `dismiss.rs`, `editing.rs`, topology epochs, and work counts) |
| `crates/host-services`      | Async network, SQLite, workspace files, system files, grants, clipboard, Unix sockets, commands, control channel, and compute workers                                                                                 |
| `crates/zgui-static-core`   | Shared static resource validation, confined image reads, SVG decode, and pixel capture helpers                                                                                                                        |
| `crates/zgui-static-render` | Headless layout, text selection, and GPU rasterization library and v1 socket daemon                                                                                                                                   |

## Vendored workspaces and upstream crates

[`vendor/ibex`](../../vendor/ibex/PATCHES.md) is an excluded, standalone Cargo workspace. The host uses path dependencies under `vendor/ibex/crates/`, not Cargo patches. Nix, CI, and release builds select Clang for the VM's C dispatch kernel. `bun run test:vendor ibex` exercises the default workspace and the host's Intl and shared-memory features.

Twenty-two upstream `zortax/zgui` crates and two twin-gated `crates.io` forks (`vendor/cephal` and `vendor/parley`) live under `vendor/`, excluded from the root Cargo workspace and wired through `[patch."https://github.com/zortax/zgui"]` and `[patch.crates-io]` in `Cargo.toml`. Run their tests with `bun run test:vendor` or `bun run test:vendor <crate>`. Patch root causes and regression gates live in [`vendor/README.md`](../../vendor/README.md).

| Crate                           | Owns                                                                                | Key files                                                                          |
| ------------------------------- | ----------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `vendor/zgui-vocab`             | Event, pointer, pinch, and imperative transform types                               | `src/lib.rs`, `src/input/pinch.rs`, `src/transform.rs`                             |
| `vendor/zgui-scene`             | Display list items, spatial tree, and clip table                                    | `src/scene/mod.rs`, `src/spatial/space.rs`                                         |
| `vendor/zgui-render`            | Renderer trait, frame outcomes, and statistics                                      | `src/renderer.rs`, `src/outcome.rs`                                                |
| `vendor/zgui-testkit-scene`     | Scene transcript helpers for paint tests                                            | `src/transcript/scene.rs`                                                          |
| `vendor/zgui-dom`               | DOM arena, mutations, dirty bits, and effective inertness                           | `src/arena/store.rs`, `src/mutate/edit/build.rs`, `src/mutate/edit/interaction.rs` |
| `vendor/zgui-image`             | Raster image decoding, mip chains, and legacy `zgui-bytes:` registry                | `src/lib.rs`, `src/fused.rs`                                                       |
| `vendor/zgui-input`             | Hit testing, pointer capture, gestures, IME state, focus order, and focus traps     | `src/hit/mod.rs`, `src/focus/order.rs`, `src/focus/trap.rs`, `src/router/mod.rs`   |
| `vendor/zgui-a11y`              | AccessKit projection, incremental diffing, relations, and inbound AT intents        | `src/world.rs`, `src/build/mod.rs`, `src/project/children.rs`                      |
| `vendor/zgui-style`             | Stylo cascade, animations, and native CSS preflight profile                         | `src/driver/recalc.rs`, `tests/stylex_profile.rs`                                  |
| `vendor/zgui-layout`            | Box tree, flex and grid layout, scroll regions, inline `TextMap`, and fragment diff | `src/boxtree/build.rs`, `src/inline/resolved.rs`, `src/fragment/diff/mod.rs`       |
| `vendor/zgui-atlas`             | Shelf-packed texture atlas pools, adaptive initial page sizing, and LRU eviction    | `src/atlas/mod.rs`, `src/atlas/pool.rs`, `src/atlas/limits.rs`                     |
| `vendor/zgui-paint`             | Style lowering, `clip-path`, vector and image emit, and atlas cache                 | `src/lower/clip.rs`, `src/walk/mod.rs`                                             |
| `vendor/zgui-render-wgpu`       | GPU composition, frame upload, and DMA-BUF import                                   | `src/frame/plan.rs`, `src/renderer/draw.rs`                                        |
| `vendor/zgui-scroll`            | Scroll physics, chaining, and overscroll                                            | `src/scroller/`                                                                    |
| `vendor/zgui-text-parley`       | Parley and fontique text shaping and CJK glyph rasterization                        | `src/raster/glyphs.rs`, `src/shape/glyphs.rs`                                      |
| `vendor/zgui-view`              | Reactive view traits and imperative transform hooks                                 | `src/lib.rs`, `src/event/cx.rs`                                                    |
| `vendor/zgui-view-dom`          | DOM observations and view binding                                                   | `src/lib.rs`, `src/dom/mod.rs`                                                     |
| `vendor/zgui-runtime`           | Multi-surface loop, frame pipeline, editing, document selection, and images         | `src/app.rs`, `src/window/frame.rs`, `src/window/input.rs`                         |
| `vendor/zgui-platform`          | Surface, monitor, input-region, blur, and lock traits                               | `src/surface/mod.rs`, `src/surface/region.rs`                                      |
| `vendor/zgui-platform-headless` | Deterministic offscreen backend for tests and preview                               | `src/platform.rs`, `src/surface.rs`                                                |
| `vendor/zgui-platform-wayland`  | Wayland SCTK backend for layers, popups, locks, blur, pinch, clipboard, and DnD     | `src/surface/mod.rs`, `src/driver/gestures.rs`, `src/input/dnd.rs`                 |
| `vendor/zgui`                   | Top-level re-export facade                                                          | `src/lib.rs`                                                                       |
| `vendor/cephal`                 | Incremental CSS block, flex, and grid layout solver (`same_contribution` pruning)   | `src/schedule/mod.rs`, `tests/incremental.rs`                                      |
| `vendor/parley`                 | Rich-text layout and `bough` table-shaping / ASCII break fast paths                 | `src/bough/`, `src/shape/mod.rs`, `tests/parley_twin.rs`                           |

The remaining upstream crates live in the Cargo git checkout rather than `vendor/`: `zgui-wgpu`, `zgui-geom`, `zgui-css`, `zgui-color`, `zgui-bits`, `zgui-edit`, `zgui-anim`, `zgui-elements`, and `zgui-reactive`. Locate their exact checkout paths offline with:

```sh
cargo metadata --locked --offline --format-version 1 --filter-platform x86_64-unknown-linux-gnu
```

When a feature changes rendering, prefer CPU or atlas-cached work in `vendor/zgui-paint` unless GPU passes, targets, or readback must change in `vendor/zgui-render-wgpu`.

## Pinned toolchain and dependency baseline

Keep `Cargo.lock` and `bun.lock` pinned when working in this repository.

| Component             | Pinned identity                                                                                                             |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| Rust                  | `1.100.0` (`rust-toolchain.toml`)                                                                                           |
| `zortax/zgui`         | `e5ee44fb3c2bdeaf78364330ff24e8ed62677a18` (plus patched `fontique` from the same revision)                                 |
| Ibex                  | `268e3c896c5f43aaaef7de769fb6caf51cadbe67` ([`vendor/ibex/REVISION`](../../vendor/ibex/REVISION))                           |
| `tikv-jemallocator`   | `0.6` (`unprefixed_malloc_on_supported_platforms`, Linux glibc host global allocator)                                       |
| Bun                   | `>= 1.4.4` (`bunfig.toml` uses `linker = "isolated"`)                                                                       |
| Solid 2.0             | `solid-js`, `@solidjs/universal`, `@solidjs/signals`, and `@solidjs/compiler` at `2.0.1`                                    |
| CSS Modules           | `lightningcss` `1.33.0` (`lightningcss-v1` profile)                                                                         |
| Bundler and typecheck | `rolldown` `1.3.2` and `tsrs` `7.1.0-beta.tsrs2`                                                                            |
| Lint and format       | `oxlint` `1.94.0` (`typeAware: true`, `eslint-plugin-solid` `0.20.1`) and `oxfmt` `0.79.0`                                  |
| Layout and text       | `cephal` `0.2.0` (`vendor/cephal`), `parley` `0.11.1` (`complex-scripts`, `vendor/parley`), `jiff` `1.0`, and `icu4x` `2.4` |
