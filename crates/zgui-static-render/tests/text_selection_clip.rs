use std::path::Path;

use zgui_static_render::{
    Extent, FontFile, LogicalPoint, PrepareOptions, PreparedLayout, Rect, ResourceConfig,
    ResourceSet, StaticNode, Tag, TextSelection,
};

fn label(key: &str, text: &str, style: &[(&str, &str)]) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Text);
    node.text = Some(text.into());
    node.style = style
        .iter()
        .map(|&(key, value)| (key.into(), value.into()))
        .collect();
    node
}

fn container(key: &str, children: Vec<StaticNode>, style: &[(&str, &str)]) -> StaticNode {
    let mut node = StaticNode::new(key, Tag::Box);
    node.children = children;
    node.style = style
        .iter()
        .map(|&(key, value)| (key.into(), value.into()))
        .collect();
    node
}

fn prepare(middle: impl IntoIterator<Item = StaticNode>) -> PreparedLayout {
    let mut children = vec![label("start", "始", &[])];
    children.extend(middle);
    children.push(label("end", "末", &[]));
    let resources = ResourceSet::load(ResourceConfig {
        font_files: vec![FontFile {
            path: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../preview/fonts/NotoSansCJKsc-Regular.otf"),
            aliases: vec!["Fixture".into()],
        }],
        ..ResourceConfig::default()
    })
    .unwrap();
    let mut options = PrepareOptions::new(Extent {
        width: 280.0,
        height: 400.0,
    });
    options.stylesheets.push(
        "box, text { display: block; } text { font: 20px/32px Fixture; color: black; white-space: nowrap; }".into(),
    );
    PreparedLayout::prepare(container("doc", children, &[]), options, &resources).unwrap()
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
            LogicalPoint {
                x: first.x + 0.5,
                y: first.y + first.height / 2.0,
            },
            LogicalPoint {
                x: last.x + 19.5,
                y: last.y + last.height / 2.0,
            },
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
fn ellipsis_does_not_copy_the_cluster_at_its_cutoff() {
    let ellipsis = [("overflow", "hidden"), ("text-overflow", "ellipsis")];
    let layout = prepare([
        label(
            "gone",
            "秘密",
            &[ellipsis[0], ellipsis[1], ("width", "25px")],
        ),
        label(
            "kept",
            "中隐藏",
            &[ellipsis[0], ellipsis[1], ("width", "45px")],
        ),
    ]);
    let selection = cross_block(&layout);
    assert_eq!(selection.text(), "始\n中\n末");
    assert_highlights(&layout, &selection, &["start", "kept", "end"], &["gone"]);
}

#[test]
fn overflow_curve_hides_corner_text_even_inside_its_bounding_box() {
    let layout = prepare([container(
        "rounded",
        vec![
            label("corner", "藏", &[]),
            label("center", "明", &[("margin-left", "100px")]),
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
    assert_highlights(
        &layout,
        &selection,
        &["start", "center", "end"],
        &["corner"],
    );
}

#[test]
fn transparent_text_is_not_copied_or_highlighted_across_blocks() {
    let layout = prepare([
        label("negligible", "暗", &[("opacity", "0.001")]),
        container(
            "filtered",
            vec![label("filter-child", "隐", &[])],
            &[("filter", "opacity(0)")],
        ),
        label("faint", "淡", &[("opacity", "0.01")]),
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
