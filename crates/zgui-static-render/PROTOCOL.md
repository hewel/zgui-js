# Static renderer control protocol v1

Start `zgui-static-render --control-socket PATH`. The renderer connects to the caller's Unix stream listener. Pass `--raster-socket PATH [--raster-token HEX]` to listen for raw raster delivery on a separate socket. EOF on a frame boundary closes the connection.

Each frame is a 4-byte unsigned big-endian length followed by UTF-8 JSON. Maximum frame payload in either direction is 32 MiB (33,554,432 bytes). Oversized or truncated inbound frames close the connection. Complete invalid JSON requests receive an error reply when possible. Requests execute in stream order, and IDs are opaque case-sensitive strings scoped to the process incarnation.

```json
{"requestId":"1","op":"hello","protocolVersion":1}
{"requestId":"1","ok":true,"result":{"protocolVersion":1,"engineFingerprint":"...","incarnation":"...","limits":{"maxRawDimension":8192,"maxRasterBytes":67108864,"maxPreparedDocuments":128}}}
{"requestId":"2","ok":false,"error":{"code":"ERR_LAYOUT_EVICTED","message":"unknown, released or evicted layout"}}
```

All request fields sit at top level beside `requestId` and `op`. Responses echo `requestId`. Branch on `error.code`, not `error.message`.

## Operations

| `op`                 | Request fields                                                                                                                                                  | `result` fields                                                                                                                                                          |
| -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `hello`              | `protocolVersion: 1`                                                                                                                                            | `protocolVersion: 1`, `engineFingerprint`, `incarnation`, `limits: {maxRawDimension: 8192, maxRasterBytes: 67108864, maxPreparedDocuments: 128}`                         |
| `configureResources` | `fontMode: "live" \| "hermetic"`, `fontDirs?`, `fontFiles?: {path, aliases?}[]`, `allowedImagePrefixes?`                                                        | `resourceSetId`, `fontFingerprint`                                                                                                                                       |
| `listFonts`          | `resourceSetId?`                                                                                                                                                | `families: {name, family, faces: {weight, style: "normal" \| "italic" \| "oblique", stretch}[]}[]`                                                                       |
| `prepare`            | `logicalKey`, `resourceSetId?`, `viewport: Extent`, `colorScheme?: "light" \| "dark"`, `textAa?: "grayscale" \| "subpixel"`, `stylesheets?`, `root: StaticNode` | `layoutId`, `logicalKey`, `logicalWidth`, `logicalHeight`, `hasSecureNodes`, `secureKeys`, `missingAssets: {key, src, reason}[]`, `nodes: Record<string, LayoutMetrics>` |
| `hit`                | `layoutId`, `x`, `y`, `inputSeq?: u64`                                                                                                                          | `layoutId`, `inputSeq?`, `hitKey: string \| null`, `chain: string[]`                                                                                                     |
| `raster`             | `layoutId`, plus the `Raster` fields below                                                                                                                      | `RasterResult`                                                                                                                                                           |
| `previewConstraints` | `baseLayoutId`, `gestureId`, `seq: u64`, `viewport: Extent`, `rootStylePatch?: Declaration[]`, `raster?: Raster`                                                | `gestureId`, `seq`, `logicalWidth`, `logicalHeight`, `nodes`, `raster?: RasterResult`                                                                                    |
| `endPreview`         | `gestureId`                                                                                                                                                     | `gestureId`                                                                                                                                                              |
| `release`            | `layoutId`                                                                                                                                                      | `released: boolean`                                                                                                                                                      |

Helper types: `Extent = {width, height}`, `Rect = {x, y, width, height}`, `Edges = {top, right, bottom, left}`, and `Declaration = [property, value]`. Lengths use logical CSS pixels unless named `pixelWidth` or `pixelHeight`. Viewport dimensions must be finite and positive.

## Resources

Live mode loads system fonts plus `fontDirs` and `fontFiles`. Hermetic mode loads only `fontFiles`, or the bundled Noto Sans faces when none are given. Families sort lexicographically. Omitting `resourceSetId` uses the most recent configured set (initially hermetic bundled fonts). Already prepared layouts keep their bound resource sets and loaded images.

Allowed image prefixes authorize canonical local `file://` URIs pointing to regular files beneath each prefix. Remote URIs, directories, neighboring files, and symlink escapes are denied. Missing, denied, or undecodable images appear in `missingAssets`.

## Documents and metrics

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

Keys must be unique per document. The tree mounts under an unaddressable `root`. Defaults are `light`, `grayscale`, zero scroll, no focus or caret, and a frozen animation clock at zero. A secure `field` shapes a grapheme mask, and `editor` does not. Inline SVG rejects DTDs and `<image>` elements.

A styled node without a layout box reports zero geometry and its computed `display` and `position`. Unstyled descendants of hidden nodes are omitted. `hit` returns the topmost addressable owner and its root-to-leaf chain, or `null` and `[]` on a miss. Preparing more than 128 documents evicts the oldest. `previewConstraints` applies `rootStylePatch` after the root's declarations without mutating the base layout. `seq` must strictly increase per gesture, and `endPreview` is idempotent.

