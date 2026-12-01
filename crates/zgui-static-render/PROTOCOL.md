# Static renderer control protocol v1

Launch `zgui-static-render --control-socket PATH`. The renderer **connects** to the daemon's Unix stream listener. It can also listen for raster delivery on a separate socket with `--raster-socket PATH [--raster-token HEX]`. EOF at a control frame boundary ends the connection.

Each message is a four-byte unsigned big-endian length followed by that many bytes of UTF-8 JSON. The maximum payload in either direction is 32 MiB (33,554,432 bytes). An oversized or truncated inbound frame closes the connection. An invalid complete JSON request receives an error when possible. Requests run in stream order. IDs are opaque, case-sensitive strings scoped to the process incarnation.

```json
{"requestId":"1","op":"hello","protocolVersion":1}
{"requestId":"1","ok":true,"result":{"protocolVersion":1,"engineFingerprint":"…","incarnation":"…","limits":{"maxRawDimension":8192,"maxRasterBytes":67108864,"maxPreparedDocuments":128}}}
{"requestId":"2","ok":false,"error":{"code":"ERR_LAYOUT_EVICTED","message":"unknown, released or evicted layout"}}
```

All request fields are top-level beside `requestId` and `op`. Below, `?` means optional; `null` is accepted where indicated. Responses always carry the original `requestId` for valid envelopes. Error text is diagnostic; branch on `error.code`.

## Operations

| `op`                 | Request fields                                                                                                                                                                            | `result` fields                                                                                                                                                                                                                                     |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `hello`              | `protocolVersion: 1`                                                                                                                                                                      | `protocolVersion: 1`, `engineFingerprint: string`, `incarnation: string`, `limits: {maxRawDimension: 8192, maxRasterBytes: 67108864, maxPreparedDocuments: 128}`                                                                                    |
| `configureResources` | `fontMode: "live" \| "hermetic"`, `fontDirs?: string[]`, `fontFiles?: {path: string, aliases?: string[]}[]`, `allowedImagePrefixes?: string[]`                                            | `resourceSetId: string`, `fontFingerprint: string`                                                                                                                                                                                                  |
| `listFonts`          | `resourceSetId?: string`                                                                                                                                                                  | `families: {name: string, family: string, faces: {weight: number, style: "normal" \| "italic" \| "oblique", stretch: number}[]}[]`                                                                                                                  |
| `prepare`            | `logicalKey: string`, `resourceSetId?: string`, `viewport: Extent`, `colorScheme?: "light" \| "dark"`, `textAa?: "grayscale" \| "subpixel"`, `stylesheets?: string[]`, `root: StaticNode` | `layoutId: string`, `logicalKey: string`, `logicalWidth: number`, `logicalHeight: number`, `hasSecureNodes: boolean`, `secureKeys: string[]`, `missingAssets: {key: string, src: string, reason: string}[]`, `nodes: Record<string, LayoutMetrics>` |
| `hit`                | `layoutId: string`, `x: number`, `y: number`, `inputSeq?: u64`                                                                                                                            | `layoutId: string`, `inputSeq?: u64`, `hitKey: string \| null`, `chain: string[]`                                                                                                                                                                   |
| `raster`             | `layoutId: string`, plus the `Raster` fields below                                                                                                                                        | `RasterResult`                                                                                                                                                                                                                                      |
| `previewConstraints` | `baseLayoutId: string`, `gestureId: string`, `seq: u64`, `viewport: Extent`, `rootStylePatch?: Declaration[]`, `raster?: Raster`                                                          | `gestureId: string`, `seq: u64`, `logicalWidth: number`, `logicalHeight: number`, `nodes: Record<string, LayoutMetrics>`, `raster?: RasterResult`                                                                                                   |
| `endPreview`         | `gestureId: string`                                                                                                                                                                       | `gestureId: string`                                                                                                                                                                                                                                 |
| `release`            | `layoutId: string`                                                                                                                                                                        | `released: boolean`                                                                                                                                                                                                                                 |

`Extent = {width: number, height: number}`, `Rect = {x: number, y: number, width: number, height: number}`, `Edges = {top: number, right: number, bottom: number, left: number}`, and `Declaration = [property: string, value: string]`. Coordinates and lengths are logical CSS pixels unless named `pixelWidth`/`pixelHeight`. Viewport dimensions must be finite and positive.

### Resources

Live mode uses system fonts plus `fontDirs` and `fontFiles`. Hermetic mode uses only the explicitly named `fontFiles` or, when none are supplied, the bundled Noto Sans faces. Explicit file aliases resolve under the given names. Font families are ordered lexicographically; `name` is the v1 field, and `family` and `faces` match `listFontFamilies` in the host. Omitted `resourceSetId` selects the last configured set, initially hermetic with bundled fonts. Already prepared documents retain their sets and loaded image content. A prefix grants reads of canonical local `file://` URIs to regular files beneath it, not neighboring files, remote resources, directories, symlink escapes, or unrestricted file URLs. Missing, denied, and undecodable images are returned in `missingAssets`.

### Documents and metrics

