//! One turn of the loop: dispatch, deliver, park.

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use wayland_client::backend::WaylandError;
use zgui_platform::{
    AppHandler, Clock, IdlePolicy, Install, Park, Parked, PlatformError, SessionLockState,
    Surface as _, SurfaceEvent,
};
use zgui_vocab::{KeyState, PointerAction};

use crate::cx::WaylandCx;
use crate::driver::{Delivery, WaylandState};
use crate::surface::WaylandSurface;
use crate::waker::PingWaker;

/// Runs `handler` against this machine's compositor until the last surface closes, then writes
/// the latency trace when `ZGUI_LATENCY` names a file.
///
/// # Errors
///
/// Returns [`PlatformError::Backend`] when there is no compositor to connect to — which is how a
/// caller learns to fall back to a portable backend — or when the connection failed later. A
/// protocol error or a lost connection ends the loop at the dispatch that finds it.
pub fn run(handler: Box<dyn AppHandler>) -> Result<(), PlatformError> {
    let mut app = WaylandApp::new(handler)?;
    zgui_profile::latency::start_epoch();
    let finished = app.run();
    zgui_profile::latency::flush();
    finished
}

/// An application, as the loop sees it.
///
/// Generic over the handler rather than boxing it, so that a caller who owns both can read its own
/// state once the loop has finished — which is what a test asserting on how many frames ran needs.
pub struct WaylandApp<A: AppHandler> {
    /// Everything the loop holds.
    state: WaylandState,
    /// The application.
    handler: A,
    /// The loop itself.
    events: EventLoop<'static, WaylandState>,
    /// How the loop parks, and what it owes when a moment passes before it can.
    park: Park,
    /// How many turns have started.
    turns: u64,
}

impl<A: AppHandler> WaylandApp<A> {
    /// Connects to the compositor and prepares to drive `handler`.
    ///
    /// # Errors
    ///
    /// As [`run`].
    pub fn new(handler: A) -> Result<Self, PlatformError> {
        let (conn, globals, mut queue) = crate::conn::open()?;
        let events: EventLoop<'static, WaylandState> = EventLoop::try_new()
            .map_err(|error| PlatformError::Backend(format!("the event loop: {error}")))?;

        // The only thing that can interrupt a loop asleep on the compositor's socket. It carries
        // both the reasons another thread queues and the redraws a surface asks for off-thread,
        // because either has to end the same park and neither needs a channel of its own.
        let (ping, wakes) = calloop::ping::make_ping()
            .map_err(|error| PlatformError::Backend(format!("the wake pipe: {error}")))?;
        events
            .handle()
            .insert_source(wakes, |(), (), _| {})
            .map_err(|error| PlatformError::Backend(format!("the wake source: {error}")))?;

        let waker = PingWaker::new(ping);
        let mut state = WaylandState::new(
            conn.clone(),
            &globals,
            queue.handle(),
            events.handle(),
            waker,
        )?;
        // One round trip before the application starts, so that it starts with the outputs known.
        // The outputs are described only in answer to the binds above, and a shell window that
        // opens on a named output at start-up has to find that output.
        queue
            .roundtrip(&mut state)
            .map_err(|error| PlatformError::Backend(format!("the first round trip: {error}")))?;
        state.announce_outputs = true;
        // The adapter owns the read, dispatch and flush cycle for the socket. Doing it by hand is
        // how a client goes to sleep holding events it has read and not dispatched, which from
        // outside is a window that has stopped.
        WaylandSource::new(conn, queue)
            .insert(events.handle())
            .map_err(|error| PlatformError::Backend(format!("the wayland source: {error}")))?;

        Ok(Self {
            state,
            handler,
            events,
            park: Park::new(),
            turns: 0,
        })
    }

    /// The application.
    pub const fn handler(&self) -> &A {
        &self.handler
    }

    /// Mutable access to the application before or after [`Self::run`].
    pub const fn handler_mut(&mut self) -> &mut A {
        &mut self.handler
    }

