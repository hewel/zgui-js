# Crate & Package Map

Quick orientation for locating code across workspace packages, workspace Rust crates, vendored `zgui-*` crates, and unvendored upstream dependencies.

## End-to-End Dataflow

```text
packages/ui (TSX / Solid 2.0 / styles.d.ts / primitives / components)
  → packages/build (@solidjs/compiler Oxc + Lightning CSS Modules + Rolldown)
  → packages/cli (`zgui-js` CLI + @hewel/zgui-host-* prebuilt host resolution)
  → crates/ui-bridge (JS↔DOM ops, properties.rs, canvas.rs)
  → vendor/zgui-dom (arena, mutations, dirty bits)
  → vendor/zgui-style (cascade, animations, native CSS profile)
  → vendor/zgui-layout (boxtree, flex/grid/inline layout, TextMap, fragment diff)
  → vendor/zgui-paint (lower, emit, ContentCache/atlas, walk/replay)
  → vendor/zgui-runtime (App, Window frame loop, editing/caret, doc_select, images)
  → vendor/zgui-platform-{wayland,headless} + vendor/zgui-render-wgpu
  → crates/zgui-host (shell surfaces, session host, inspector, dev_banner, bytecode, preview)
```

## Workspace Packages, Apps & Crates

| Path                              | Role                                                                                                                                                                                                               |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `packages/ui`                     | `@hewel/zgui` renderer, `styles.d.ts`, `shell.ts`, `@hewel/zgui/router`, `@hewel/zgui/primitives` (`*.ts`), `@hewel/zgui/components` (`*.ts`), `@hewel/zgui/oxlint`                                                |
| `packages/services`               | `@hewel/zgui-services` capability-gated host services (sockets, commands, control, clipboard, SQLite/KV, local files, HTTP/SSE/WS, compute workers)                                                                |
| `packages/build`                  | `@hewel/zgui-build` programmatic compiler (`@solidjs/compiler` Oxc + Lightning CSS Modules + Rolldown), `validate.ts`, `typecheck.ts`, `host.ts`, `package-app.ts`                                                 |
| `packages/cli`                    | `@hewel/zgui-cli` npm CLI (`zgui-js`: `init`, `dev`, `build`, `preview`, `package`, `doctor`, `inspect`, `smoke`)                                                                                                  |
| `packages/create-zgui-js`         | `create-zgui-js` scaffolding entrypoint (`bun create zgui-js`)                                                                                                                                                     |
| `packages/host-linux-{x64,arm64}` | Prebuilt `zgui-host` platform packages; Linux x64 also ships `zgui-static-render`                                                                                                                                  |
| `apps/devtools/inspector`         | Self-hosted `zgui-js` visual Inspector window (`zgui-js inspect --ui`)                                                                                                                                             |
| `apps/examples/*`                 | Runnable example applications (`counter`, `css-modules`, `md-editor`, `gallery`, etc.)                                                                                                                             |
| `apps/examples/md-preview`        | Native scrolling window for complete pages produced by the `zgui-static-render` Markdown example (`bun run dev:md-preview [file.md]`)                                                                              |
| `crates/ui-bridge`                | QuickJS↔DOM bridge (`properties.rs`, `canvas.rs`, `events.rs`)                                                                                                                                                     |
| `crates/js-runtime`               | QuickJS-NG engine, verified module/bytecode loader, bounded bridge turns, host globals                                                                                                                             |
| `crates/host-services`            | Async network (`network/`), SQLite (`sqlite.rs`), unified files/grants (`fs/`), compute workers (`compute_worker.rs`), sockets, commands, clipboard                                                                |
| `crates/zgui-host`                | Wayland/headless runner, atomic/CSS-only reload (`session_host.rs`), dev banner (`dev_banner.rs`), visual inspector (`inspector.rs`), bytecode compiler, preview driver (`preview/`)                               |
| `crates/zgui-static-core`         | Shared resource validation, confined image reads, and SVG decode                                                                                                                                                   |
| `crates/zgui-static-render`       | Headless layout, rasterization and [in-process Rust text selection](../../crates/zgui-static-render/README.md); the binary exposes the separate [v1 control protocol](../../crates/zgui-static-render/PROTOCOL.md) |

## Vendored Upstream Crates (`vendor/`)

All 20 crates below are excluded from the root Cargo workspace (`Cargo.toml` `[workspace] exclude`) and wired via `[patch."https://github.com/zortax/zgui"]`. Run their tests with `bun run test:vendor` (or `bun run test:vendor <crate>`). Patch rationale and upstream provenance live in [`vendor/README.md`](../../vendor/README.md).

