# zgui-js

Native Linux desktop applications and Wayland shells written in TypeScript, TSX, Solid 2.0, and Lightning CSS Modules, with no WebView and no browser DOM.

Bun compiles application code at build time into an immutable, SHA-256 sealed package (JavaScript or optional V8 `.v8bc` code-cache containers). At runtime, Bun stops. A single Rust `zgui-host` process executes the package inside V8 158 (with pointer compression) and drives upstream `zgui` for the native UI tree, Stylo CSS, Taffy and Parley layout, GPU rendering, input dispatch, and capability-gated host services.

> `zgui-js` builds on pinned revisions of [`zortax/zgui`](https://github.com/zortax/zgui). It is independently maintained and is not affiliated with `zgui`.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/architecture-light.png" />
  <img
    alt="zgui-js architecture: Bun compiles TSX, TypeScript, and CSS Modules through packages/build into a SHA-256 sealed package. At runtime a single Rust zgui-host process runs V8 158, Solid 2.0, and capability-gated host-services across ui-bridge into upstream zgui for both live Wayland surfaces and headless offscreen previews."
    src="docs/assets/architecture-light.png"
  />
</picture>

Rendered natively by [`crates/zgui-static-render`](crates/zgui-static-render). Regenerate both light and dark images with `bun tools/render-arch-diagram.ts`.

Four boundaries organize the runtime and SDK (domain terms are defined in [`GLOSSARY.md`](GLOSSARY.md)):

1. **Zero-DOM native UI and Lightning CSS Modules (`@hewel/zgui`).** A Solid 2.0 universal renderer drives opaque native node handles across `crates/ui-bridge`, paired with `@hewel/zgui/components`, unstyled `@hewel/zgui/primitives`, `@hewel/zgui/router`, `@hewel/zgui/icons`, and Lightning CSS Modules (`lightningcss-v1`).
2. **Immutable packages and fast dev loop (`packages/build`, `packages/cli`, `crates/zgui-host`).** Builds typecheck with pinned `tsrs`, compile TSX with `@solidjs/compiler` (Oxc), merge CSS with Lightning CSS, and seal packages with SHA-256 digests. In `dev`, `tsrs` runs asynchronously, CSS-only edits hot-swap Stylo stylesheets without restarting V8, and JS edits run atomic staged reloads with `createDevState`.
3. **Shared offscreen preview and visual inspector (`crates/zgui-host/src/preview`, `apps/devtools/inspector`).** Headless previews run the exact production package loader, V8 runtime, bridge, layout, and GPU renderer on `zgui-platform-headless`, writing sealed `result.json` evidence and PNG captures. Live `--dev-inspect` sessions expose a `0600` Unix socket, an in-window picker (`Ctrl+Shift+I`), and a self-hosted Inspector window (`zgui-js inspect --ui`).
4. **Capability-gated host services (`crates/js-runtime`, `crates/host-services`, `@hewel/zgui-services`).** JavaScript runs without `window`, `document`, `fetch`, `process`, or `Intl`. All host I/O (origin-allowlisted HTTP, SSE, WebSocket, SQLite, local and system files, clipboard, Unix sockets, DMA-BUF frame streams, descriptor handoff, commands, control messages, and compute workers) requires explicit manifest capabilities and retires with its session generation.

## Requirements

### App development from npm

No Rust or C toolchain is required on Linux `x86_64` (`glibc >= 2.39`):

| Component     | Requirement                                                                                                           |
| ------------- | --------------------------------------------------------------------------------------------------------------------- |
| Bun           | `>= 1.4.4`                                                                                                            |
| Linux runtime | `x86_64` GNU `glibc >= 2.39` (`ubuntu-24.04` baseline) with Wayland, Vulkan, Fontconfig, FreeType, and `libxkbcommon` |
| Graphics      | Vulkan adapter supported by `wgpu`, or Mesa `llvmpipe` for headless preview                                           |

### Building from source

| Component        | Requirement                                                                                                                                                                              |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust             | `1.100.0` (pinned in [`rust-toolchain.toml`](rust-toolchain.toml))                                                                                                                       |
| Native toolchain | C and C++ compiler (for `jemalloc` and native build scripts) plus development headers for Wayland, Vulkan, Fontconfig, FreeType, and `libxkbcommon` (or [`shell.nix`](shell.nix) on Nix) |
| JS dev tools     | Pinned `tsrs`, `oxlint`, `eslint-plugin-solid`, and `oxfmt` installed locally via Bun                                                                                                    |

## Published packages

All six public packages publish in lockstep on npmjs.org (see [`docs/specs/release.md`](docs/specs/release.md)):

| Package                                                           | Role                                                                                                    |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| [`@hewel/zgui`](packages/ui/README.md)                            | Zero-DOM Solid 2.0 native UI SDK, components, headless primitives, router, icons, and Oxlint presets    |
| [`@hewel/zgui-services`](packages/services/README.md)             | Capability-gated host service APIs                                                                      |
| [`@hewel/zgui-build`](packages/build/README.md)                   | Programmatic compiler, `tsrs` runner, host resolver, and app packager                                   |
| [`@hewel/zgui-cli`](packages/cli/README.md)                       | `zgui-js` CLI (`init`, `dev`, `build`, `typecheck`, `preview`, `package`, `doctor`, `inspect`, `smoke`) |
| [`create-zgui-js`](packages/create-zgui-js/README.md)             | Project scaffolder (`bun create zgui-js`)                                                               |
| [`@hewel/zgui-host-linux-x64`](packages/host-linux-x64/README.md) | Prebuilt Linux `x86_64` glibc `zgui-host` and `zgui-static-render` binaries                             |

## Quick start

### Create a standalone app

```sh
bun create zgui-js my-app
cd my-app
bun install
bunx zgui-js doctor
bun run dev
```

To scaffold a Wayland desktop shell instead, run `bun create zgui-js my-shell --template wayland-shell`.

Common CLI commands:

```sh
bunx zgui-js build --bytecode
bunx zgui-js package --bytecode --desktop-entry --out dist-app
bunx zgui-js preview --out preview-out
bunx zgui-js inspect --ui --socket /tmp/app.inspect.sock
```

### Develop from this repository

```sh
bun install --frozen-lockfile
bun run dev --app counter
```

Common workspace commands:

```sh
bun run doctor
bun run dev --app md-editor
bun run dev:md-flowchart
bun run dev:md-preview
bun run build --app counter --bytecode
bun run package --app md-editor --bytecode --out target/md-editor-pkg
bun run preview --app counter --scenario preview/scenarios/counter-virtual.json --out target/preview-counter-001
```

## Examples

Run any example with `bun run dev --app <name>` or `bun run preview --app <name>`:

| Application   | Demonstrates                                                                                                                   |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `counter`     | Signals, derived values, native buttons, and click events                                                                      |
| `css-modules` | Scoped Lightning CSS Modules, nesting, `--zui-*` themes, and `@layer zgui.components`                                          |
| `md-editor`   | Local-first Markdown Studio with `SplitPane`, `TreeView`, SQLite FTS5, files, router, Mermaid flowcharts, and auxiliary window |
| `md-preview`  | Native scrolling window receiving static pages rendered by `zgui-static-render` (`bun run dev:md-preview`)                     |
| `lists`       | Dynamic lists, `<VirtualList>`, and native node identity reuse                                                                 |
| `async`       | Timers, frame callbacks, promises, and host services                                                                           |
| `editing`     | Native single-line and multiline editing, UTF-16 selection, IME composition, read-only, and disabled states                    |
| `components`  | Styled controls, layout tokens, themes, badges, and cards                                                                      |
| `controls`    | Inputs, checkboxes, radios, switches, sliders, progress bars, and spinners                                                     |
| `composition` | Accordions, collapsibles, avatars, input groups, and nested themes                                                             |
| `selection`   | Controlled and uncontrolled choice controls                                                                                    |
| `tabs`        | Keyboard-navigable tabs and panels                                                                                             |
| `gallery`     | Interactive example covering themes, overlays, menus, and `CommandPalette`                                                     |
| `motion-lab`  | `createSpring`, `createCanvasScene`, `<VirtualGrid>`, and reduced motion                                                       |
| `sysmon`      | System monitor using `spawnCommand`, `onControlMessage`, canvas gauges, and `<VirtualList>`                                    |
| `workspace`   | Multi-panel workspace combining `Menubar`, `ContextMenu`, `DropdownMenu`, `Dialog`, `HoverCard`, and tabs                      |

## Checks and tests

```sh
bun run fmt:check     # oxfmt check across the repository
bun run lint          # build stale SDK dist and run oxlint --deny-warnings
bun run typecheck     # typecheck workspace packages, type fixtures, and apps with tsrs
bun run smoke         # build and verify the compiler and runtime smoke fixture
bun run test:build    # pure-JS compiler, CLI, policy, and SDK contract tests
bun run test:rust     # workspace Rust tests and cargo clippy -D warnings offline
bun run test:vendor   # offline test suites for patched vendor/ crates
bun run check         # fmt:check, lint, typecheck, test:build, test:rust, and test:vendor
bun run test:preview  # build counter and zgui-host, then run headless GPU preview suites
```

Install the tracked pre-commit hook with `bun run hooks:install`. Set `ZGUI_CARGO_TIMEOUT_MS` (milliseconds) to override the bounded Cargo timeout in `test:rust` and `test:vendor`.

## Specifications and reference docs

- [`docs/specs/architecture.md`](docs/specs/architecture.md) describes system boundaries, design decisions, workspace layout, vendored crates, and pinned dependencies.
- [`docs/specs/runtime-and-build.md`](docs/specs/runtime-and-build.md) defines the build pipeline, sealed packages, V8 execution, resource profiles, memory guardrails, dev loop, and inspector.
- [`docs/specs/ui-and-styling.md`](docs/specs/ui-and-styling.md) defines native elements, events, editing, selection, vector drawing, styling, Stylo fast paths, Oxlint presets, components, and headless primitives.
- [`docs/specs/shell-and-services.md`](docs/specs/shell-and-services.md) defines Wayland shell surfaces, background blur, retained-lock recovery, capabilities, grants, and `@hewel/zgui-services`.
- [`docs/specs/preview.md`](docs/specs/preview.md) defines headless preview CLI commands, exit codes, profiles, fixtures, scenarios, and visual comparison.
- [`docs/specs/release.md`](docs/specs/release.md) explains how to cut lockstep npm releases and verify local changes in external consumer repositories.
- [`crates/zgui-static-render/README.md`](crates/zgui-static-render/README.md) and [`crates/zgui-static-render/PROTOCOL.md`](crates/zgui-static-render/PROTOCOL.md) document the static layout library and v1 socket protocol.
- [`GLOSSARY.md`](GLOSSARY.md), [`CODING_STANDARDS.md`](CODING_STANDARDS.md), [`llms.txt`](llms.txt), [`vendor/README.md`](vendor/README.md), and [`CHANGELOG.md`](CHANGELOG.md) provide canonical terms, coding standards, SDK quick reference, vendor patch notes, and release history.

## License

`zgui-js` is licensed under the Apache License, Version 2.0 (see [`LICENSE`](LICENSE)). Third-party notices and upstream attributions live in [`NOTICE`](NOTICE), [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md), [`preview/fonts/PROVENANCE.md`](preview/fonts/PROVENANCE.md), and [`vendor/README.md`](vendor/README.md).