    /// Returns a live lookup closure resolving any open surface's underlying `wl_surface`.
    ///
    /// Allows protocol tests to attach real `wl_shm` buffers alongside
    /// [`Surface::pre_present_frame`](zgui_platform::Surface::pre_present_frame) without a GPU
    /// swapchain.
    pub fn wl_surface_lookup(
        &self,
    ) -> impl Fn(zgui_platform::SurfaceId) -> Option<wayland_client::protocol::wl_surface::WlSurface>
           + 'static {
        let surfaces = std::rc::Rc::clone(&self.state.live.surfaces);
        move |id| {
            surfaces
                .borrow()
                .iter()
                .find(|surface| zgui_platform::Surface::id(surface.as_ref()) == id)
                .map(|surface| surface.wl_surface().clone())
        }
    }

    /// How the loop is parked, and how many deadline arrivals it has reported.
    pub const fn park(&self) -> &Park {
        &self.park
    }

    /// The connection the loop runs on.
    ///
    /// A program that speaks to the compositor beside the loop makes its own objects on it, on an
    /// event queue of its own.
    pub const fn connection(&self) -> &smithay_client_toolkit::reexports::client::Connection {
        &self.state.conn
    }

    /// How many turns have started.
    ///
    /// A loop that waits properly takes one turn per thing that happens; one that spins takes as
    /// many as the processor allows. This is what separates the two without measuring time.
    pub const fn turns(&self) -> u64 {
        self.turns
    }

    /// Drives the application until it asks to finish.
    ///
    /// # Errors
    ///
    /// As [`run`].
    pub fn run(&mut self) -> Result<(), PlatformError> {
        let result = self.run_until_exit();
        // An exit can bypass the turn's retirement point, including when requested from
        // surfaces_available, a frame, or shutting_down.
        self.state.activation_link.destroy_all();
        self.state.live.close_all();
        self.state.live.retire();
        result.and(shutdown_flush(self.state.conn.flush()))
    }

    fn run_until_exit(&mut self) -> Result<(), PlatformError> {
        {
            let cx = WaylandCx::new(&self.state);
            self.handler.surfaces_available(&cx);
        }
        while !self.state.live.exiting.get() {
            self.turn()?;
        }
        self.finish_unlock()?;
        let cx = WaylandCx::new(&self.state);
        self.handler.shutting_down(&cx);
        self.finish_unlock()
    }

    fn finish_unlock(&mut self) -> Result<(), PlatformError> {
        // Shutdown may follow an explicit unlock in the same callback. Wait for its sync before
        // dropping the connection and lock surfaces, without invoking more application callbacks.
        while self.state.session_lock_state() == SessionLockState::Unlocking {
            self.events.dispatch(None, &mut self.state).map_err(|error| self.state.explain(&error))?;
        }
        Ok(())
    }

    /// One turn: everything that happened, then everything that should be drawn, then the park.
    fn turn(&mut self) -> Result<(), PlatformError> {
        self.turns += 1;
        self.state.carry_out_activations();
        self.deliver_wakes();
        if self.state.take_lock_focus_changed() {
            self.state.refresh_lock_keyboard_focus();
            self.state.refresh_lock_ime_focus();
        }
        self.deliver_events();
        self.state.live.retire();
        if self.state.live.exiting.get() {
            return Ok(());
        }
        self.deliver_frames();
        self.deliver_sibling_closes();
        self.state.live.retire();
        if self.state.live.exiting.get() {
            return Ok(());
        }
        self.park_and_dispatch()
    }

    /// Hands over everything another thread queued since the last turn.
    fn deliver_wakes(&mut self) {
        // A drag's paths are read on a thread and announced here, because the moment they arrive
        // is the first moment the drag can be reported at all.
        self.state.drag_read_finished();
        for reason in self.state.live.waker.drain() {
            let cx = WaylandCx::new(&self.state);
            self.handler.wake(&cx, reason);
        }
    }

    fn deliver_sibling_closes(&mut self) {
        loop {
            let closed = self.state.live.take_sibling_closes();
            if closed.is_empty() {
                break;
            }
            for id in closed {
                let cx = WaylandCx::new(&self.state);
                self.handler.surface_event(&cx, id, SurfaceEvent::Destroyed);
            }
        }
    }

    /// Hands over everything the compositor said during the last dispatch.
    fn deliver_events(&mut self) {
        self.state.resolve_closings();
        // Taken as a whole rather than drained in place: delivering one may create or close a
        // surface, and both of those record events of their own.
        let events = std::mem::take(&mut self.state.out);
        self.deliver_sibling_closes();
        for (id, event, delivery) in events {
            let surface = self.state.live.surface(id);
            if !matches!(delivery, Delivery::Removed) && surface.is_none() {
                continue;
            }
            // Input lets the redraw it asks for through a callback that only keeps the chain alive,
            // and a press composes ahead of a callback owed for a buffer.
            if event.is_input()
                && let Some(surface) = surface.as_ref()
            {
                let mut shared = surface.shared();
                if is_press(&event) {
                    shared.pacer.press();
                } else {
                    shared.pacer.input();
                }
            }
            let closing = matches!(event, SurfaceEvent::Destroyed | SurfaceEvent::Closed(_));
            let drag_surface = surface.as_ref().filter(|_| {
                matches!(delivery, Delivery::DragHover(_) | Delivery::DragDrop(..))
            });
            if let Some(surface) = drag_surface {
                surface.take_drag_action();
            }
            let cx = WaylandCx::new(&self.state);
            self.handler.surface_event(&cx, id, event);
            if let Some(surface) = drag_surface {
                let reply = surface.take_drag_action();
                match delivery {
                    Delivery::DragHover(key) => self.state.drag.set_action(key, reply.unwrap_or_default()),
                    Delivery::DragDrop(offer, action) if reply == Some(action) => offer.finish(),
                    _ => {}
                }
            }
            if closing {
                self.state.destroy_surface(id);
            } else if let Some(surface) = surface {
                surface.popup_frame_committed();
            }
            self.deliver_sibling_closes();
        }
    }

    /// Gives a frame to every surface that asked for one and is allowed one.
    ///
    /// Every held frame is presented before any surface redraws. A held frame is ready, and its
    /// present is a copy and a commit, so it reaches the compositor before its deadline even when
    /// other surfaces compose whole frames in the same turn.
    ///
    /// The three steps of a redraw are one sequence: ask the compositor for the next callback,
    /// let the application draw, then close the redraw out. A redraw that *ran* ends in a commit
    /// whether or not it presented — a callback rides a commit, and a turn that ends without one
    /// ends the chain, after which the compositor never speaks about that surface again. A redraw
    /// the application declined ends in nothing: the application kept the obligation, and its own
    /// deadline must not wait behind the answer to an empty commit.
    fn deliver_frames(&mut self) {
        let now = self.state.live.clock.now();
        let surfaces = self.state.live.all();
        for surface in &surfaces {
            self.deliver_held(surface, now);
        }
        for surface in &surfaces {
            self.deliver_redraw(surface, now);
        }
    }

    fn surface_may_draw(&self, surface: &WaylandSurface) -> bool {
        if !surface.active() || !surface.parent_mapped() {
            return false;
        }
        if matches!(surface.role(), crate::surface::Role::LockContent(_))
            && self.state.session_lock_state() == SessionLockState::Unlocking
        {
            return false;
        }
        true
    }

    /// Presents the frame `surface` holds, if the compositor is ready for it.
    fn deliver_held(&mut self, surface: &Arc<WaylandSurface>, now: Instant) {
        if !self.surface_may_draw(surface) {
            return;
        }
        // The pacer is handed the visibility to *write* as well as to read: a frame callback
        // given up on is the evidence that the compositor has stopped drawing this surface,
        // and a run of them is the only occlusion signal that needs no protocol version and no
        // cooperation. So the edge it produces is taken here, before anything is drawn.
        let (present, hidden) = {
            let mut shared = surface.shared();
            if surface.take_request() {
                shared.pacer.request();
            }
            let mut visibility = shared.visibility;
            let present = shared.pacer.take_present(&mut visibility, now);
            shared.visibility = visibility;
            (present, shared.visibility_edge())
        };
        let id = surface.id();
        if let Some(event) = hidden {
            let cx = WaylandCx::new(&self.state);
            self.handler.surface_event(&cx, id, event);
        }
        if !surface.active() {
            return;
        }
        // The held frame before the next redraw, so that the frame after it is composed while
        // the compositor answers for it.
        if present {
            let began = self.state.live.clock.now();
            surface.begin_present();
            {
                let cx = WaylandCx::new(&self.state);
                self.handler
                    .surface_event(&cx, id, SurfaceEvent::PresentReady);
            }
            if surface.active() {
                surface.finish_present(began, self.state.live.clock.now());
                surface.popup_frame_committed();
            }
        }
    }

    /// Lets `surface` draw, if it asked for a frame and is allowed one.
    fn deliver_redraw(&mut self, surface: &Arc<WaylandSurface>, now: Instant) {
        if !self.surface_may_draw(surface) {
            return;
        }
        let id = surface.id();
        // A resize the application asked for reaches the runtime before the frame drawn at it.
        let unreported = surface.shared().unreported.take();
        if let Some(event) = unreported {
            let cx = WaylandCx::new(&self.state);
            self.handler.surface_event(&cx, id, event);
        }
        if !surface.active() {
            return;
        }
        let due = {
            let mut shared = surface.shared();
            let ahead = shared.compose_ahead_now(now);
            shared.pacer.compose_ahead(ahead);
            let resizing = shared.resize_owed;
            shared.pacer.answer_resize(resizing);
            let mut visibility = shared.visibility;
            let due = shared.pacer.take(&mut visibility, now);
            shared.visibility = visibility;
            if due {
                shared.redraw_taken();
            }
            due
        };
        if !due {
            return;
        }
        let began = self.state.live.clock.now();
        {
            let cx = WaylandCx::new(&self.state);
            self.handler
                .surface_event(&cx, id, SurfaceEvent::RedrawRequested);
        }
        if surface.active() {
            surface.finish_redraw(began, self.state.live.clock.now());
            surface.popup_frame_committed();
        }
    }

    /// Asks the application how to park, installs it, and waits.
    fn park_and_dispatch(&mut self) -> Result<(), PlatformError> {
        let policy = {
            let cx = WaylandCx::new(&self.state);
            let asked = self.handler.idle(&cx);
            self.watchdogs().fold(asked, IdlePolicy::merge)
        };
        if self.state.live.exiting.get() {
            return Ok(());
        }
        let now = self.state.live.clock.now();
        let install = self.park.install(policy, now);
        let answered = install.overdue().is_some();
        let parked = self.deliver_overdue(install);
        if self.state.live.exiting.get() {
            return Ok(());
        }
        // A turn that answered a moment which had already passed does not park on the answer the
        // application gave before it was told. It hands the turn back and asks again on a clock
        // that has moved; parking would settle on a decision already out of date.
        let parked = if answered { Parked::Never } else { parked };
        self.dispatch(parked)
    }

    /// Hands over a deadline that passed between the application naming it and the loop parking.
    fn deliver_overdue(&mut self, install: Install) -> Parked {
        let cx = WaylandCx::new(&self.state);
        install.park(|_| self.handler.deadline_reached(&cx))
    }

    /// Every surface's limit on how long it will wait for a frame callback.
    fn watchdogs(&self) -> impl Iterator<Item = IdlePolicy> {
        let now = self.state.live.clock.now();
        self.state
            .live
            .all()
            .into_iter()
            .filter_map(move |surface| {
                if !surface.parent_mapped() {
                    return None;
                }
                let shared = surface.shared();
                shared.pacer.deadline(shared.visibility, now)
            })
            .map(move |deadline| IdlePolicy::until(deadline, now))
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Waits as `parked` says, then reports whether the moment it waited for arrived.
    fn dispatch(&mut self, parked: Parked) -> Result<(), PlatformError> {
        let before = self.state.live.clock.now();
        let timeout = match parked {
            Parked::Until(deadline) => Some(deadline.saturating_duration_since(before)),
            Parked::Never => Some(Duration::ZERO),
            _ => None,
        };
        if timeout.is_none() {
            // A park with no deadline is the idle moment after a burst of frames. The trace is
            // written here, so a process that is killed while idle leaves a complete trace.
            zgui_profile::latency::flush();
        }
        if let Err(error) = self.events.dispatch(timeout, &mut self.state) {
            return Err(stopped(self.state.explain(&error)));
        }
        // The socket adapter passes over a protocol error found by a read or a flush, and the
        // graphics driver can find one on the same connection. Asked here, the first one stops the
        // loop before it turns on a dead socket.
        if let Some(error) = self.state.connection_failure() {
            return Err(stopped(error));
        }

        // Calloop reports that it woke, never why. The deadline edge is therefore taken from the
        // clock: a moment the loop installed and that has now arrived is reported once, and the
        // install is cleared inside `resumed` before the application is told, so a handler naming
        // a fresh moment from its own callback is not undone by the clearing.
        let reached = self
            .park
            .deadline()
            .is_some_and(|deadline| self.state.live.clock.now() >= deadline);
        if reached {
            self.park.resumed();
            let cx = WaylandCx::new(&self.state);
            self.handler.deadline_reached(&cx);
        } else {
            self.park.cancel();
        }
        Ok(())
    }
}

