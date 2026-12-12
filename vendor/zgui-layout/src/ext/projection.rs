//! Presentation geometry applied after layout, without changing the layout result.

use zgui_css::ComputedStyle;
use zgui_dom::side::BoxKey;
use zgui_geom::{Corners, Device, DevicePx, Matrix4, Point, Rect, Size, Vec2};
use zgui_scene::{ClipId, ContentHash, CornerShape};

use crate::fragment::{Fragment, FragmentKind, clip};
use crate::tree::store::LayoutStore;

/// One box's presented geometry and pointer visibility.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Frame {
    /// Horizontal translation in the parent space, in device pixels.
    pub dx: f32,
    /// Vertical translation in the parent space, in device pixels.
    pub dy: f32,
    /// Presented nonnegative border-box width and height in device pixels. Clips content in place.
    pub size: Option<(f32, f32)>,
    /// Presented outer radii in device pixels. Without an override, resolve them from CSS.
    pub radii: Option<Corners<Vec2<DevicePx>>>,
    /// This box and its content take no pointer hits while the content is faded out.
    pub suppress_hit: bool,
    /// This live shared root breaks inherited fade suppression, not its own or CSS suppression.
    pub live_shared: bool,
}

impl Frame {
    /// Apply the layout delta *after* the author's transform, before the ancestor's matrix.
    pub(crate) fn place(self, author: Option<Matrix4>) -> Option<Matrix4> {
        if (self.dx, self.dy) == (0.0, 0.0) {
            return author;
        }
        let translation = Matrix4::translation(self.dx, self.dy, 0.0);
        Some(author.map_or(translation, |author| author.then(&translation)))
    }

    pub(crate) fn border_radii(
        self,
        style: &ComputedStyle,
        border: Rect<DevicePx, Device>,
        scale: f32,
    ) -> Corners<Vec2<DevicePx>> {
        self.radii.map_or_else(
            || clip::radii(style, border, scale),
            |radii| radii.fit_within(border.size),
        )
    }
}

/// Hash the presented shell, including rounded pixels even if the named clip does not change.
pub(crate) fn shell_hash(
    radii: Corners<Vec2<DevicePx>>,
    shape: CornerShape,
    content_size: Option<Size<DevicePx, Device>>,
) -> u64 {
    let mut hash = ContentHash::new().f32(shape.get()).f32s(&[
        radii.top_left.x.0,
        radii.top_left.y.0,
        radii.top_right.x.0,
        radii.top_right.y.0,
        radii.bottom_right.x.0,
        radii.bottom_right.y.0,
        radii.bottom_left.x.0,
        radii.bottom_left.y.0,
    ]);
    if let Some(size) = content_size {
        hash = hash.f32(size.width.0).f32(size.height.0);
    }
    hash.finish()
}

/// Sparse state; boxes with no active projection need no extra fragment storage.
#[derive(Debug)]
pub(crate) struct Projection {
    frame: Frame,
    clip: Option<ClipId>,
}

impl LayoutStore {
    /// Changes presentation only. The caller must mark the owner's fragment, paint and hit work.
    pub fn set_projection(&mut self, key: BoxKey, frame: Option<Frame>) {
        if let Some(frame) = frame {
            if self.state(key).is_some() {
                self.projections
                    .entry(key)
                    .and_modify(|entry| {
                        entry.frame = frame;
                        if frame.size.is_none() {
                            entry.clip = None;
                        }
                    })
                    .or_insert(Projection { frame, clip: None });
            }
        } else {
            self.projections.remove(&key);
        }
    }

    /// The frame currently supplied for `key`, if it participates in presentation projection.
    pub fn projection(&self, key: BoxKey) -> Option<Frame> {
        self.projections.get(&key).map(|entry| entry.frame)
    }

    /// The border box from current layout, relative to its layout parent, before snapping.
    ///
    /// This is available before fragment composition and excludes scroll, sticky and transform
    /// offsets as well as the box's active presentation projection.
    pub fn projection_target(&self, key: BoxKey) -> Option<Rect<DevicePx, Device>> {
        let layout = self.state(key)?.unrounded;
        Some(Rect::new(
            Point::new(DevicePx(layout.location.x), DevicePx(layout.location.y)),
            Size::new(DevicePx(layout.size.width), DevicePx(layout.size.height)),
        ))
    }

    /// Outer radii for a composed fragment, accounting for any presented corner override.
    pub fn fragment_radii(
        &self,
        fragment: &Fragment,
        style: &ComputedStyle,
        scale: f32,
    ) -> Corners<Vec2<DevicePx>> {
        if !self.projections.is_empty()
            && is_shell(fragment.kind)
            && let Some(frame) = self.projection(fragment.box_)
        {
            return frame.border_radii(style, fragment.border_box, scale);
        }
        clip::radii(style, fragment.border_box, scale)
    }

    /// The local content rectangle at target size, not the animated shell's inner rectangle.
    pub fn fragment_content_box(&self, fragment: &Fragment) -> Rect<DevicePx, Device> {
        if !self.projections.is_empty()
            && is_shell(fragment.kind)
            && self
                .projection(fragment.box_)
                .is_some_and(|frame| frame.size.is_some())
            && let Some(state) = self.state(fragment.box_)
        {
            let mut target = fragment.border_box;
            target.size = Size::new(
                DevicePx(state.snapped.size.width),
                DevicePx(state.snapped.size.height),
            );
            return crate::fragment::build::content_box_of(
                target.inset(fragment.border),
                fragment.padding,
                fragment.scrollbar,
            );
        }
        fragment.content_box()
    }

    /// The clip for content drawn by the box itself, separate from its outer decorations.
    pub fn fragment_content_clip(&self, fragment: &Fragment) -> ClipId {
        if !self.projections.is_empty()
            && is_shell(fragment.kind)
            && let Some(clip) = self
                .projections
                .get(&fragment.box_)
                .and_then(|entry| entry.clip)
        {
            return clip;
        }
        fragment.clip
    }

    pub(crate) fn set_projection_clip(&mut self, key: BoxKey, clip: ClipId) {
        if let Some(entry) = self.projections.get_mut(&key) {
            entry.clip = Some(clip);
        }
    }
}

fn is_shell(kind: FragmentKind) -> bool {
    matches!(
        kind,
        FragmentKind::Box
            | FragmentKind::Custom
            | FragmentKind::Vector
            | FragmentKind::Replaced { .. }
    )
}