```ts
type StaticNode = {
  key: string;
  tag:
    | "box"
    | "row"
    | "column"
    | "scroll"
    | "stack"
    | "text"
    | "image"
    | "vector"
    | "field"
    | "editor";
  attrs?: Record<string, string>;
  classes?: string[];
  style?: Declaration[];
  text?: string | null;
  src?: string | null;
  svg?: string | null;
  d?: string | null;
  viewBox?: string | null;
  value?: string | null;
  placeholder?: string | null;
  readOnly?: boolean | null;
  secure?: boolean | null;
  children?: StaticNode[];
};

type LayoutMetrics = {
  borderBox: Rect;
  contentBox: Rect;
  padding: Edges;
  border: Edges;
  margin: Edges;
  contentSize: Extent;
  scrollOverflowX: boolean;
  scrollOverflowY: boolean;
  textTruncated: boolean;
  visible: boolean;
  display: string;
  position: string;
};
```

Keys must be unique in one document. The provided tree is mounted under an unaddressable `root` element. CSS author sheets and inline declaration contributions apply in order. Defaults are light and grayscale; the layout has zero scroll, no focus/caret/selection and a frozen animation clock at zero. A `field` marked secure shapes a grapheme mask, but an `editor` does not. Placeholders are attributes/semantics, never text children; CSS such as `field:empty::before { content: attr(placeholder) }` can paint them. Vector markup must be SVG XML without DTDs or image elements.

A styled node without a box (e.g. `display: none`) reports zero box geometry and its computed display/position. Unstyled descendants of hidden nodes are omitted. Hit testing resolves the topmost eligible addressable owner and emits its addressable chain in root-to-leaf order; misses return `null` and `[]`. Releasing a layout removes it immediately, and preparing more than 128 documents evicts the oldest. `previewConstraints` applies `rootStylePatch` after the root's original declarations, without changing the base layout. For one live gesture `seq` must strictly advance against the same base. `endPreview` is idempotent and removes the gesture state. A nested raster reports the base `layoutId`; the preview result has no independently addressable layout.

### Custom shaders (trusted startup configuration)

Start `zgui-static-render --control-socket PATH --shader-manifest effects.json`
to make named WGSL effects available to all documents served by that process.
No shader is loaded by default. Control messages and CSS cannot load shader
files or submit WGSL. Trust the manifest and its sources; restart to change them.
Invalid sources or declarations fail startup before the renderer connects.

```json
[{ "name": "paper-grain", "mode": "filter", "path": "paper-grain.wgsl", "reach": 0 }]
```

Each `name` must be a unique, case-sensitive ASCII identifier matching
`-?[A-Za-z_][A-Za-z0-9_-]*`, excluding `none`, `default` and CSS-wide keywords.
`path` must be relative to the manifest. Each file is a WGSL snippet without
its own pipeline entry points, bindings or overrides. The framework supplies
`ShaderInput` and an empty parameter block if the snippet omits `Params`.
The entry function depends on `mode`:

| Mode       | CSS property                               | Function and result                                            |
| ---------- | ------------------------------------------ | -------------------------------------------------------------- |
| `paint`    | `--zgui-shader`                            | `shade(in, params)` → premultiplied RGBA                       |
| `coverage` | `--zgui-shape`                             | `coverage(in, params)` → coverage 0–1                          |
| `filter`   | `--zgui-filter` / `--zgui-backdrop-filter` | `apply(in, params, tex, sampler, region)` → premultiplied RGBA |

For example, `paper-grain.wgsl` darkens paper without changing the alpha of its hand-drawn outline:

```wgsl
struct Params { strength: f32 }

fn apply(in: ShaderInput, p: Params, tex: texture_2d<f32>, s: sampler, region: FilterSource) -> vec4<f32> {
    let paper = source_at(tex, s, region, in.local);
    let cell = floor(in.local / in.scale);
    let grain = fract(sin(dot(cell, vec2<f32>(12.9898, 78.233))) * 43758.5453);
    return vec4<f32>(paper.rgb * (1.0 - grain * clamp(p.strength, 0.0, 1.0)), paper.a);
}
```

```css
.paper {
  --zgui-filter: paper-grain;
  --paper-grain-strength: 0.08;
}
```

Set the property on a separate paper layer to leave text untouched. Effect
properties inherit; use `none` on a child to opt out. If declared, `Params`
contains only scalar `f32` fields and occupies at most 64 bytes. Fields take
their values from `--<effect>-<field>` and default to zero.
Effects unavailable on the device, or names with no matching mode, do not
apply. Static time and pointer inputs are zero; `in.scale` is the raster scale.

For filters, `reach` is the **maximum** sampling distance in CSS pixels in
any direction (default zero). Use `source_at` and keep all sample offsets
within this distance for **every** value that CSS can supply. `reach` informs
cropping and secure capture; it is a declaration by the trusted shader
author, not a sandbox for arbitrary WGSL.

### Raster