## Custom shaders

Pass `--shader-manifest effects.json` at startup to load trusted WGSL snippets for all documents served by that process. No shaders load by default, and control messages or CSS cannot load WGSL. Invalid manifests or shaders abort startup before connecting.

```json
[{ "name": "paper-grain", "mode": "filter", "path": "paper-grain.wgsl", "reach": 0 }]
```

Each `name` must be a unique ASCII identifier matching `-?[A-Za-z_][A-Za-z0-9_-]*`, excluding `none`, `default`, and CSS-wide keywords. `path` resolves relative to the manifest. Snippets omit pipeline entry points, bindings, and overrides.

| Mode       | CSS property                                | Entry function and result                                              |
| ---------- | ------------------------------------------- | ---------------------------------------------------------------------- |
| `paint`    | `--zgui-shader`                             | `shade(in, params)` returning premultiplied RGBA                       |
| `coverage` | `--zgui-shape`                              | `coverage(in, params)` returning coverage 0 to 1                       |
| `filter`   | `--zgui-filter` or `--zgui-backdrop-filter` | `apply(in, params, tex, sampler, region)` returning premultiplied RGBA |

Optional `Params` structs contain only scalar `f32` fields (at most 64 bytes total), read from `--<effect>-<field>` with default zero. Effect properties inherit. Set `none` on a child to opt out. For filters, `reach` declares the maximum sampling radius in CSS pixels used for cropping and secure-ink exclusion. Keep every sample offset inside `reach`.

## Rasterization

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

`crop` sits relative to the target's border box, must have positive finite dimensions, and must fit inside that box. Cropping never changes the CSS viewport or line wrapping. Device pixels cover `logicalRect` by rounding outward at `scale`. Subpixel text requires `opaque: true`.

PNG delivery returns Base64 straight-alpha RGBA8 (`premultiplied: false`). Raw delivery returns Base64 tightly packed premultiplied sRGB RGBA8 (`premultiplied: true`). Working bounds (including filter `reach`) must fit 8192 px per axis and 64 MiB RGBA, and Base64 responses must fit the 32 MiB control frame. The GPU opens lazily on the first raster request.

Rasterization refuses any target or sampled region overlapping a secure subtree (`ERR_SECURE_CAPTURE_DENIED`) without invalidating the layout or restricting `hit`.

## Raster socket

Bind `--raster-socket PATH` in a trusted directory (such as `$XDG_RUNTIME_DIR`). The renderer removes a stale socket and binds with mode `0600`. When `--raster-token HEX` is set, the peer's first frame must arrive within 1 second as `[u32 BE length][0x00][UTF-8 JSON]` (up to 4096 bytes) containing `{"op":"auth","version":1,"token":"<token>"}`. Invalid auth closes the peer. A newer authenticated peer replaces the previous one.

With `delivery: { kind: "rasterSocket", ticket, rasterKey }`, `RasterResult` echoes `ticket` and `rasterKey`, sets `premultiplied: true`, and omits Base64 fields. Match control replies to socket deliveries by `ticket` because either can arrive first.

Each raster frame is `[u32 BE length][0x04][UTF-8 JSON]` (up to 4096 bytes of JSON) with one sealed Linux `memfd` (`F_SEAL_SEAL`, `F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_WRITE`) attached to byte 0 via `SCM_RIGHTS`. The JSON carries `version: 1`, `ticket`, `rasterKey`, `width`, `height`, `stride` (`width * 4`), `format: "rgba8_srgb_premul"`, and `byteLength` (`stride * height`). If no authenticated peer is connected, the request returns `ERR_RESOURCE_DENIED`.

## Error codes

| Code                        | Condition                                                                                                     |
| --------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `ERR_PROTOCOL_VERSION`      | Unsupported `hello.protocolVersion`                                                                           |
| `ERR_INVALID_REQUEST`       | Unknown or malformed operation, duplicate node key, invalid SVG, unsupported delivery, or stale preview `seq` |
| `ERR_LAYOUT_EVICTED`        | Unknown, released, or evicted layout                                                                          |
| `ERR_NO_LAYOUT_BOX`         | Missing target key or non-positive layout box area                                                            |
| `ERR_RESOURCE_DENIED`       | Unauthorized or unavailable resource set, font, CSS resource construct, or raster socket peer                 |
| `ERR_SECURE_CAPTURE_DENIED` | Target or sampled area intersects a secure subtree                                                            |
| `ERR_LIMIT_EXCEEDED`        | Layout, raster, response, or active-preview limit exceeded                                                    |
| `ERR_GPU_UNAVAILABLE`       | No usable offscreen graphics device                                                                           |
| `ERR_DEVICE_LOST`           | Device upload, presentation, or readback failed                                                               |
