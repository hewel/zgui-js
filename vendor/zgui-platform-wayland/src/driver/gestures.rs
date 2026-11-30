//! Pointer gesture protocols (`zwp_pointer_gestures_v1`), currently pinch zoom.

use smithay_client_toolkit::globals::GlobalData;
use smithay_client_toolkit::reexports::client::protocol::wl_pointer::WlPointer;
use smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface;
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gesture_pinch_v1::{
    self, ZwpPointerGesturePinchV1,
};
use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gestures_v1::ZwpPointerGesturesV1;
use zgui_geom::{Css, CssPx, Point};
use zgui_platform::{SurfaceEvent, SurfaceId};
use zgui_vocab::{PinchEvent, PinchPhase};

use crate::driver::WaylandState;

/// In-flight pinch gesture anchored at the pointer position when `begin` arrived.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ActivePinch {
    surface: SurfaceId,
    position: Point<CssPx, Css>,
    scale: f32,
}

/// The active Wayland pinch gesture binding and latched gesture state.
#[derive(Debug, Default)]
pub(crate) struct PinchState {
    gesture: Option<ZwpPointerGesturePinchV1>,
    active: Option<ActivePinch>,
}

impl PinchState {
    fn begin(&mut self, surface: SurfaceId, anchor: Point<CssPx, Css>) -> PinchEvent {
        self.active = Some(ActivePinch {
            surface,
            position: anchor,
            scale: 1.0,
        });
        PinchEvent {
            phase: PinchPhase::Begin,
            position: anchor,
            scale: 1.0,
        }
    }

    fn update(&mut self, dx: f64, dy: f64, scale: f64) -> Option<(SurfaceId, PinchEvent)> {
        let active = self.active.as_mut()?;
        if dx.is_finite() {
            active.position.x = CssPx(active.position.x.0 + dx as f32);
        }
        if dy.is_finite() {
            active.position.y = CssPx(active.position.y.0 + dy as f32);
        }
        if scale.is_finite() && scale > 0.0 {
            active.scale = scale as f32;
        }
        Some((
            active.surface,
            PinchEvent {
                phase: PinchPhase::Update,
                position: active.position,
                scale: active.scale,
            },
        ))
    }

    fn end(&mut self, cancelled: bool) -> Option<(SurfaceId, PinchEvent)> {
        let active = self.active.take()?;
        Some((
            active.surface,
            PinchEvent {
                phase: if cancelled {
                    PinchPhase::Cancel
                } else {
                    PinchPhase::End
                },
                position: active.position,
                scale: active.scale,
            },
        ))
    }
}

impl WaylandState {
    /// Attaches a `zwp_pointer_gesture_pinch_v1` object to `pointer` when the compositor offers it.
    pub(crate) fn open_pinch_gesture(&mut self, pointer: &WlPointer) {
        self.close_pinch_gesture();
        let Some(manager) = &self.extras.pointer_gestures else {
            return;
        };
        self.pinch.gesture = Some(manager.get_pinch_gesture(pointer, &self.qh, ()));
    }

    /// Cancels any active pinch gesture and destroys the gesture protocol object.
    pub(crate) fn close_pinch_gesture(&mut self) {
        self.cancel_pinch();
        if let Some(gesture) = self.pinch.gesture.take() {
            gesture.destroy();
        }
    }

    /// Emits a cancellation event if a pinch gesture is currently latched.
    pub(crate) fn cancel_pinch(&mut self) {
        let Some((surface, event)) = self.pinch.end(true) else {
            return;
        };
        let timestamp = zgui_platform::Clock::timestamp(self.live.clock.as_ref());
        self.report(
            surface,
            SurfaceEvent::Pinch {
                event,
                modifiers: self.seat.held,
                timestamp,
            },
        );
    }

    fn pinch_begin(&mut self, serial: u32, surface: &WlSurface) {
        self.observed(serial);
        self.cancel_pinch();
        let Some(id) = self.identify(surface) else {
            return;
        };
        let event = self.pinch.begin(id, self.seat.at);
        let timestamp = zgui_platform::Clock::timestamp(self.live.clock.as_ref());
        self.report(
            id,
            SurfaceEvent::Pinch {
                event,
                modifiers: self.seat.held,
                timestamp,
            },
        );
    }

