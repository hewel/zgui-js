# Static rendering from Rust

Use the library to lay out a static node tree in your process. No socket, window, JS engine, or clipboard is required. Layout and text selection do not require a GPU. Create a `Rasterizer` when you need output pixels. The standalone executable still exposes the [v1 socket protocol](PROTOCOL.md); that protocol does not expose text selection.

## Local Cargo dependency

```toml
[dependencies]
zgui-static-render = { path = "../zgui-js/crates/zgui-static-render" }
```

Use the repository checkout, not just a copy of this crate: it uses shared crates and bundled fonts. In a **separate Cargo workspace**, also carry over `[patch.crates-io]` and `[patch."https://github.com/zortax/zgui"]` from the checkout's [workspace manifest](../../Cargo.toml), adjusting `vendor/` paths to that checkout. Cargo only applies patches from the consumer's workspace root. The zgui-js workspace already supplies these patches. This crate is not published on crates.io.

## Display, select, copy

The [runnable example](examples/select_text.rs) selects `请求` from `收到请求` using the bundled fonts:

```sh
cargo run -p zgui-static-render --example select_text --locked --offline
```

1. Load a `ResourceSet`. Pass your `StaticNode` tree, viewport and stylesheets to `PreparedLayout::prepare`. Set `PrepareOptions.scale` to the intended display scale before preparing: selection and rasterization then use the same shaped text. `Rasterizer::rasterize` returns owned pixels for a target node without Base64 or a subprocess.
2. On pointer down, keep the selectable container key and anchor in **document logical pixels**. During a drag, pass that same key, anchor and current pointer to `layout.select_text`. Undo the viewer's pan/zoom first. For a cropped image displayed at native pixel size, `document_x = (local_pixel_x + image.pixel_x) / image.scale`, and likewise for Y.
3. Draw `selection.rectangles()` over the existing image in the same coordinate system. On Copy, send `selection.text()` to the viewer's clipboard. Neither operation modifies the image. An exported PNG alone is still just pixels.

A range belongs to one prepared layout. Do not reuse pointer anchors after a reflow. Reverse drags return text in document order; visual wrapping alone does not add newlines. Secure or hidden content is not copied. A miss or empty selection is `Ok(None)`; unknown container keys and invalid coordinates are errors.

Selection follows laid-out text, not OCR or final pixel colors. Image pixels, SVG labels and editable field values are not document text. For confidential content mark the subtree `secure`; do not use text color, an overlapping drawing or a custom shader as a privacy boundary.

## Read-only Markdown window

From the repository root, run `bun run dev:md-preview` for the bundled document, or `bun run dev:md-preview ./README.md` for a local UTF-8 Markdown file. Double-click text to select its paragraph, or drag across paragraphs to select a range. Press Ctrl+C to copy. Use the wheel or Page Up/Down to scroll. Changing the window width reflows the document and clears the old selection.

The [Rust renderer](examples/md_preview/main.rs) parses Markdown into one prepared layout and rasterizes the complete page at the requested width and scale. The [zgui-js window](../../apps/examples/md-preview/) receives immutable raw images over a private Unix socket. Tall pages use adjacent image strips. The native scroll container moves these images without sending wheel events to Rust. Drag selection queries the same layout; its highlights are separate from the page pixels. No WebView, PNG, or network fetch is involved.

The example keeps at most 128 MiB of RGBA pixels per page (up to 64 strips, each at most 8192 × 1024 physical pixels). Larger documents show a size-limit error rather than dropping content. Scroll does not allocate new page images.
