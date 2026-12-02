use std::path::Path;

use zgui_static_render::{
    Extent, FontFile, LogicalPoint, PrepareOptions, PreparedLayout, RasterOptions, RasterPixels,
    Rasterizer, ResourceConfig, ResourceSet, StaticNode, Tag,
};

fn point(x: f64, y: f64) -> LogicalPoint {
    LogicalPoint { x, y }
}

fn label(key: &str, text: &str) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Text);
    node.text = Some(text.into());
    node
}

fn container(key: &str, children: Vec<StaticNode>) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Box);
    node.children = children;
    node
}

fn prepare(root: StaticNode, width: f64) -> PreparedLayout {
    prepare_at(root, width, 1.0)
}

fn prepare_at(root: StaticNode, width: f64, scale: f64) -> PreparedLayout {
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
    let mut options = PrepareOptions::new(Extent {
        width,
        height: 240.0,
    });
    options.scale = scale;
    options.stylesheets.push("box, text { display: block; } text { font: 20px/32px Fixture; color: black; white-space: pre-wrap; overflow-wrap: anywhere; }".into());
    PreparedLayout::prepare(root, options, &resources).unwrap()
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
    let mut hidden = label("hidden", "秘密");
    hidden.style.push(("display".into(), "none".into()));
    let mut invisible = label("invisible", "隐形");
    invisible.style.push(("visibility".into(), "hidden".into()));
    let mut disabled = label("disabled", "忽略");
    disabled.style.push(("user-select".into(), "none".into()));
    let article = container(
        "article",
        vec![
            label("from", "开始"),
            secure,
            password,
            hidden,
            invisible,
            disabled,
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
    let inline = |key, value| {
        let mut node = label(key, value);
        node.style.push(("display".into(), "inline".into()));
        node
    };
    let layout = prepare(
        container("row", vec![inline("one", "收到"), inline("two", "请求")]),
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
