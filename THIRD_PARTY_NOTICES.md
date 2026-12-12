# Third-Party Notices

`zgui-js` is licensed under the **Apache License, Version 2.0** (see [`LICENSE`](LICENSE)).
This document summarizes third-party and upstream components included in `zgui-js` npm packages,
prebuilt `zgui-host` binaries, and packaged desktop applications.

## 1. Upstream `zgui` (`zortax/zgui`)

- **Source:** https://github.com/zortax/zgui (pinned revision `e5ee44fb3c2bdeaf78364330ff24e8ed62677a18`)
- **License:** Apache License, Version 2.0
- **Scope:** Vendored native crates under `vendor/` (linked into `zgui-host`) and adapted UI
  stylesheet/theme/icon resources under `@hewel/zgui` (`packages/ui/upstream/{LICENSE,NOTICE,ORIGIN}`).
- **Additional attributions:** See [`NOTICE`](NOTICE) for derived portions from GPUI (Apache-2.0),
  Windows Terminal (MIT), Linux kernel UAPI headers (MIT and GPL-2.0 WITH Linux-syscall-note), and
  `hyprland-protocols` (BSD-3-Clause).

## 2. Mozilla Public License 2.0 (`MPL-2.0`) — File-Scoped Source Notice

- **Component:** `vendor/zgui-style/src/driver/recalc.rs` (derived from Servo's `stylo` style
  engine, https://github.com/servo/stylo)
- **License:** Mozilla Public License, Version 2.0 (https://mozilla.org/MPL/2.0/)
- **Scope:** Applies solely to `vendor/zgui-style/src/driver/recalc.rs`, which is compiled into
  `zgui-host` binaries distributed in `@hewel/zgui-host-*` and packaged applications.
- **Source Code Availability (MPL-2.0 Section 3.2):** Complete corresponding source code for this
  file, including all `zgui-js` modifications, is available in the `zgui-js` repository at
  https://github.com/hewel/zgui-js (path `vendor/zgui-style/src/driver/recalc.rs`) and upstream at
  https://github.com/zortax/zgui (`crates/zgui-style/src/driver/recalc.rs`).

## 3. Preview Fixture Fonts (`SIL OFL 1.1`)

Unmodified Noto font binaries bundled in `@hewel/zgui-build` (`sdk/preview/fonts/`) for
deterministic headless preview rendering are redistributed under the **SIL Open Font License 1.1**:

- `NotoSans-Regular.ttf` — Copyright 2015–2021 Google LLC (`preview/fonts/NotoSans-LICENSE.txt`)
- `NotoSansCJKsc-Regular.otf` — Copyright 2014–2021 Adobe (`preview/fonts/NotoSansCJK-LICENSE.txt`)

See `preview/fonts/PROVENANCE.md` for exact upstream revisions and SHA-256 digests.

## 4. Vendored Layout and Text Shaping Forks (`Apache-2.0 OR MIT`)

- **`vendor/cephal` (`cephal 0.2.0`):** Dual-licensed under **MIT OR Apache-2.0** (`vendor/cephal/{LICENSE,LICENSE-APACHE,LICENSE-MIT}`). Includes incremental overflow contribution pruning (`LayoutOutput::same_contribution`).
- **`vendor/parley` (`parley 0.11.1`):** Copyright the Parley Authors (https://github.com/linebender/parley), dual-licensed under **Apache-2.0 OR MIT** (`vendor/parley/{LICENSE,LICENSE-APACHE,LICENSE-MIT}`), incorporating `bough` table-shaping and line-breaking fast-path grafts under **Apache-2.0 OR MIT**.

## 5. Ibex JavaScript engine (`MIT`)

The Ibex crates linked into `zgui-host` are vendored from https://github.com/expo/ibex
at revision `268e3c896c5f43aaaef7de769fb6caf51cadbe67`. The upstream license follows.

```text
MIT License

Copyright (c) 2026 650 Industries, Inc. (Expo)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
