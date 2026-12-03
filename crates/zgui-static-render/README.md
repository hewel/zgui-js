# Static rendering from Rust

`zgui-static-render` lays out static native node trees and computes read-only text selections inside your Rust process without a socket, window, JavaScript engine, clipboard, or GPU. Create a `Rasterizer` only when you need output pixels. The standalone executable exposes the [v1 socket protocol](PROTOCOL.md), which does not expose text selection.

## Local Cargo dependency

Add a path dependency pointing at the repository checkout:

```toml
[dependencies]
zgui-static-render = { path = "../zgui-js/crates/zgui-static-render" }
```

Use a full `zgui-js` checkout because the crate depends on sibling crates and bundled fonts. In a separate Cargo workspace, copy `[patch.crates-io]` and `[patch."https://github.com/zortax/zgui"]` from [`Cargo.toml`](../../Cargo.toml) and adjust the `vendor/` paths. Cargo reads `[patch]` sections only from the consumer's workspace root. This crate is not published on crates.io.

## Display, select, and copy

Run the bundled [text selection example](examples/select_text.rs):

```sh
cargo run -p zgui-static-render --example select_text --locked --offline
```

To drive layout, selection, and rasterization from your viewer:

1. Load a `ResourceSet`. Pass your `StaticNode` tree, viewport, and stylesheets to `PreparedLayout::prepare`. Set `PrepareOptions.scale` to the display scale before preparing so selection and rasterization share the same shaped text. Call `Rasterizer::rasterize` to get owned RGBA pixels without Base64 or a subprocess.
2. On pointer down, save the selectable container key and anchor in document logical pixels. During a drag, pass that key, anchor, and current pointer to `layout.select_text`. Undo viewer pan and zoom first. For a cropped image at native pixels, compute `document_x = (local_pixel_x + image.pixel_x) / image.scale` and the same for Y.
3. Draw `selection.rectangles()` over the image in the same coordinate space. On Copy, send `selection.text()` to your clipboard.

A range belongs to one prepared layout. Discard saved pointer anchors after a reflow. Reverse drags return text in document order, and soft line wraps do not add newlines. Secure or hidden content is never copied. Empty selections return `Ok(None)`, while unknown keys and invalid coordinates return errors.

Selection reads shaped layout text, not pixels or OCR. Images, SVG labels, and editable fields are excluded. Mark confidential subtrees `secure` rather than relying on text color, overlapping drawings, or shaders.

## Read-only Markdown window

Run `bun run dev:md-preview` from the repository root to view the bundled sample, or pass a local UTF-8 Markdown path such as `bun run dev:md-preview ./README.md`. Double-click selects a paragraph, dragging selects a range, `Ctrl+C` copies, and resizing reflows the page and clears the selection.

The [Rust example](examples/md_preview/main.rs) builds one `PreparedLayout`, rasterizes adjacent RGBA strips (at most 64 strips of 8192 by 1024 physical pixels, 128 MiB total), and streams immutable raw images to [`apps/examples/md-preview`](../../apps/examples/md-preview) over a private Unix socket. Oversized documents report a limit error rather than dropping content.
