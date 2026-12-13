# `@hewel/zgui-host-linux-x64`

Prebuilt Linux `x86_64` GNU glibc binaries for `zgui-host` and `zgui-static-render`. `@hewel/zgui-cli` installs this package automatically through `optionalDependencies`.

Call `resolveHostBinary()` or `resolveStaticRenderBinary()` to locate either executable. The static renderer implements the [v1 control protocol](https://github.com/hewel/zgui-js/blob/main/crates/zgui-static-render/PROTOCOL.md).

## Runtime baseline

- **Target:** Linux `x86_64` with GNU `glibc` (`"libc": ["glibc"]`). Musl distributions are excluded.
- **Build baseline:** `ubuntu-24.04` (`glibc >= 2.39`).
- **System libraries:** requires Wayland, Vulkan, Fontconfig, FreeType, and `libxkbcommon` runtime libraries, or Mesa `llvmpipe` for headless preview.

## Stage locally

Build both binaries in release mode and stage them before packing:

```sh
cargo build --release -p zgui-static-render -p zgui-host
bun tools/stage-host-package.ts --platform linux-x64 --binary target/release/zgui-host
```

## License and notices

Apache-2.0 with file-scoped MPL-2.0 (`vendor/zgui-style/src/driver/recalc.rs`) and MIT-licensed Ibex. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
