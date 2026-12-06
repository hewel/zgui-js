# Preview fixture fonts

These files are unmodified upstream font binaries redistributed under the SIL Open Font License 1.1. The adjacent license files reproduce the licenses at the pinned upstream revisions, and each font's `name` table embeds its copyright and license statement.

| Local file                  | Upstream source and revision                                                                                                                                                                               | Embedded version and copyright                                      | SHA-256                                                            |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ------------------------------------------------------------------ |
| `NotoSans-Regular.ttf`      | [notofonts/noto-fonts, `ffebf8c1ee449e544955a7e813c54f9b73848eac`](https://github.com/notofonts/noto-fonts/blob/ffebf8c1ee449e544955a7e813c54f9b73848eac/hinted/ttf/NotoSans/NotoSans-Regular.ttf)         | Version 2.008; Copyright 2015-2021 Google LLC. All Rights Reserved. | `b85c38ecea8a7cfb39c24e395a4007474fa5a4fc864f6ee33309eb4948d232d5` |
| `NotoSansCJKsc-Regular.otf` | [notofonts/noto-cjk, `f8d157532fbfaeda587e826d4cd5b21a49186f7c`](https://github.com/notofonts/noto-cjk/blob/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf) | Version 2.004; Copyright 2014-2021 Adobe (http://www.adobe.com/).   | `2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b` |

Upstream license files:

- [NotoSans-LICENSE.txt](https://github.com/notofonts/noto-fonts/blob/ffebf8c1ee449e544955a7e813c54f9b73848eac/LICENSE)
- [NotoSansCJK-LICENSE.txt](https://github.com/notofonts/noto-cjk/blob/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/LICENSE)

`fonts.json` registers these binaries under `Preview Latin` and `Preview CJK` in fallback order, and aliases `NotoSans-Regular.ttf` to the SDK fallback family names (`Geist`, `Geist Mono`, `SFMono-Regular`, `Menlo`, `ui-sans-serif`, `system-ui`, `ui-monospace`) so strict family validation passes without enumerating system fonts. Aliases do not modify the font binaries.

## Profile font manifest contract

All three shipped profiles (`../profiles/default.json`, `../profiles/functional.json`, and `../profiles/wall-static.json`) reference `fonts.json`. Paths inside the manifest resolve relative to its directory, rejecting traversal and symlink escapes. Alias entries targeting the same font file deduplicate into one shared `Arc` buffer in memory without changing `fontEvidence` or profile digests. SHA-256 hashes and nonempty UTF-8 license files are required, and failures never fall back to system fonts.

Limits: profile and font manifests each cap at 64 KiB, individual fonts at 32 MiB, combined fonts at 64 MiB, and each license file at 64 KiB. Profile digests hash compact sorted-key UTF-8 JSON for `{ "profile": resolvedProfile, "fontEvidence": fontEvidence }` with no machine-specific absolute paths.
