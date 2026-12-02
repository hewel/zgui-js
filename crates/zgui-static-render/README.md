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
