# `create-zgui-js`

Project scaffolder for `zgui-js` native desktop applications and Wayland shells.

## Usage

Create an app or a Wayland shell:

```sh
bun create zgui-js my-app
bun create zgui-js my-shell --template wayland-shell
```

Install dependencies and start the development loop:

```sh
cd my-app
bun install
bunx zgui-js doctor
bun run dev
```

On Linux `x86_64` (`glibc >= 2.39`), `bun install` pulls the prebuilt `@hewel/zgui-host-linux-x64` binary through `@hewel/zgui-cli` with no Rust toolchain required.

## Options

- `--template <desktop-app|wayland-shell>` selects the template (default `desktop-app`).
- `--name <APP_NAME>` overrides the generated package name and application ID.
- `--force` allows writing into a nonempty directory.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
