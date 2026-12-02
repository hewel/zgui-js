//! Select two characters in document coordinates without a window, GPU, or clipboard.
use zgui_static_render::{
    Extent, Fault, LogicalPoint, PrepareOptions, PreparedLayout, ResourceConfig, ResourceSet,
    StaticNode, Tag,
};

fn main() -> Result<(), Fault> {
    let resources = ResourceSet::load(ResourceConfig::default())?;
    let mut label = StaticNode::new("status", Tag::Text);
    label.text = Some("收到请求".into());
    let mut options = PrepareOptions::new(Extent {
        width: 200.0,
        height: 48.0,
    });
    options
        .stylesheets
        .push("text { display: block; font: 20px/32px 'Noto Sans CJK SC'; }".into());
    let layout = PreparedLayout::prepare(label, options, &resources)?;

    // A viewer maps its pointer positions back to the displayed layout, undoing pan and zoom.
    let anchor = LogicalPoint { x: 40.1, y: 16.0 };
    let focus = LogicalPoint { x: 79.9, y: 16.0 };
    if let Some(selected) = layout.select_text("status", anchor, focus)? {
        println!("highlight: {:?}", selected.rectangles());
        println!("copy: {}", selected.text());
    }
    Ok(())
}
