# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

Linux/Wayland desktop developers and Rust/TypeScript systems engineers evaluating `zgui-js` through the repository `README.md` and technical documentation. They decide quickly whether `zgui-js` is a genuine native UI runtime or another browser/WebView wrapper.

## Product Purpose

`zgui-js` is a native UI host and SDK for writing Linux desktop applications and Wayland shells in TypeScript, TSX, Solid 2.0, and Lightning CSS Modules without a WebView or browser DOM. The README architecture diagram exists so a first-time reader grasps the full build-to-runtime-to-target execution boundary in seconds.

## Positioning

Zero-DOM native TSX pipeline: Bun runs strictly at build/CLI time to compile and SHA-256-seal an immutable package (JS or QuickJS `.qjsb` bytecode, CSS, assets, capability manifest); at runtime, a single Rust `zgui-host` process executes QuickJS-NG (`rquickjs`), Solid 2.0, and capability-gated `host-services`, driving upstream `zgui`'s native tree, Stylo CSS, Taffy/Parley layout, and wgpu/Vello GPU renderer across `crates/ui-bridge`. Both live Wayland desktop/shell sessions and headless offscreen previews run through the exact same production pipeline.

## Operating Context

- Primary reading surface for this work: GitHub `README.md` (~896 px content column) viewed in either light or dark theme via `<picture>`.
- Rendering engine for the architecture diagram: `crates/zgui-static-render` (Stylo, Taffy, Parley, Vello/wgpu offscreen PNG rasterizer driven by `tools/render-arch-diagram.ts`).

## Capabilities and Constraints

- Must preserve factual accuracy with `README.md`, `GLOSSARY.md`, and `llms.txt`:
  - Build time (Bun only): TSX/TS/`*.module.css`/assets → `packages/build` (`tsrs`, `@solidjs/compiler` Oxc, Lightning CSS, Rolldown) → Immutable SHA-256 package (JS or `.qjsb`, CSS, assets, manifest).
  - Runtime (single Rust `zgui-host` process, zero Bun): embedded QuickJS-NG + Solid 2.0 + bounded `host-services` (no `window`/`document`/`fetch`/`process`) communicating bidirectionally via `ui-bridge` with upstream `zgui` (native UI tree, Stylo CSS, Taffy/Parley, wgpu/Vello).
  - Dual targets sharing one production path: Live desktop / Wayland shell (`WindowSurface`, `LayerSurface`, `PopupSurface`, `SessionLockSurface`) and Headless offscreen preview (`zgui-host preview`, real GPU frames, sealed `result.json` evidence).
- Rendered solely through `zgui-static-render` CSS subset + inline SVG `<vector>` (no CSS `url()`, `@import`, `@font-face`, or `<image>` inside SVG).

## Evidence on Hand

- `README.md`, `GLOSSARY.md`, `llms.txt`, `crates/zgui-static-render/PROTOCOL.md`.
- Existing generator script `tools/render-arch-diagram.ts` (to be visually replaced, not patched).

## Product Principles

- Show process, trust, and runtime boundaries unmistakably (where Bun stops, where Rust starts, and where live and headless paths converge).
- Prefer structural clarity and technical authority over decorative SaaS chrome.
- Keep the diagram reproducible from tracked source code via `zgui-static-render`.
