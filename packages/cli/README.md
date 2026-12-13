# `@hewel/zgui-cli`

Bun CLI (`zgui-js`) for creating, developing, building, typechecking, previewing, inspecting, and packaging `zgui-js` applications and Wayland shells.

## Install

```sh
bun add -d @hewel/zgui-cli
```

On Linux `x86_64` with GNU `glibc >= 2.39`, Bun installs `@hewel/zgui-host-linux-x64` automatically through `optionalDependencies`.

## Commands

- `zgui-js init [DIR] [--template desktop-app|wayland-shell] [--name NAME] [--force]` scaffolds a new project.
- `zgui-js dev [DIR] [--dev-inspect PATH] [--strict-typecheck] [--pure-shell] [--headless] [--scale N] [--max-js-heap-bytes N] [--max-js-stack-bytes N]` watches sources, runs async `tsrs`, and live-reloads inside `zgui-host`.
- `zgui-js build [DIR] [--watch] [--bytecode] [--preflight]` builds a SHA-256 sealed package. Pass `--bytecode` to emit Ibex `.ibc` containers instead of ES modules.
- `zgui-js typecheck [DIR] [--project FILE] [--include GLOB] [--types-only]` syncs `*.module.css.d.ts` files and runs `tsrs --noEmit`.
- `zgui-js preview [DIR] [--watch] [--profile F] [--fixture F] [--scenario F] [--out DIR] [--max-js-heap-used-bytes N] [--max-js-heap-post-dispose-bytes N]` runs headless Vulkan preview captures and scenario assertions.
- `zgui-js package [DIR] --out DIR [--bytecode | --source] [--desktop-entry] [--pure-shell] [--headless]` builds a runnable Linux app directory with `.ibc` modules and `licenses/` by default. Pass `--source` to ship ES modules instead.
- `zgui-js doctor [--json]` checks Bun, `zgui-host` ABI, Wayland, Vulkan, XDG portal, `tsrs`, and `oxlint`.
- `zgui-js inspect [--ui] --socket PATH [--op snapshot|tree|profile|memory | pick] [--surface NAME] [--root NODE|--root-test-id ID] [--test-id ID] [--role ROLE] [--kind KIND] [--max-depth N] [--offset N] [--limit N] [--compact]` queries a `--dev-inspect` socket, toggles the element picker, or opens the Inspector window.
- `zgui-js smoke` runs the compiler and runtime smoke build check.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