```ts
type Delivery =
  | { kind: "pngBytes" }
  | { kind: "rawRgbaBase64" }
  | { kind: "rasterSocket"; ticket: string; rasterKey: string };

type Raster = {
  targetKey: string;
  scale: number;
  crop?: Rect | null;
  opaque: boolean;
  delivery: Delivery;
};

type RasterResult = {
  layoutId: string;
  rasterKey?: string;
  ticket?: string;
  pixelWidth: u32;
  pixelHeight: u32;
  logicalRect: Rect;
  scale: number;
  premultiplied: boolean;
  pngBase64?: string;
  rawRgbaBase64?: string;
};
```

The crop is relative to the top-left of the target's prepared border box, and must be finite, positive, and contained in that box. Omitted or `null` captures the whole target. `logicalRect` reports the requested region in document coordinates; device pixels cover it by rounding outward at the requested positive scale. Cropping does not alter the CSS viewport or rewrap text at the crop width. The isolated surface clears to transparent or opaque black. Subpixel text is only possible on opaque targets.

PNG delivery returns standard Base64 of an RGBA8 straight-alpha PNG with `premultiplied: false`. Raw delivery returns standard Base64 of tightly packed top-to-bottom premultiplied sRGB RGBA8, with `premultiplied: true`. The working rectangle, including any pixels sampled by an effect, must fit 8192 per axis and 64 MiB of RGBA. Base64 and the response envelope must also fit the 32 MiB control frame. The GPU is opened lazily; layout, hit testing, and font enumeration do not need one.

Capture is refused before emitting pixels if the target is a secure node, ancestor, or descendant, or if sampled content overlaps a secure subtree. This includes nodes with password semantics. The denial does not invalidate the prepared layout or restrict `hit`.

### Raster socket

Use a socket path in a directory trusted by the renderer (for example under
`$XDG_RUNTIME_DIR`). The renderer removes a stale socket at that path and binds
with mode `0600`. If `--raster-token HEX` is set, the peer's first frame must
be length-framed text: `[u32 BE length][0x00][UTF-8 JSON]`, where length
includes the kind and the JSON is `{"op":"auth","version":1,"token":"<token>"}`.
The auth JSON is limited to 4096 bytes and must arrive within one second of
accept. There is no auth reply. Invalid or incomplete auth closes that peer.
Without a token, the socket's filesystem permissions govern admission.
The most recently authenticated peer replaces any previous one.

Select `delivery: {kind: "rasterSocket", ticket, rasterKey}` on `raster` or
the nested `raster` in `previewConstraints`. The returned `RasterResult`
echoes `ticket` and `rasterKey`, sets `premultiplied: true`, and omits both
Base64 fields. Match results to raster frames by ticket; the control reply
and socket callback can be observed in either order.

Raster frames are `[u32 BE length][0x04][UTF-8 JSON]`. Length includes the
kind and up to 4096 bytes of JSON:

```json
{
  "version": 1,
  "ticket": "t1",
  "rasterKey": "stage/artboard",
  "width": 2,
  "height": 1,
  "stride": 8,
  "format": "rgba8_srgb_premul",
  "byteLength": 8
}
```

One Linux `memfd` accompanies byte zero of the length prefix via `SCM_RIGHTS`.
The descriptor holds `byteLength = stride × height` bytes from offset zero,
with `stride = width × 4`, no row padding, and `F_SEAL_SEAL`, `F_SEAL_SHRINK`,
`F_SEAL_GROW`, and `F_SEAL_WRITE` applied. A `zgui-host` client needs an
authorized socket path, `framing: "length"`, `acceptRawImages: true`, and
`onRawImage` to receive the image handle. Use `send()` for auth.

Without an authenticated peer, or if the frame cannot be sent, the request
returns `ERR_RESOURCE_DENIED` with `"no authenticated raster socket client connected"`.
The control connection and prepared layout remain usable.

## Errors

| Code                        | Condition                                                                                                                                                                      |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `ERR_PROTOCOL_VERSION`      | Unsupported `hello.protocolVersion`.                                                                                                                                           |
| `ERR_INVALID_REQUEST`       | Unknown/malformed operation, invalid fields or declarations, duplicate node key, invalid SVG drawing, unsupported delivery, or stale preview sequence.                         |
| `ERR_LAYOUT_EVICTED`        | Layout unknown, released, or evicted.                                                                                                                                          |
| `ERR_NO_LAYOUT_BOX`         | Target key is missing or its layout box has no positive area.                                                                                                                  |
| `ERR_RESOURCE_DENIED`       | A resource set, font registration, CSS resource construct, or raster socket delivery is unavailable or unauthorized. Individual missing image entries do not fail preparation. |
| `ERR_SECURE_CAPTURE_DENIED` | Target or sampled content might expose a secure subtree.                                                                                                                       |
| `ERR_LIMIT_EXCEEDED`        | Layout, raster, response, or active-preview limits exceeded.                                                                                                                   |
| `ERR_GPU_UNAVAILABLE`       | No usable offscreen graphics device.                                                                                                                                           |
| `ERR_DEVICE_LOST`           | A presentation, device upload, or presented readback failed; no raster is delivered.                                                                                           |
