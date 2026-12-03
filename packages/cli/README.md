# `@hewel/zgui-cli`

Bun CLI (`zgui-js`) for creating, developing, building, typechecking, previewing, inspecting, and packaging `zgui-js` applications and Wayland shells.

## Install

```sh
bun add -d @hewel/zgui-cli
```

On Linux `x86_64` with GNU `glibc >= 2.39`, Bun installs `@hewel/zgui-host-linux-x64` automatically through `optionalDependencies`.

## Commands

- `zgui-js init [DIR] [--template desktop-app|wayland-shell] [--name NAME] [--force]` scaffolds a new project.
- `zgui-js dev [DIR]` watches sources, runs async `tsrs`, and live-reloads inside `zgui-host`.
- `zgui-js build [DIR] [--watch] [--bytecode] [--preflight]` builds a SHA-256 sealed package.
- `zgui-js typecheck [DIR] [--project FILE] [--include GLOB] [--types-only]` syncs `*.module.css.d.ts` files and runs `tsrs --noEmit`.
- `zgui-js preview [DIR]` runs headless Vulkan preview captures and scenario assertions.
- `zgui-js package [DIR] --out DIR [--bytecode] [--desktop-entry] [--pure-shell]` builds a runnable Linux app directory including `licenses/`.
- `zgui-js doctor [--json]` checks Bun, `zgui-host` ABI, Wayland, Vulkan, XDG portal, `tsrs`, and `oxlint`.
- `zgui-js inspect [--ui] --socket PATH` queries a `--dev-inspect` socket, toggles the element picker, or opens the Inspector window.
- `zgui-js smoke` runs the compiler and runtime smoke build check.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