fn shutdown_flush(flush: Result<(), WaylandError>) -> Result<(), PlatformError> {
    match flush {
        Ok(()) => Ok(()),
        // The loop is already exiting; do not wait for socket writability or retry a signal.
        Err(WaylandError::Io(error))
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
        {
            Ok(())
        }
        Err(error) => Err(PlatformError::Backend(format!(
            "flushing Wayland shutdown requests: {error}"
        ))),
    }
}

/// Whether `event` is a button or a key going down.
const fn is_press(event: &SurfaceEvent) -> bool {
    matches!(
        event,
        SurfaceEvent::Pointer {
            action: PointerAction::Pressed,
            ..
        } | SurfaceEvent::Key {
            state: KeyState::Pressed,
            ..
        }
    )
}

/// Logs the failure that stops the loop, once, and hands it on.
fn stopped(error: PlatformError) -> PlatformError {
    tracing::error!(%error, "the connection to the compositor failed; the loop stops");
    error
}

/// The moment this turn started, for the parts that need one reading rather than several.
#[allow(dead_code)]
fn now() -> Instant {
    Instant::now()
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use wayland_client::backend::{WaylandError, protocol::ProtocolError};
    use zgui_platform::PlatformError;

    use super::shutdown_flush;

    #[test]
    fn shutdown_flush_does_not_wait_for_transient_socket_errors() {
        for kind in [ErrorKind::WouldBlock, ErrorKind::Interrupted] {
            assert_eq!(
                shutdown_flush(Err(WaylandError::Io(kind.into()))),
                Ok(()),
                "shutdown flush should tolerate {kind:?}"
            );
        }
    }

    #[test]
    fn shutdown_flush_reports_connection_and_protocol_failures() {
        for error in [
            WaylandError::Io(Error::new(ErrorKind::BrokenPipe, "connection closed")),
            WaylandError::Protocol(ProtocolError {
                code: 0,
                object_id: 1,
                object_interface: "wl_display".to_owned(),
                message: "request rejected".to_owned(),
            }),
        ] {
            let expected =
                PlatformError::Backend(format!("flushing Wayland shutdown requests: {error}"));
            assert_eq!(shutdown_flush(Err(error)), Err(expected));
        }
    }
}
