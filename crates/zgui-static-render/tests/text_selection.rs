use std::path::Path;

use zgui_static_render::{
    Extent, FontFile, LogicalPoint, PrepareOptions, PreparedLayout, RasterOptions, RasterPixels,
    Rasterizer, Rect, ResourceConfig, ResourceSet, StaticNode, Tag, TextSelection,
};

fn point(x: f64, y: f64) -> LogicalPoint {
    LogicalPoint { x, y }
}

fn label(key: &str, text: &str) -> StaticNode {
    styled_label(key, text, &[])
}

fn styled_label(key: &str, text: &str, style: &[(&str, &str)]) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Text);
    node.text = Some(text.into());
    node.style = style
        .iter()
        .map(|&(k, v)| (k.into(), v.into()))
        .collect();
    node
}

fn container(key: &str, children: Vec<StaticNode>) -> StaticNode {
    styled_container(key, children, &[])
}

fn styled_container(key: &str, children: Vec<StaticNode>, style: &[(&str, &str)]) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Box);
    node.children = children;
    node.style = style
        .iter()
        .map(|&(k, v)| (k.into(), v.into()))
        .collect();
    node
}

fn prepare_with(
    root: StaticNode,
    extent: Extent,
    scale: f64,
    text_rule: &str,
) -> PreparedLayout {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../preview/fonts/NotoSansCJKsc-Regular.otf");
    let resources = ResourceSet::load(ResourceConfig {
        font_files: vec![FontFile {
            path,
            aliases: vec!["Fixture".into()],
        }],
        ..Default::default()
    })
    .unwrap();
    let mut options = PrepareOptions::new(extent);
    options.scale = scale;
    options.stylesheets.push(format!(
        "box, text {{ display: block; }} text {{ font: 20px/32px Fixture; color: black; {text_rule} }}"
    ));
    PreparedLayout::prepare(root, options, &resources).unwrap()
}

fn prepare(root: StaticNode, width: f64) -> PreparedLayout {
    prepare_at(root, width, 1.0)
}

fn prepare_at(root: StaticNode, width: f64, scale: f64) -> PreparedLayout {
    prepare_with(
        root,
        Extent {
            width,
            height: 240.0,
        },
        scale,
        "white-space: pre-wrap; overflow-wrap: anywhere;",
    )
}

fn prepare_clip(middle: impl IntoIterator<Item = StaticNode>) -> PreparedLayout {
    let mut children = vec![label("start", "始")];
    children.extend(middle);
    children.push(label("end", "末"));
    prepare_with(
        container("doc", children),
        Extent {
            width: 280.0,
            height: 400.0,
        },
        1.0,
        "white-space: nowrap;",
    )
}

fn block(layout: &PreparedLayout, key: &str) -> Rect {
    layout.metrics(key).expect("laid-out test block").border_box
}

fn cross_block(layout: &PreparedLayout) -> TextSelection<'_> {
    let first = block(layout, "start");
    let last = block(layout, "end");
    layout
        .select_text(
            "doc",
            point(first.x + 0.5, first.y + first.height / 2.0),
            point(last.x + 19.5, last.y + last.height / 2.0),
        )
        .unwrap()
        .expect("the two visible controls are selectable")
}

fn overlaps_block_row(rect: &Rect, block: Rect) -> bool {
    rect.y < block.y + block.height && rect.y + rect.height > block.y
}

fn assert_highlights(
    layout: &PreparedLayout,
    selection: &TextSelection<'_>,
    visible: &[&str],
    hidden: &[&str],
) {
    let rects = selection.rectangles();
    for key in visible {
        assert!(
            rects
                .iter()
                .any(|rect| overlaps_block_row(rect, block(layout, key))),
            "expected visible highlight for {key}: {rects:?}"
        );
    }
    for key in hidden {
        assert!(
            rects
                .iter()
                .all(|rect| !overlaps_block_row(rect, block(layout, key))),
            "unexpected highlight for {key}: {rects:?}"
        );
    }
}

#[test]
fn partial_cjk_selection_covers_the_rasterized_glyphs_in_both_drag_directions() {
    for scale in [1.0, 2.0] {
        assert_cjk_overlay(scale);
    }
}