| Crate                                       | Owns                                                                          | Key entry files                                                                    |
| ------------------------------------------- | ----------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `vendor/zgui-vocab`                         | Shared event, pointer/pinch, and imperative transform vocabulary              | `src/lib.rs`, `src/input/pinch.rs`, `src/transform.rs`                             |
| `vendor/zgui-scene`                         | Display list primitives, spatial tree, clip table                             | `src/scene/mod.rs`, `src/spatial/space.rs`                                         |
| `vendor/zgui-render`                        | Renderer trait, frame outcomes and statistics                                 | `src/renderer.rs`, `src/outcome.rs`                                                |
| `vendor/zgui-testkit-scene`                 | Scene transcript helpers for paint/scene tests                                | `src/transcript/scene.rs`                                                          |
| `vendor/zgui-dom`                           | DOM arena, mutations, dirty propagation, effective inert predicate            | `src/arena/store.rs`, `src/mutate/edit/build.rs`, `src/mutate/edit/interaction.rs` |
| `vendor/zgui-input`                         | Hit-testing, pointer capture, gestures, IME state, focus order & focus traps  | `src/hit/mod.rs`, `src/focus/order.rs`, `src/focus/trap.rs`, `src/router/mod.rs`   |
| `vendor/zgui-a11y`                          | AccessKit tree projection, incremental diffing, relations, inbound AT intents | `src/world.rs`, `src/build/mod.rs`, `src/project/children.rs`                      |
| `vendor/zgui-style`                         | Stylo cascade, animations, native CSS profile                                 | `tests/stylex_profile.rs`                                                          |
| `vendor/zgui-layout`                        | Box tree, layout, scroll regions, inline `TextMap`, fragment diff             | `src/boxtree/build.rs`, `src/inline/resolved.rs`, `src/fragment/diff/mod.rs`       |
| `vendor/zgui-paint`                         | Style lowering, `clip-path`, vector/image emit, atlas cache                   | `src/lower/clip.rs`, `src/walk/mod.rs`                                             |
| `vendor/zgui-render-wgpu`                   | GPU composition, frame upload, DMA-BUF import                                 | `src/frame/plan.rs`, `src/renderer/draw.rs`                                        |
| `vendor/zgui-scroll`                        | Scroll physics, chaining, overscroll                                          | `src/scroller/`                                                                    |
| `vendor/zgui-text-parley`                   | Parley/fontique text shaping & CJK-safe glyph rasterization                   | `src/raster/glyphs.rs`, `src/shape/glyphs.rs`                                      |
| `vendor/zgui-view` / `vendor/zgui-view-dom` | Reactive views, DOM observations, imperative transform hooks                  | `src/lib.rs`, `src/dom/mod.rs`                                                     |
| `vendor/zgui-runtime`                       | Multi-surface loop, frame pipeline, pinch/wheel coalescing                    | `src/app.rs`, `src/window/frame.rs`, `src/window/input.rs`                         |
| `vendor/zgui-platform`                      | Surface, monitor, input-region traits                                         | `src/surface/mod.rs`, `src/surface/region.rs`                                      |
| `vendor/zgui-platform-headless`             | Deterministic headless backend for tests & preview                            | `src/platform.rs`, `src/surface.rs`                                                |
| `vendor/zgui-platform-wayland`              | Wayland/SCTK backend (layer-shell, xdg-popup, pinch gestures, clipboard, DnD) | `src/surface/mod.rs`, `src/driver/gestures.rs`, `src/input/dnd.rs`                 |
| `vendor/zgui`                               | Top-level re-export facade                                                    | `src/lib.rs`                                                                       |

## Unvendored Upstream Crates

These live in the pinned `zortax/zgui` git checkout (`~/.cargo/git/checkouts/zgui-*/`), **not** in `vendor/`:

`zgui-wgpu`, `zgui-atlas`, `zgui-image`, `zgui-geom`, `zgui-css`, `zgui-color`, `zgui-bits`, `zgui-edit`, `zgui-anim`, `zgui-elements`, `zgui-reactive`.

Check the table above before searching `vendor/` for a crate. Locate exact checkout paths offline with `cargo metadata --locked --offline --format-version 1 --filter-platform x86_64-unknown-linux-gnu`. Note that `KeyState`/`PointerAction` live in `zgui::vocab`, while `SurfaceEvent::Key` and `PointerEvent` live in `zgui::platform`. When a feature touches GPU rendering (`vendor/zgui-render-wgpu`), prefer CPU/atlas-cached solutions in `vendor/zgui-paint` unless GPU pass, target, or readback changes are strictly required.
