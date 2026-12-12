//! Measures completed layout and fragment geometry for native consumers.

use zgui_dom::side::BoxKey;
use zgui_dom::{Document, NodeKey};
use zgui_geom::{Device, DevicePx, Edges, Point, Rect, Size};
use zgui_scene::Placements;
use zgui_vocab::LayoutMetrics;

use crate::fragment::transform::placed;
use crate::{FormattingContext, LayoutStore};

/// Returns the box's placed window rectangle, including the zero-size anchor of a raw text run.
///
/// A run that is laid out only as part of a paragraph has no fragment of its own. Its anchor
/// belongs to the enclosing inline formatting context, not to a line or a glyph.
pub fn window_box(
    layout: &LayoutStore,
    box_key: BoxKey,
    placements: &Placements,
) -> Option<Rect<DevicePx, Device>> {
    let mut node = layout.get(box_key)?;
    if !node.is_unformatted_text_run() {
        return placed::window_box(layout, box_key, placements);
    }

    let mut context = box_key;
    while node.is_nested_inline() {
        context = node.parent?;
        node = layout.get(context)?;
    }
    let fragment = layout.fragment(*layout.fragments_of_box(context).first()?)?;
    let anchor = Rect::new(fragment.content_box().origin, Size::default());
    Some(placed::onto_device(anchor, fragment.transform, placements))
}

/// Computes the device-pixel box model for an attached, styled node.
///
/// Callers supply the placements of the same frame as `layout`.
pub fn for_node(
    document: &Document,
    layout: &LayoutStore,
    placements: &Placements,
    key: NodeKey,
    scale: f32,
) -> Option<LayoutMetrics> {
    let index = document.store().index_of(key)?;
    let Some(&box_key) = layout.boxes_of(key).first() else {
        layout.root()?;
        let style = document.node(index).primary_style()?;
        return Some(LayoutMetrics {
            border_box: Rect::default(),
            content_box: Rect::default(),
            padding: Edges::default(),
            border: Edges::default(),
            margin: style_margins_device(&style, scale),
            content_size: Size::default(),
            scroll_overflow_x: false,
            scroll_overflow_y: false,
            text_truncated: false,
            visible: false,
            display: css_display_keyword(style.get_box().display),
            position: css_position_keyword(style.get_box().position),
        });
    };

    let node = layout.get(box_key)?;
    let style = &node.style;
    let resolved = layout.layout_of(box_key);
    let border_box = window_box(layout, box_key, placements).or_else(|| {
        // An unformatted run's synthetic layout is not a placement.
        resolved
            .filter(|_| !node.is_unformatted_text_run())
            .map(|res| res.border_box())
    })?;
    let (padding, border, margin, scrollbar, local_border_size) = if let Some(res) = resolved {
        (
            res.padding,
            res.border,
            res.margin,
            res.scrollbar_size,
            res.border_box().size,
        )
    } else {
        let (pad, brd, size) = layout
            .fragments_of_box(box_key)
            .first()
            .and_then(|key| layout.fragment(*key))
            .map_or(
                (Edges::default(), Edges::default(), border_box.size),
                |frag| (frag.padding, frag.border, frag.border_box.size),
            );
        (
            pad,
            brd,
            style_margins_device(style, scale),
            Size::default(),
            size,
        )
    };
    let inset_size = |size: Size<DevicePx, Device>| {
        Size::new(
            DevicePx(
                (size.width.0
                    - border.left.0
                    - border.right.0
                    - padding.left.0
                    - padding.right.0
                    - scrollbar.width.0)
                    .max(0.0),
            ),
            DevicePx(
                (size.height.0
                    - border.top.0
                    - border.bottom.0
                    - padding.top.0
                    - padding.bottom.0
                    - scrollbar.height.0)
                    .max(0.0),
            ),
        )
    };
    let content_box = Rect::new(
        Point::new(
            DevicePx(border_box.origin.x.0 + border.left.0 + padding.left.0),
            DevicePx(border_box.origin.y.0 + border.top.0 + padding.top.0),
        ),
        inset_size(border_box.size),
    );
    // Transforms affect the reported box, not the space where the lines and child boxes live.
    let local_content_size = inset_size(local_border_size);
    let region = crate::scroll_region::region_of(layout, box_key);
    let content_size = if let Some(region) = region {
        region.content
    } else {
        let (width, height) = box_content_union_extent(layout, box_key, 0);
        let base = resolved.map_or(local_content_size, |res| res.content_size);
        Size::new(
            DevicePx(base.width.0.max(local_content_size.width.0).max(width)),
            DevicePx(base.height.0.max(local_content_size.height.0).max(height)),
        )
    };
    let epsilon = crate::scroll_region::bar::EPSILON;
    Some(LayoutMetrics {
        border_box,
        content_box,
        padding,
        border,
        margin,
        content_size,
        scroll_overflow_x: region.is_some_and(|r| {
            r.scrolls_x && r.content.width.0 > r.scrollport.size.width.0 + epsilon
        }),
        scroll_overflow_y: region.is_some_and(|r| {
            r.scrolls_y && r.content.height.0 > r.scrollport.size.height.0 + epsilon
        }),
        text_truncated: box_text_truncated(layout, box_key, local_content_size, scale),
        visible: style.get_inherited_box().visibility
            == zgui_css::values::size::VisibilityValue::Visible
            && border_box.size.width.0 > 0.0
            && border_box.size.height.0 > 0.0,
        display: document.node(index).primary_style().map_or_else(
            || css_display_keyword(style.get_box().display),
            |authored| css_display_keyword(authored.get_box().display),
        ),
        position: css_position_keyword(style.get_box().position),
    })
}
fn css_display_keyword(display: zgui_css::values::size::DisplayValue) -> &'static str {
    use zgui_css::values::size::{DisplayInside, DisplayOutside};
    match display.inside() {
        DisplayInside::None => "none",
        DisplayInside::Contents => "contents",
        DisplayInside::Flex => {
            if display.outside() == DisplayOutside::Inline {
                "inline-flex"
            } else {
                "flex"
            }
        }
        DisplayInside::Grid => {
            if display.outside() == DisplayOutside::Inline {
                "inline-grid"
            } else {
                "grid"
            }
        }
        DisplayInside::Flow => match display.outside() {
            DisplayOutside::None => "none",
            DisplayOutside::TableCaption => "table-caption",
            DisplayOutside::Inline => {
                if display.is_list_item() {
                    "inline list-item"
                } else {
                    "inline"
                }
            }
            DisplayOutside::Block | DisplayOutside::InternalTable => {
                if display.is_list_item() {
                    "list-item"
                } else {
                    "block"
                }
            }
        },
        DisplayInside::FlowRoot => {
            if display.outside() == DisplayOutside::Inline {
                "inline-block"
            } else {
                "flow-root"
            }
        }
        DisplayInside::Table => {
            if display.outside() == DisplayOutside::Inline {
                "inline-table"
            } else {
                "table"
            }
        }
        DisplayInside::TableRowGroup => "table-row-group",
        DisplayInside::TableHeaderGroup => "table-header-group",
        DisplayInside::TableFooterGroup => "table-footer-group",
        DisplayInside::TableRow => "table-row",
        DisplayInside::TableCell => "table-cell",
        DisplayInside::TableColumnGroup => "table-column-group",
        DisplayInside::TableColumn => "table-column",
    }
}

