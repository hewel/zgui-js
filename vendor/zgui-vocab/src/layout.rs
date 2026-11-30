//! Layout geometry reported to callers after a frame.

use zgui_geom::{Device, DevicePx, Edges, Rect, Size};
/// Resolved box-model, content extent, scroll overflow, text truncation, and layout traits of
/// one node as of the last completed frame, in device pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutMetrics {
    /// Border box in window device coordinates.
    pub border_box: Rect<DevicePx, Device>,
    /// Content box in window device coordinates (inset by border, padding, and scrollbar gutter).
    pub content_box: Rect<DevicePx, Device>,
    /// Resolved padding widths in device pixels.
    pub padding: Edges<DevicePx>,
    /// Resolved border widths in device pixels.
    pub border: Edges<DevicePx>,
    /// Resolved margin widths in device pixels.
    pub margin: Edges<DevicePx>,
    /// Content extent in device pixels (scroll content size, or union of laid-out inline lines / children).
    pub content_size: Size<DevicePx, Device>,
    /// Whether horizontal scroll overflow exceeds the scrollport on a horizontal scroll container.
    pub scroll_overflow_x: bool,
    /// Whether vertical scroll overflow exceeds the scrollport on a vertical scroll container.
    pub scroll_overflow_y: bool,
    /// Whether inline text layout was truncated (via `text-overflow` ellipsis or clipped line overflow).
    pub text_truncated: bool,
    /// Whether `visibility` is `visible` and the border box has positive width and height.
    pub visible: bool,
    /// Lowercase CSS `display` keyword (`"flex"`, `"grid"`, `"block"`, `"inline"`, `"none"`, etc.).
    pub display: &'static str,
    /// Lowercase CSS `position` keyword (`"static"`, `"relative"`, `"absolute"`, `"fixed"`, `"sticky"`).
    pub position: &'static str,
}