fn assert_cjk_overlay(scale: f64) {
    let mut layout = prepare_at(
        container("article", vec![label("line", "收到请求")]),
        144.0,
        scale,
    );
    let raster = Rasterizer::new()
        .rasterize(&mut layout, "article", RasterOptions::default())
        .unwrap();
    assert_eq!(raster.scale, scale);
    let RasterPixels::PremultipliedRgba(pixels) = raster.pixels else {
        panic!("expected RGBA")
    };
    let start = point(40.1, 16.0);
    let end = point(79.9, 16.0);
    for (anchor, focus) in [(start, end), (end, start)] {
        let selection = layout
            .select_text("article", anchor, focus)
            .unwrap()
            .unwrap();
        assert_eq!(selection.text(), "请求");
        let rects = selection.rectangles();
        assert!(!rects.is_empty());
        let mut covered = 0;
        for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] == 0 {
                continue;
            }
            let x = ((index % raster.pixel_width as usize) as f64 + 0.5) / scale
                + raster.logical_rect.x;
            let y = ((index / raster.pixel_width as usize) as f64 + 0.5) / scale
                + raster.logical_rect.y;
            let highlighted = rects
                .iter()
                .any(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height);
            assert_eq!(highlighted, x >= 40.0, "wrong overlay at {x},{y}");
            covered += usize::from(highlighted);
        }
        assert!(
            covered > 20,
            "highlight must contain real ink, not empty geometry"
        );
    }
}

#[test]
fn wrapping_does_not_insert_text_and_each_layout_keeps_its_own_geometry() {
    let root = || container("doc", vec![label("line", "收到请求完成")]);
    let narrow = prepare(root(), 60.0);
    let wide = prepare(root(), 160.0);
    let start = point(0.1, 16.0);
    let selection = narrow
        .select_text("doc", start, point(59.9, 48.0))
        .unwrap()
        .unwrap();
    let wide_range = wide
        .select_text("doc", start, point(119.9, 16.0))
        .unwrap()
        .unwrap();
    assert_eq!(selection.text(), "收到请求完成");
    assert_eq!(wide_range.text(), selection.text());
    let rects = selection.rectangles();
    assert!(rects.iter().any(|r| r.y + r.height <= 36.0));
    assert!(rects.iter().any(|r| r.y >= 32.0));
    assert!(wide_range.rectangles().iter().all(|r| r.y < 32.0));
}