    fn pinch_update(&mut self, dx: f64, dy: f64, scale: f64) {
        let Some((id, event)) = self.pinch.update(dx, dy, scale) else {
            return;
        };
        let timestamp = zgui_platform::Clock::timestamp(self.live.clock.as_ref());
        self.report(
            id,
            SurfaceEvent::Pinch {
                event,
                modifiers: self.seat.held,
                timestamp,
            },
        );
    }

    fn pinch_end(&mut self, serial: u32, cancelled: i32) {
        self.observed(serial);
        let Some((id, event)) = self.pinch.end(cancelled != 0) else {
            return;
        };
        let timestamp = zgui_platform::Clock::timestamp(self.live.clock.as_ref());
        self.report(
            id,
            SurfaceEvent::Pinch {
                event,
                modifiers: self.seat.held,
                timestamp,
            },
        );
    }
}

impl Dispatch<ZwpPointerGesturesV1, GlobalData> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &ZwpPointerGesturesV1,
        _event: <ZwpPointerGesturesV1 as Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // The manager is a factory and emits no events.
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pinch: &ZwpPointerGesturePinchV1,
        event: <ZwpPointerGesturePinchV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin {
                serial, surface, ..
            } => state.pinch_begin(serial, &surface),
            zwp_pointer_gesture_pinch_v1::Event::Update {
                dx, dy, scale, ..
            } => state.pinch_update(dx, dy, scale),
            zwp_pointer_gesture_pinch_v1::Event::End {
                serial, cancelled, ..
            } => state.pinch_end(serial, cancelled),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PinchState;
    use zgui_geom::{CssPx, Point};
    use zgui_platform::SurfaceId;
    use zgui_vocab::PinchPhase;

    #[test]
    fn pinch_state_anchors_at_pointer_integrates_deltas_and_preserves_cumulative_scale() {
        let mut state = PinchState::default();
        let surface = SurfaceId::new(7);
        let begin = state.begin(surface, Point::new(CssPx(100.0), CssPx(200.0)));
        assert_eq!(begin.phase, PinchPhase::Begin);
        assert_eq!(begin.position, Point::new(CssPx(100.0), CssPx(200.0)));
        assert_eq!(begin.scale, 1.0);

        let (id1, u1) = state.update(4.5, -2.0, 1.25).expect("update active");
        assert_eq!(id1, surface);
        assert_eq!(u1.phase, PinchPhase::Update);
        assert_eq!(u1.position, Point::new(CssPx(104.5), CssPx(198.0)));
        assert_eq!(u1.scale, 1.25);

        let (id2, u2) = state.update(-1.5, 3.0, 1.5).expect("second update active");
        assert_eq!(id2, surface);
        assert_eq!(u2.position, Point::new(CssPx(103.0), CssPx(201.0)));
        assert_eq!(u2.scale, 1.5);

        let (end_id, end) = state.end(false).expect("end active");
        assert_eq!(end_id, surface);
        assert_eq!(end.phase, PinchPhase::End);
        assert_eq!(end.position, Point::new(CssPx(103.0), CssPx(201.0)));
        assert_eq!(end.scale, 1.5);
        assert!(state.update(1.0, 1.0, 2.0).is_none());
    }

    #[test]
    fn pinch_state_cancels_cleanly_on_teardown() {
        let mut state = PinchState::default();
        let surface = SurfaceId::new(9);
        state.begin(surface, Point::new(CssPx(50.0), CssPx(60.0)));
        state.update(0.0, 0.0, 0.8);
        let (id, cancel) = state.end(true).expect("cancel active");
        assert_eq!(id, surface);
        assert_eq!(cancel.phase, PinchPhase::Cancel);
        assert_eq!(cancel.scale, 0.8);
        assert!(state.end(true).is_none());
    }
}
