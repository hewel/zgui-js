//! Box-model, overflow, and text-truncation queries via [`ViewHost::layout_metrics`].

mod support;

use std::cell::OnceCell;
use std::rc::Rc;

use zgui_geom::{DevicePx, Edges, Point, Rect, Size};
use zgui_view::{BuildCx, HostHandle, IntoView, NodeRef, View};

const CSS: &str = "
.root {
    display: flex;
    flex-direction: column;
    width: 400px;
    height: 300px;
    padding: 0px;
}
.card {
    display: flex;
    position: relative;
    width: 120px;
    height: 60px;
    padding: 4px 8px 12px 16px;
    border-width: 2px;
    border-style: solid;
    border-color: rgb(0, 0, 0);
    margin: 6px 10px 14px 18px;
    overflow: hidden;
}
.tall-child {
    display: block;
    width: 150px;
    height: 110px;
    flex-shrink: 0;
}
.scroller {
    display: block;
    width: 100px;
    height: 50px;
    overflow-y: scroll;
    overflow-x: hidden;
}
.scroll-content {
    display: block;
    width: 80px;
    height: 120px;
}
.ellipsis-text {
    display: block;
    width: 96px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}
.clipped-text {
    display: block;
    width: 96px;
    overflow: hidden;
    white-space: nowrap;
}
.fitting-text {
    display: block;
    width: 200px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}
.collapsed-flex {
    display: flex;
    width: 100px;
    height: 0px;
}
.hidden-node {
    display: none;
    width: 80px;
    height: 40px;
}
";

#[test]
fn layout_metrics_reports_box_model_overflow_truncation_collapse_and_display_none() {
    let host_slot: Rc<OnceCell<HostHandle>> = Rc::new(OnceCell::new());
    let host_capture = Rc::clone(&host_slot);

    let card_ref = NodeRef::new();
    let scroller_ref = NodeRef::new();
    let ellipsis_ref = NodeRef::new();
    let clipped_ref = NodeRef::new();
    let fitting_ref = NodeRef::new();
    let collapsed_ref = NodeRef::new();
    let hidden_ref = NodeRef::new();

    let mut app = support::app_with_text(CSS, move |cx: &mut BuildCx<'_>| {
        let _ = host_capture.set(cx.host_handle());
        Box::new(
            zgui_elements::column()
                .class("root")
                .child(
                    zgui_elements::column()
                        .class("card")
                        .node_ref(card_ref)
                        .child(zgui_elements::column().class("tall-child")),
                )
                .child(
                    zgui_elements::column()
                        .class("scroller")
                        .node_ref(scroller_ref)
                        .child(zgui_elements::column().class("scroll-content")),
                )
                .child(
                    zgui_elements::text()
                        .class("ellipsis-text")
                        .node_ref(ellipsis_ref)
                        .child("abcdefghijklmnop"),
                )
                .child(
                    zgui_elements::text()
                        .class("clipped-text")
                        .node_ref(clipped_ref)
                        .child("abcdefghijklmnop"),
                )
                .child(
                    zgui_elements::text()
                        .class("fitting-text")
                        .node_ref(fitting_ref)
                        .child("abcdef"),
                )
                .child(
                    zgui_elements::column()
                        .class("collapsed-flex")
                        .node_ref(collapsed_ref),
                )
                .child(
                    zgui_elements::column()
                        .class("hidden-node")
                        .node_ref(hidden_ref),
                )
                .into_view()
                .build(cx),
        )
    });
    app.settle(8);

    let host = host_slot.get().expect("host handle captured");

    // 1. Card box-model + clipped child overflow (`content_size` exceeds `content_box`).
    let card = host
        .layout_metrics(card_ref.get_untracked().expect("card node"))
        .expect("card layout metrics");
    assert_eq!(card.display, "flex");
    assert_eq!(card.position, "relative");
    assert!(card.visible);
    assert!(!card.scroll_overflow_x);
    assert!(!card.scroll_overflow_y);
    assert!(!card.text_truncated);
    assert_eq!(
        card.padding,
        Edges::new(
            DevicePx(4.0),
            DevicePx(8.0),
            DevicePx(12.0),
            DevicePx(16.0),
        )
    );
    assert_eq!(
        card.border,
        Edges::new(DevicePx(2.0), DevicePx(2.0), DevicePx(2.0), DevicePx(2.0))
    );
    assert_eq!(
        card.margin,
        Edges::new(
            DevicePx(6.0),
            DevicePx(10.0),
            DevicePx(14.0),
            DevicePx(18.0),
        )
    );
    // Default box-sizing in zgui is border-box: border_box is 120x60 at margin offset (18, 6);
    // content_box is inset by border (2) + padding (16 left, 4 top, 8 right, 12 bottom) -> 92x40.
    // Either border-box or content-box sizing must keep content_box == border_box inset by border+padding!
    assert_eq!(card.border_box.origin, Point::new(DevicePx(18.0), DevicePx(6.0)));
    assert_eq!(
        card.content_box.origin,
        Point::new(
            DevicePx(card.border_box.origin.x.0 + 18.0),
            DevicePx(card.border_box.origin.y.0 + 6.0),
        )
    );
    assert_eq!(
        card.content_box.size,
        Size::new(
            DevicePx(card.border_box.size.width.0 - 28.0),
            DevicePx(card.border_box.size.height.0 - 20.0),
        )
    );
    assert_eq!(card.content_size, Size::new(DevicePx(150.0), DevicePx(110.0)));
    assert!(card.content_size.width.0 > card.content_box.size.width.0);
    assert!(card.content_size.height.0 > card.content_box.size.height.0);

    // 2. Scrollable container overflow flags.
    let scroller = host
        .layout_metrics(scroller_ref.get_untracked().expect("scroller node"))
        .expect("scroller layout metrics");
    assert!(!scroller.scroll_overflow_x);
    assert!(scroller.scroll_overflow_y);
    assert!(scroller.content_size.height.0 >= 120.0);

    // 3. Inline text truncation (`text-overflow: ellipsis`, clipped overflow, and fitting text).
    let ellipsis = host
        .layout_metrics(ellipsis_ref.get_untracked().expect("ellipsis node"))
        .expect("ellipsis layout metrics");
    assert!(ellipsis.text_truncated, "ellipsis line must report text_truncated");

    let clipped = host
        .layout_metrics(clipped_ref.get_untracked().expect("clipped node"))
        .expect("clipped layout metrics");
    assert!(
        clipped.text_truncated,
        "clipped nowrap text exceeding width must report text_truncated"
    );
    assert_eq!(clipped.content_size.width, DevicePx(128.0));

    let fitting = host
        .layout_metrics(fitting_ref.get_untracked().expect("fitting node"))
        .expect("fitting layout metrics");
    assert!(
        !fitting.text_truncated,
        "fitting text must not report text_truncated"
    );

    // 4. Zero-size flex collapse (`visible == false` while `display == "flex"`).
    let collapsed = host
        .layout_metrics(collapsed_ref.get_untracked().expect("collapsed node"))
        .expect("collapsed layout metrics");
    assert_eq!(collapsed.display, "flex");
    assert_eq!(collapsed.border_box.size.height, DevicePx(0.0));
    assert!(!collapsed.visible);

    // 5. Styled `display: none` node reports zeroed geometry with `display == "none"`.
    let hidden = host
        .layout_metrics(hidden_ref.get_untracked().expect("hidden node"))
        .expect("hidden layout metrics");
    assert_eq!(hidden.display, "none");
    assert!(!hidden.visible);
    assert_eq!(hidden.border_box, Rect::ZERO);
    assert_eq!(hidden.content_box, Rect::ZERO);
}