fn css_position_keyword(position: zgui_css::values::size::PositionValue) -> &'static str {
    use zgui_css::values::size::PositionValue;
    match position {
        PositionValue::Static => "static",
        PositionValue::Relative => "relative",
        PositionValue::Sticky => "sticky",
        PositionValue::Absolute => "absolute",
        PositionValue::Fixed => "fixed",
    }
}

fn style_margins_device(style: &zgui_css::ComputedStyle, scale: f32) -> Edges<DevicePx> {
    let px = |value: &zgui_css::values::size::MarginValue| -> DevicePx {
        match value {
            zgui_css::values::size::MarginValue::LengthPercentage(inner)
            | zgui_css::values::size::MarginValue::AnchorContainingCalcFunction(inner) => inner
                .to_length()
                .map_or(DevicePx(0.0), |len| DevicePx(len.px() * scale)),
            _ => DevicePx(0.0),
        }
    };
    let margin = style.get_margin();
    Edges {
        top: px(&margin.margin_top),
        right: px(&margin.margin_right),
        bottom: px(&margin.margin_bottom),
        left: px(&margin.margin_left),
    }
}

fn inline_lines_extent(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
) -> Option<(f32, f32)> {
    let inline = layout.inline_resolution(box_key)?;
    let mut max_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    for line in inline.lines.iter() {
        max_w = max_w.max(line.offset + line.width);
        max_h = max_h.max(line.top + line.height());
    }
    Some((max_w, max_h))
}

