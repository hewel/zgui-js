//! What a coordinate system's subtree covers, in that coordinate system's own terms.

use zgui_geom::{Device, DevicePx, Point, Rect, transformed_bounds};

use crate::prim::PrimitiveKind;
use crate::scene::Scene;
use crate::spatial::SpatialId;

/// Everything drawn through `node` or through anything below it, in `node`'s own coordinates.
///
/// Read in `node`'s space rather than the device's, because that is the half of the answer that
/// does *not* move when the node does: the same rectangle, mapped through the matrix before the
/// write and through the matrix after it, is where the ink was and where it is. Asking twice in
/// device space would need the whole walk twice.
///
/// `None` when nothing is drawn through the subtree at all, which is a real answer and not an
/// empty one — there is no rectangle to damage.
pub fn under(scene: &Scene, node: SpatialId) -> Option<Rect<DevicePx, Device>> {
    let mut union: Option<Rect<DevicePx, Device>> = None;
    for op in scene.ops() {
        // A group marker's rectangle is its contents', which are counted through their own
        // primitives; a backdrop reads the target in the device's own coordinates and names no
        // coordinate system at all.
        if matches!(
            op.kind,
            PrimitiveKind::GroupStart
                | PrimitiveKind::GroupEnd
                | PrimitiveKind::SurfaceCaptureStart
                | PrimitiveKind::SurfaceCaptureEnd
                | PrimitiveKind::Backdrop
        ) {
            continue;
        }
        let Some(space) = scene.space_of_op(*op) else {
            continue;
        };
        let Some(into) = scene.spatial.relative(space, node) else {
            continue;
        };
        let ink = transformed_bounds(&into, scene.ink_of(*op));
        union = Some(match union {
            Some(held) => held.union(ink),
            None => ink,
        });
    }
    union
}

/// A fractional rectangle grown to the whole device pixels that can show any of it.
///
/// One pixel of slack on every side, because a shape is antialiased against the pixels its edge
/// falls in and a rectangle cut to the edge itself leaves that fringe undrawn.
pub fn whole(bounds: Rect<DevicePx, Device>) -> Rect<i32, Device> {
    if bounds.is_empty() {
        return Rect::ZERO;
    }
    // Clamp extreme finite coordinates well inside i32 so +/- 1, size subtraction, and downstream
    // guard/margin arithmetic cannot overflow in debug builds.
    const MIN_EDGE: i32 = i32::MIN / 4;
    const MAX_EDGE: i32 = i32::MAX / 4;
    let lo = |v: f32| (v.floor() as i32).clamp(MIN_EDGE, MAX_EDGE).saturating_sub(1);
    let hi = |v: f32| (v.ceil() as i32).clamp(MIN_EDGE, MAX_EDGE).saturating_add(1);
    Rect::from_corners(
        Point::new(lo(bounds.left().0), lo(bounds.top().0)),
        Point::new(hi(bounds.right().0), hi(bounds.bottom().0)),
    )
}
