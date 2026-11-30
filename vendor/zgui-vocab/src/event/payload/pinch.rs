//! Pinch gestures produced by a touchpad or pointer gesture device.

use zgui_geom::{Css, CssPx, Point};

/// Where a pinch gesture sits in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PinchPhase {
    /// The pinch gesture has begun.
    Begin,
    /// The pinch gesture updated its scale or centroid.
    Update,
    /// The pinch gesture completed normally.
    End,
    /// The pinch gesture was cancelled by the compositor or device.
    Cancel,
}

/// What a pinch gesture event carries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinchEvent {
    /// Where this event sits in the gesture lifecycle.
    pub phase: PinchPhase,
    /// Where the gesture centroid is, in CSS pixels from the window's top-left corner.
    pub position: Point<CssPx, Css>,
    /// Cumulative scale factor relative to the gesture's [`PinchPhase::Begin`] event (`1.0` at begin).
    pub scale: f32,
}

#[cfg(test)]
mod tests {
    use super::{PinchEvent, PinchPhase};
    use zgui_geom::{CssPx, Point};

    #[test]
    fn pinch_event_preserves_phase_position_and_cumulative_scale() {
        let event = PinchEvent {
            phase: PinchPhase::Update,
            position: Point::new(CssPx(120.0), CssPx(84.5)),
            scale: 1.45,
        };
        assert_eq!(event.phase, PinchPhase::Update);
        assert_eq!(event.position, Point::new(CssPx(120.0), CssPx(84.5)));
        assert_eq!(event.scale, 1.45);
    }
}