#[test]
fn drag_endpoints_do_not_split_emoji_or_combining_sequences() {
    let layout = prepare(container("doc", vec![label("line", "A👩‍🚀e\u{301}Z")]), 240.0);
    let mut prefixes = Vec::new();
    for x in 1..160 {
        if let Some(selection) = layout
            .select_text("line", point(0.1, 16.0), point(f64::from(x), 16.0))
            .unwrap()
        {
            let prefix = selection.text();
            assert!(
                ["A", "A👩‍🚀", "A👩‍🚀e\u{301}", "A👩‍🚀e\u{301}Z"].contains(&prefix.as_str()),
                "split grapheme: {prefix:?}"
            );
            if prefixes.last() != Some(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    assert_eq!(prefixes, ["A", "A👩‍🚀", "A👩‍🚀e\u{301}", "A👩‍🚀e\u{301}Z"]);
}

#[test]
fn cross_block_copy_skips_secure_hidden_and_unselectable_subtrees() {
    let mut secure = container("vault", vec![label("private", "机密")]);
    secure.secure = Some(true);
    let mut password = StaticNode::new("password", Tag::Field);
    password.attrs.insert("role".into(), "passwordInput".into());
    password.value = Some("密码".into());
    let article = container(
        "article",
        vec![
            label("from", "开始"),
            secure,
            password,
            styled_label("hidden", "秘密", &[("display", "none")]),
            styled_label("invisible", "隐形", &[("visibility", "hidden")]),
            styled_label("disabled", "忽略", &[("user-select", "none")]),
            label("to", "结束"),
        ],
    );
    let mut layout = prepare(
        container("page", vec![article, label("outside", "外部")]),
        180.0,
    );
    let mut rasterizer = Rasterizer::new();
    for target in ["article", "private", "password"] {
        assert_eq!(
            rasterizer
                .rasterize(&mut layout, target, RasterOptions::default())
                .unwrap_err()
                .code,
            "ERR_SECURE_CAPTURE_DENIED"
        );
    }
    let y = |key| {
        let b = layout.metrics(key).unwrap().border_box;
        b.y + b.height / 2.0
    };
    let a = point(0.1, y("from"));
    let b = point(39.9, y("to"));
    let selection = layout.select_text("article", b, a).unwrap().unwrap();
    assert_eq!(selection.text(), "开始\n结束");
    for r in selection.rectangles() {
        assert!(
            r.y + r.height <= y("from") + 17.0 || r.y >= y("to") - 17.0,
            "selection highlights an excluded block: {r:?}"
        );
    }
    for key in ["vault", "private", "password", "invisible", "disabled"] {
        assert!(
            layout
                .select_text(key, point(1.0, y(key)), point(30.0, y(key)))
                .unwrap()
                .is_none(),
            "{key} leaked"
        );
    }
    assert!(
        layout
            .select_text("article", point(1.0, y("outside")), a)
            .unwrap()
            .is_none()
    );
    assert!(layout.select_text("article", a, a).unwrap().is_none());
    assert!(layout.select_text("missing", a, b).is_err());
    assert!(
        layout
            .select_text("article", a, point(f64::NAN, 0.0))
            .is_err()
    );
}

#[test]
fn selecting_across_inline_labels_does_not_invent_a_block_break() {
    let layout = prepare(
        container(
            "row",
            vec![
                styled_label("one", "收到", &[("display", "inline")]),
                styled_label("two", "请求", &[("display", "inline")]),
            ],
        ),
        160.0,
    );
    let selection = layout
        .select_text("row", point(20.1, 16.0), point(59.9, 16.0))
        .unwrap()
        .unwrap();
    assert_eq!(selection.text(), "到请");
    assert!(
        layout
            .select_text("one", point(20.1, 16.0), point(59.9, 16.0))
            .unwrap()
            .is_none()
    );
}

#[test]
fn ellipsis_does_not_copy_the_cluster_at_its_cutoff() {
    let ellipsis = [("overflow", "hidden"), ("text-overflow", "ellipsis")];
    let layout = prepare_clip([
        styled_label("gone", "秘密", &[ellipsis[0], ellipsis[1], ("width", "25px")]),
        styled_label("kept", "中隐藏", &[ellipsis[0], ellipsis[1], ("width", "45px")]),
    ]);
    let selection = cross_block(&layout);
    assert_eq!(selection.text(), "始\n中\n末");
    assert_highlights(&layout, &selection, &["start", "kept", "end"], &["gone"]);
}

#[test]
fn overflow_curve_hides_corner_text_even_inside_its_bounding_box() {
    let layout = prepare_clip([styled_container(
        "rounded",
        vec![
            label("corner", "藏"),
            styled_label("center", "明", &[("margin-left", "100px")]),
        ],
        &[
            ("border-radius", "100px"),
            ("overflow", "hidden"),
            ("width", "240px"),
            ("height", "200px"),
        ],
    )]);
    let selection = cross_block(&layout);
    assert_eq!(selection.text(), "始\n明\n末");
    assert_highlights(&layout, &selection, &["start", "center", "end"], &["corner"]);
}

#[test]
fn transparent_text_is_not_copied_or_highlighted_across_blocks() {
    let layout = prepare_clip([
        styled_label("negligible", "暗", &[("opacity", "0.001")]),
        styled_container(
            "filtered",
            vec![label("filter-child", "隐")],
            &[("filter", "opacity(0)")],
        ),
        styled_label("faint", "淡", &[("opacity", "0.01")]),
    ]);
    let selection = cross_block(&layout);
    assert_eq!(selection.text(), "始\n淡\n末");
    assert_highlights(
        &layout,
        &selection,
        &["start", "faint", "end"],
        &["negligible", "filter-child"],
    );
}