fn box_content_union_extent(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
    depth: usize,
) -> (f32, f32) {
    let mut max_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    if let Some((iw, ih)) = inline_lines_extent(layout, box_key) {
        max_w = max_w.max(iw);
        max_h = max_h.max(ih);
    }
    if depth >= 64 {
        return (max_w, max_h);
    }
    let Some(node) = layout.get(box_key) else {
        return (max_w, max_h);
    };
    let (inset_left, inset_top) = layout.layout_of(box_key).map_or((0.0, 0.0), |res| {
        (
            res.border.left.0 + res.padding.left.0,
            res.border.top.0 + res.padding.top.0,
        )
    });
    for &child_key in &node.children {
        let Some(child_node) = layout.get(child_key) else {
            continue;
        };
        if let Some(child_resolved) = layout.layout_of(child_key) {
            let rel_x = child_resolved.origin.x.0 - inset_left;
            let rel_y = child_resolved.origin.y.0 - inset_top;
            max_w = max_w.max(rel_x + child_resolved.size.width.0);
            max_h = max_h.max(rel_y + child_resolved.size.height.0);
            let child_box = child_node.style.get_box();
            let clips_x = child_box.overflow_x != zgui_css::values::size::OverflowValue::Visible;
            let clips_y = child_box.overflow_y != zgui_css::values::size::OverflowValue::Visible;
            if !clips_x || !clips_y {
                let (sub_w, sub_h) = box_content_union_extent(layout, child_key, depth + 1);
                let child_content_x =
                    rel_x + child_resolved.border.left.0 + child_resolved.padding.left.0;
                let child_content_y =
                    rel_y + child_resolved.border.top.0 + child_resolved.padding.top.0;
                if !clips_x {
                    max_w = max_w.max(child_content_x + sub_w);
                }
                if !clips_y {
                    max_h = max_h.max(child_content_y + sub_h);
                }
            }
        } else if let Some((iw, ih)) = inline_lines_extent(layout, child_key) {
            max_w = max_w.max(iw);
            max_h = max_h.max(ih);
        }
    }
    (max_w, max_h)
}

fn ifc_truncated_against(
    layout: &LayoutStore,
    ifc_key: zgui_dom::side::BoxKey,
    clip_style: &zgui_css::ComputedStyle,
    available: Size<DevicePx, Device>,
    offset_x: f32,
    offset_y: f32,
    scale: f32,
) -> bool {
    let Some(inline) = layout.inline_resolution(ifc_key) else {
        return false;
    };
    if inline.lines.iter().any(|line| line.ellipsis.is_some()) {
        return true;
    }
    let tolerance = 0.5 * scale.max(0.0);
    let box_style = clip_style.get_box();
    let clips_x = matches!(
        box_style.overflow_x,
        zgui_css::values::size::OverflowValue::Hidden | zgui_css::values::size::OverflowValue::Clip
    );
    let clips_y = matches!(
        box_style.overflow_y,
        zgui_css::values::size::OverflowValue::Hidden | zgui_css::values::size::OverflowValue::Clip
    );
    if clips_x
        && inline.lines.iter().any(|line| {
            (offset_x + line.offset + line.width) > available.width.0 + tolerance
                || (offset_x + line.offset) < -tolerance
        })
    {
        return true;
    }
    if clips_y
        && inline
            .lines
            .iter()
            .any(|line| (offset_y + line.top + line.height()) > available.height.0 + tolerance)
    {
        return true;
    }
    false
}

