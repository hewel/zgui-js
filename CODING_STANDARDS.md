# Coding standards

These engineering standards cover design decisions that automated checks do not catch. Formatting (`oxfmt`), lint (`oxlint` and `@hewel/zgui/oxlint`), strict `exactOptionalPropertyTypes` typechecking, Lightning CSS validation, `styles.d.ts` to `properties.rs` parity, and Clippy are enforced by `bun run check` and omitted here.

## Solid 2.0 and native lifetimes

- **Owner-scoped native nodes.** Keep conditional native nodes inside the Solid owner that controls their presence. A removed node becomes invalid when its bridge turn finishes. Re-showing creates a fresh node, so memoize independent content separately if you want to preserve state.
- **Solid 2.0 batching and callbacks.** Reading a signal synchronously after `setSignal(v)` inside the same `createEffect` returns the previous value. Derive follow-up work from the local value or a reactive effect instead. Wrap intentional non-tracking reads in `untrack(...)`. Never call parent signal setters synchronously inside `children` render callbacks or `createMemo`. Declare interface callbacks as function properties (`readonly fn: (...) => ...`) rather than method syntax so callers satisfy `typescript(unbound-method)`.
- **Same-turn overlay construction.** Build nested overlay content inside the same-turn `createEffect` in `packages/ui/src/components/overlay.ts` so eager `Portal` construction stays within JS stack budgets on initially open dialogs.
- **Batched root lifecycle.** Batch native root mounting and disposal so tree-order reactions settle once and teardown never registers events on retiring sessions.
- **Fix boundary violations at the seam.** When `bun run lint` or `packages/build/src/validate.ts` flags a boundary violation, fix the SDK or component seam instead of weakening lint rules.

## Native host, overlays, and budgets

- **Bounded Rust array reads.** Read inbound JS array lengths in Rust with one bounded `u32` snapshot before allocation, without consulting mutable JavaScript globals.
- **Atomic inline styles.** A native `style` update replaces all application inline declarations, including `--*` custom properties. Emit dynamic styles and `--*` variables together in one `NativeStyle` object or string.
- **Host-owned dev overlays and lock isolation.** Inserting a host-owned overlay (`PickerOverlay` or `DevBanner`) increments `window.dom().revision()`. Keep same-frame hover-to-click hit testing resilient to that revision bump, never evaluate app JS getters, redact secure inputs, and refuse dev overlays and inspection on `SessionLockSurface`.
- **Ibex bytecode contract.** Keep the canonical `.mjs` module name and `.mjs.map` sidecar for each sealed `.ibc` artifact so diagnostics and sibling imports resolve consistently. Pass `--source-dir` to `zgui-host compile-bytecode` to confine sibling resolution to staged package sources.
- **Runtime budgets.** Keep interactive trees and event handlers within `--max-js-stack-bytes` and profile memory and duration budgets.

## Scoped styles and upstream resources

- **Static rules in CSS, runtime values inline.** Author static layout, tokens, and discrete `[data-*]` or pseudo-class rules in `src/app.css` and `*.module.css`, compose classes with `cx(...)` onto `class`, and reserve `style={{ ... }}` for continuous dynamic values. See [`docs/specs/ui-and-styling.md`](docs/specs/ui-and-styling.md).
- **Stylo hot-path attributes.** On styled `@hewel/zgui/components` rows, rely on `:focus` and `:hover` instead of toggling extra `data-*` attributes on every pointer or key move. Reserve `data-highlighted` hooks for headless `@hewel/zgui/primitives`.
- **Attribute-scoped part styles.** Scope component part styles to their own context-derived attributes when ancestor selectors could cross nested component roots. Keep all upstream CSS adaptations inside `packages/build/src/sync-ui-resources.ts` so regenerated files and static `components.css` hoisting emit identical rules.
- **Generated stylesheet refresh.** Refresh `packages/ui/src/components/generated/` from `crates/ui-bridge/examples/ui_resources.rs` through `packages/build/src/sync-ui-resources.ts` while preserving upstream license headers and provenance.

## Vendored crates and cross-crate invariants

- **Document every vendor patch.** Record non-trivial upstream fixes in [`vendor/README.md`](vendor/README.md) with root cause and regression command, and register new test targets in `tools/test-vendor.mjs`.
- **Atlas tile residency.** Any new derived `AtlasKey` namespace for shared images in `vendor/zgui-paint` must register residency in `ContentCache::image_tile_resident` and clean up in `remove_shared_tile` and `clear` so preview readiness does not hit `E_ASSET_TIMEOUT`.
- **Half-resolution GPU alignment and `RawRgba` attach.** Anchor half-resolution render targets in `vendor/zgui-render-wgpu` on even device-pixel origins so odd-pixel pan or zoom never panics in `target/scale.rs`. Attach already-decoded in-memory `RawRgba` `zgui-blob://` sources synchronously in `vendor/zgui-runtime/src/images.rs` (`ImageLoader::set_source`) and keep `ATLAS_SOFT_BYTES` headroom so rapid raster swaps do not flash blank frames.
- **Shared runtime test helpers.** Extend `vendor/zgui-runtime/tests/support/mod.rs` instead of duplicating `Renderer` or `Platform` trait stubs in new integration tests.

## Verification discipline

- Test observable behavior at the real boundary rather than mocking the host in JavaScript.
- Keep pure-JS compiler, CLI, policy, math, and state-machine invariants in `tests/build/` and strict type boundaries in `tests/types/`.
- Verify UI components, overlays, menus, shell surfaces, host services, reload, and rendering end-to-end through real `zgui-host` preview suites in `tests/preview/` and Rust integration tests in `crates/`.
- Assert observable outputs users experience (layout bounds, painted PNG pixels, `*.frame.json`, `scrollMetrics`, returned errors, and exit codes) instead of internal helper calls or uninspected captures.