fn box_text_truncated(
    layout: &LayoutStore,
    box_key: zgui_dom::side::BoxKey,
    content_size: Size<DevicePx, Device>,
    scale: f32,
) -> bool {
    let Some(node) = layout.get(box_key) else {
        return false;
    };
    if ifc_truncated_against(layout, box_key, &node.style, content_size, 0.0, 0.0, scale) {
        return true;
    }
    let (inset_left, inset_top) = layout.layout_of(box_key).map_or((0.0, 0.0), |res| {
        (
            res.border.left.0 + res.padding.left.0,
            res.border.top.0 + res.padding.top.0,
        )
    });
    for &child_key in &node.children {
        let Some(child_node) = layout.get(child_key) else {
            continue;
        };
        let (rel_x, rel_y) = layout.layout_of(child_key).map_or((0.0, 0.0), |child_res| {
            (
                child_res.origin.x.0 + child_res.border.left.0 + child_res.padding.left.0
                    - inset_left,
                child_res.origin.y.0 + child_res.border.top.0 + child_res.padding.top.0 - inset_top,
            )
        });
        if child_node.source.is_none()
            || (child_node.style.get_box().overflow_x
                == zgui_css::values::size::OverflowValue::Visible
                && child_node.style.get_box().overflow_y
                    == zgui_css::values::size::OverflowValue::Visible)
        {
            if ifc_truncated_against(
                layout,
                child_key,
                &node.style,
                content_size,
                rel_x,
                rel_y,
                scale,
            ) {
                return true;
            }
        }
    }
    if node.fc == FormattingContext::Inline {
        let mut cursor = node.parent;
        while let Some(parent_key) = cursor {
            let Some(parent_node) = layout.get(parent_key) else {
                break;
            };
            if parent_node.fc != FormattingContext::Inline {
                let clip_key = if parent_node.source.is_none() {
                    parent_node.parent.unwrap_or(parent_key)
                } else {
                    parent_key
                };
                if let (Some(clip_node), Some(clip_res)) =
                    (layout.get(clip_key), layout.layout_of(clip_key))
                {
                    if ifc_truncated_against(
                        layout,
                        parent_key,
                        &clip_node.style,
                        clip_res.content_box().size,
                        0.0,
                        0.0,
                        scale,
                    ) {
                        return true;
                    }
                }
                break;
            }
            cursor = parent_node.parent;
        }
    }
    false
}

/// The longest edge any of `node`'s fragments asks the picture to have, in whole device pixels.
///
/// The box's `object-fit` is part of the question: `fill`, `contain` and `scale-down` show no
/// more texels than the box has pixels, `cover` shows the whole scaled picture's worth even
/// though the box crops it, and `none` shows source texels one-to-one, so its demand is the
/// source itself at the device's scale.
///
/// Before the source's natural size is known (`native == None`), `cover` and `none` return `0`
/// rather than guessing `width.max(height)`: their true demand can exceed the box's long edge,
/// so waiting for the header probe avoids decoding and painting an undersized speculative variant
/// only to decode a larger class on the next frame.
pub fn image_demand(
    layout: &LayoutStore,
    node: NodeKey,
    native: Option<Size<u32, Device>>,
    scale: f32,
) -> u32 {
    use zgui_css::values::size::ObjectFitValue;
    let native_long = |native: Size<u32, Device>| native.width.max(native.height).max(1) as f32;
    let mut long = 0.0f32;
    for box_ in layout.boxes_of(node) {
        if layout.node(*box_).style.get_inherited_box().visibility
            != zgui_css::values::size::VisibilityValue::Visible
        {
            continue;
        }
        for fragment in layout.fragments_of_box(*box_) {
            let Some(fragment) = layout.fragment(*fragment) else {
                continue;
            };
            let size = fragment.content_box().size;
            let (width, height) = (size.width.0, size.height.0);
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let fit = layout.node(*box_).style.get_position().object_fit;
            let demanded = match (fit, native) {
                (ObjectFitValue::Contain, Some(native))
                    if native.width > 0 && native.height > 0 =>
                {
                    let factor = (width / native.width as f32).min(height / native.height as f32);
                    native_long(native) * factor
                }
                (ObjectFitValue::Cover, Some(native)) if native.width > 0 && native.height > 0 => {
                    // The box's device pixels over the source's own, so the factor carries the
                    // display scale with it; the crop shows the scaled picture's long edge.
                    let factor = (width / native.width as f32).max(height / native.height as f32);
                    native_long(native) * factor
                }
                (ObjectFitValue::ScaleDown, Some(native))
                    if native.width > 0 && native.height > 0 =>
                {
                    let natural_w = native.width as f32 * scale;
                    let natural_h = native.height as f32 * scale;
                    let factor = (width / natural_w).min(height / natural_h).min(1.0);
                    native_long(native) * scale * factor
                }
                (ObjectFitValue::None, Some(native)) => native_long(native) * scale,
                (ObjectFitValue::Cover | ObjectFitValue::None, None) => continue,
                _ => width.max(height),
            };
            long = long.max(demanded);
        }
    }
    if long > 0.0 {
        ((long - 1e-4).max(0.0).ceil() as u32).max(1)
    } else {
        0
    }
}
