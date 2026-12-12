//! A thing that can be drawn into and interacted with.

mod attributes;
mod chrome;
mod drag;
mod event;
mod gpu;
mod icon;
mod id;
mod region;
mod role;
mod serial;
mod subpixel;
mod text_input;
mod timing;
mod watchdog;

pub use crate::surface::attributes::{SurfaceAttributes, TitleButtons};
pub use crate::surface::chrome::{
    CursorStyle, DecorationSource, Decorations, FullscreenMode, ResizeEdge, WindowLevel,
};
pub use crate::surface::drag::{DragAction, DragActions, DragEvent, OutboundDragPayload};
pub use crate::surface::event::{CloseReason, SurfaceEvent};
pub use crate::surface::gpu::GpuSurface;
pub use crate::surface::icon::{BadIcon, WindowIcon};
pub use crate::surface::id::SurfaceId;
pub use crate::surface::region::{BlurRegion, BlurShape, InputRect, InputRegion};
pub use crate::surface::role::{
    Anchor, Constrain, ExclusiveZone, KeyboardInteractivity, Layer, LayerPatch, LayerPlacement,
    PopupPlacement, SurfaceRole,
};
pub use crate::surface::serial::{
    ActivationToken, ActivationTokenSerial, ActivationTokenSerials, InputGrant, InputSerial,
    PendingActivationToken,
};
pub use crate::surface::subpixel::SubpixelLayout;
pub use crate::surface::text_input::{TextInput, TextInputPurpose};
pub use crate::surface::timing::{ComposeAhead, PresentPacing, PresentationTiming};
pub use crate::surface::watchdog::Watchdog;

use accesskit::TreeUpdate;
use zgui_geom::{Css, CssPx, Device, DevicePx, Point, Rect, Size};

use crate::error::{PlatformError, Unsupported};
use crate::theme::ColorScheme;

/// A thing that can be drawn into and interacted with.
///
/// It is called a surface rather than a window because not every implementation has a window: a
/// test backend draws into memory, and a backend targeting a document draws into a region of one.
/// Everything above this trait is written in terms of "the thing being drawn into", and that is
/// what makes those two possible at all.
///
/// A surface is shared and thread-safe, because the one operation that must work from anywhere is
/// [`Surface::request_redraw`]: background work finishing on another thread is one of the four
/// things that can ask for a frame, and requiring it to hop threads first would put a scheduling
/// delay in front of every one of them.
///
/// # Sizes come in two spaces and they are not interchangeable
///
/// [`Surface::size`] is in physical pixels, because that is what a swap chain is allocated in and
/// a rounding error there is a visibly stretched frame. The sizes a *caller* asks for are in CSS
/// pixels, because that is the space a layout is written in. [`Surface::scale_factor`] is the
/// bridge, and it is the surface's own — never the monitor's, which can differ.
pub trait Surface: Send + Sync + 'static {
    /// Which surface this is.
    fn id(&self) -> SurfaceId;

    /// How large the drawable area is, in physical pixels.
    fn size(&self) -> Size<DevicePx, Device>;

    /// How many physical pixels there are to a CSS pixel on this surface.
    fn scale_factor(&self) -> f64;

    /// How the colour stripes of the display under this surface are arranged.
    ///
    /// Read once a frame. A backend asks for a redraw when the answer changes.
    fn subpixel_layout(&self) -> SubpixelLayout {
        SubpixelLayout::Unknown
    }

    /// How many frames per second this surface is presented at, in thousandths.
    ///
    /// Absent when the platform does not say, in which case a deadline should be computed against
    /// the documented fallback rather than against an assumed rate.
    fn refresh_rate_millihertz(&self) -> Option<u32> {
        None
    }

    /// Who waits for the display on this surface.
    ///
    /// The default hands the wait to the graphics API, which is right wherever the platform has no
    /// timing of its own to pace against. A backend that answers [`PresentPacing::Platform`] is
    /// promising two things: that it paces frames itself, and that presentation on this surface
    /// must therefore be configured never to block the thread that asks for it.
    fn present_pacing(&self) -> PresentPacing {
        PresentPacing::Display
    }

    /// Whether a frame may be presented in a buffer larger than the frame.
    ///
    /// A backend that answers `true` shows only the top-left part of each buffer, at the extent of
    /// the frame it presents. The renderer can then keep its swap chain at a coarser extent and
    /// rebuild it less often while the window is resized. Rebuilding a swap chain waits for the
    /// graphics device to go idle, so a drag that rebuilds it on every frame pays that wait on
    /// every frame.
    fn crops_buffers(&self) -> bool {
        false
    }

    /// When this surface's frames reach the screen, as far as the platform knows.
    ///
    /// Absent means the platform reports no timing at all, and a caller falls back to
    /// [`Surface::refresh_rate_millihertz`]. It is read once a frame, so it answers with a snapshot
    /// rather than a borrow of whatever the backend keeps.
    fn presentation_timing(&self) -> Option<PresentationTiming> {
        None
    }

    /// Whether the platform sends [`SurfaceEvent::Presented`] for this surface.
    ///
    /// Without it, a caller counts the first frame handed to the surface as shown.
    fn reports_presentation(&self) -> bool {
        false
    }

    /// Asks for a different content size, and reports the size actually taken.
    ///
    /// A platform may refuse, in which case the answer is the size that was kept.
    fn request_size(&self, size: Size<CssPx, Css>) -> Option<Size<DevicePx, Device>>;

    /// Sets the smallest content size the user may drag to.
    fn set_min_size(&self, size: Option<Size<CssPx, Css>>);

    /// Sets the largest content size the user may drag to.
    fn set_max_size(&self, size: Option<Size<CssPx, Css>>);

    /// Asks for this surface to be drawn.
    ///
    /// Safe from any thread, and coalescing: a hundred requests before the next frame produce one
    /// frame. That coalescing is what lets everything that might need a redraw simply ask,
    /// without any of them having to know about the others.
    fn request_redraw(&self);

    /// Tells the platform a frame is about to be presented.
    ///
    /// Called between finishing the drawing and presenting it. On a compositor that uses it this
    /// is what keeps frame pacing honest; where it means nothing it costs nothing.
    fn pre_present_notify(&self);

    /// Whether a frame that has just been composed may be presented now.
    ///
    /// Asked by the renderer after the frame's work is submitted and before it is handed to the
    /// surface. `false` means the platform is not ready for another buffer: the renderer keeps the
    /// composed frame, and the platform delivers [`SurfaceEvent::PresentReady`] when it is ready.
    /// The default is always ready.
    fn present_now(&self) -> bool {
        true
    }

    /// Tells the platform the frame of `size` at `scale` is about to be presented.
    ///
    /// The same moment as [`Surface::pre_present_notify`], with the extent the buffer was drawn
    /// at. A platform that declares buffer metadata with each commit reads it from here, because
    /// the surface can already be at a newer extent than the frame. The default ignores the
    /// extent.
    fn pre_present_frame(&self, size: Size<i32, Device>, scale: f64) {
        let _ = (size, scale);
        self.pre_present_notify();
    }

    /// Tells the platform the redraw just delivered was refused without running.
    ///
    /// Called inside the delivery of a redraw, before the platform closes it out. The contract:
    /// treat the turn as if no redraw ran — commit nothing, owe the compositor nothing — because
    /// the application keeps the obligation and asks for the frame itself when its own deadline
    /// arrives. A refused redraw that still cost a compositor round trip would put that deadline
    /// behind the answer to an empty commit.
    ///
    /// Distinct from a redraw that ran and presented nothing: that one keeps whatever bookkeeping
    /// the platform's pacing needs, because only the platform knows what a skipped frame owes.
    fn redraw_declined(&self) {}

    /// Sets the window title.
    fn set_title(&self, title: &str);

    /// Shows or hides the surface.
    ///
    /// A surface is created hidden and is shown by this, once its first frame is ready. Showing an
    /// unpainted surface is what produces a flash of empty window at launch.
    fn set_visible(&self, visible: bool);

    /// Asks the platform for a frame.
    ///
    /// macOS settles whether a frame carries a title bar when the surface is created, so
    /// [`Decorations::NoTitleBar`] reaches a live surface there as [`Decorations::Full`].
    fn set_decorations(&self, decorations: Decorations);

    /// Allows or forbids the user resizing the surface.
    fn set_resizable(&self, resizable: bool);

    /// Maximises or restores the surface.
    fn set_maximized(&self, maximized: bool);

    /// Minimises or restores the surface.
    fn set_minimized(&self, minimized: bool);

    /// Puts the surface full screen, or takes it out again.
    fn set_fullscreen(&self, mode: Option<FullscreenMode>);

    /// Asks for the surface to be placed at `position`, measured from the desktop's origin.
    ///
    /// The defaults from here down are the cross-platform contract, not laziness: a desktop that
    /// will not let a window place itself, stack itself or carry its own icon answers by doing
    /// nothing, so an application asks once and runs everywhere instead of branching per platform.
    fn set_position(&self, position: Point<CssPx, Css>) {
        let _ = position;
    }

    /// Where the surface is, measured from the desktop's origin.
    ///
    /// Absent where the desktop does not say, which is every Wayland compositor: a window there is
    /// not told where it has been placed.
    fn position(&self) -> Option<Point<CssPx, Css>> {
        None
    }

    /// Whether the surface is maximised.
    fn is_maximized(&self) -> bool {
        false
    }

    /// Whether the surface is minimised, where the platform says.
    fn is_minimized(&self) -> Option<bool> {
        None
    }

    /// How the surface fills the screen, if it does.
    fn fullscreen(&self) -> Option<FullscreenMode> {
        None
    }

    /// Asks for the surface to sit at `level` in the stacking order.
    fn set_window_level(&self, level: WindowLevel) {
        let _ = level;
    }

    /// Sets the picture the desktop shows for this surface, where it takes one from the window.
    fn set_icon(&self, icon: Option<&WindowIcon>) {
        let _ = icon;
    }

    /// Overrides this surface's light or dark preference, or returns it to the desktop's.
    fn set_theme(&self, theme: Option<ColorScheme>) {
        let _ = theme;
    }

    /// Asks for keyboard focus.
    ///
    /// A desktop is free to refuse: stealing focus from what the user is typing into is the
    /// behaviour focus-stealing prevention exists to stop.
    fn focus(&self) {}

    /// The token of the latest press the user made on this surface's seat.
    ///
    /// A request that the desktop grants only against a press quotes it: a pop-up's grab, read in
    /// the handler of the press that opens the pop-up. `None` before the first press, and on a
    /// desktop that needs no token.
    fn input_serial(&self) -> Option<InputSerial> {
        None
    }

    /// Asks the desktop to draw attention to this surface, or stops asking.
    ///
    /// What that looks like is the desktop's business — a bouncing icon, a flashing task-bar
    /// entry, an urgency hint.
    fn request_attention(&self, urgent: bool) {
        let _ = urgent;
    }

    /// Does what a double press on a title bar does.
    ///
    /// The default maximises the surface, or restores it. A desktop with a preference for this
    /// follows the preference.
    fn title_bar_double_click(&self) {
        self.set_maximized(!self.is_maximized());
    }

    /// Begins a platform-driven move of the surface.
    ///
    /// This exists for an application drawing its own title bar: on a desktop that forbids a
    /// window from placing itself, dragging a self-drawn title bar is only possible by asking the
    /// platform to take over the drag.
    fn begin_move_drag(&self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }

    /// Begins a platform-driven resize of the surface from `edge`.
    fn begin_resize_drag(&self, edge: ResizeEdge) -> Result<(), Unsupported> {
        let _ = edge;
        Err(Unsupported)
    }

    /// Sets what the pointer looks like over this surface.
    fn set_cursor(&self, cursor: CursorStyle);

    /// Changes where a shell layer sits and what it claims, for a surface that is one.
    ///
    /// The change is shown with the next frame: the platform sends it together with that frame,
    /// so the new placement and the content drawn for it reach the screen at once. Every field the
    /// patch leaves absent stays as it is. A surface that is not a shell layer answers with
    /// [`Unsupported`], and so does a platform that has none.
    fn set_layer_placement(&self, patch: &LayerPatch) -> Result<(), Unsupported> {
        let _ = patch;
        Err(Unsupported)
    }

    /// Makes the surface transparent to the pointer, so presses reach whatever is behind it.
    fn set_pointer_passthrough(&self, passthrough: bool) -> Result<(), Unsupported> {
        let _ = passthrough;
        Err(Unsupported)
    }

    /// Sets the part of the surface that takes pointer and touch input, in CSS pixels.
    ///
    /// Input on the rest of the surface reaches whatever is behind it. `None` makes the whole
    /// surface take input, and an empty set of rectangles makes none of it take input. The
    /// rectangles are in the surface's own coordinates and may overlap. A platform rounds each
    /// edge outwards to the pixels it measures in, so a rectangle never takes less than it covers.
    ///
    /// The change is shown with the next frame, together with the content drawn for it. A platform
    /// that cannot do this answers with [`Unsupported`]; see
    /// [`PlatformCapabilities::input_regions`](crate::PlatformCapabilities::input_regions).
    fn set_input_region(&self, region: Option<&[Rect<CssPx, Css>]>) -> Result<(), Unsupported> {
        let _ = region;
        Err(Unsupported)
    }

    /// Tells the platform which part of the surface is opaque, in CSS pixels.
    ///
    /// A hint, and nothing else: a compositor skips drawing what is behind an opaque part. `None`
    /// and an empty set of rectangles both say nothing is opaque. A platform rounds each edge
    /// inwards, so a rectangle never claims a pixel it only partly covers. The change is shown
    /// with the next frame. Where it means nothing it costs nothing.
    fn set_opaque_region(&self, region: Option<&[Rect<CssPx, Css>]>) {
        let _ = region;
    }

    /// Whether this surface currently prefers exact blur shapes over binary rectangles.
    fn prefers_blur_shapes(&self) -> bool {
        false
    }

    /// Requests compositor background blur behind `region` of this surface, in CSS pixels.
    ///
    /// Unsupported backends and surfaces excluded from background effects (such as session lock
    /// surfaces) ignore the request. Backends with double-buffered surface state stage updates
    /// onto the next legal commit without altering input or opaque regions.
    fn set_blur_region(&self, region: BlurRegion<'_>) {
        let _ = region;
    }

    /// The surface-local logical viewport extent that a buffer of physical `size` drawn at `scale`
    /// maps onto when presented on this surface.
    ///
    /// Backends that declare an explicit viewport destination (such as Wayland `wp_viewport`
    /// fractional scaling) return that exact logical destination extent so per-axis
    /// `destination / source` scaling matches the compositor commit.
    fn logical_extent_for(&self, size: Size<i32, Device>, scale: f64) -> Size<CssPx, Css> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        Size::new(
            CssPx((f64::from(size.width.max(0)) / scale) as f32),
            CssPx((f64::from(size.height.max(0)) / scale) as f32),
        )
    }

    /// Stages a picture-bound blur region candidate to ride the next buffer commit via
    /// [`Surface::pre_present_frame`].
    ///
    /// Unlike [`Surface::set_blur_region`], staging does not mark surface metadata owed for bare
    /// commits or request a redraw on its own; it applies only if a buffer is actually presented.
    fn stage_blur_region_for_present(&self, region: BlurRegion<'_>) {
        let _ = region;
    }

    /// Discards any staged picture-bound blur region that was never handed over.
    fn clear_staged_blur_region(&self) {}

    /// Confirms that the staged blur region handed over in [`Surface::pre_present_frame`] was
    /// presented with its buffer.
    fn finalize_presented_blur(&self) {}

    /// Rolls back any staged or pre-presented blur region after a frame failed to present.
    fn rollback_unpresented_blur(&self) {}

    /// Applies a blur region update on an idle / undamaged surface without forcing a pixel
    /// repaint or redundant redraw loop.
    fn apply_idle_blur_region(&self, region: BlurRegion<'_>) {
        self.set_blur_region(region);
    }

    /// Sets the shell surface input region and commits it immediately rather than staging it
    /// until the next frame.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend does not support immediate shell input regions or the
    /// rectangles are invalid.
    fn set_shell_input_region(&self, _region: &InputRegion) -> Result<(), PlatformError> {
        Err(Unsupported.into())
    }

    /// Stages a shell input region for the next buffer handoff, never for a bare commit.
    /// Passing `None` cancels the staged region without changing committed input.
    fn stage_shell_input_region(&self, _region: Option<&InputRegion>) {}

    /// Finalizes a presented shell input region for backends without a buffer handoff callback.
    fn finalize_presented_shell_input(&self) {}

    /// Atomically updates a shell layer's placement and logical size in place.
    ///
    /// # Errors
    ///
    /// Returns an error for non-layer surfaces, output changes, or invalid placement/extent.
    fn reconfigure_layer(
        &self,
        _placement: &LayerPlacement,
        _size: Size<CssPx, Css>,
    ) -> Result<(), PlatformError> {
        Err(Unsupported.into())
    }

    /// Updates a pop-up's placement and requested size without recreating it.
    ///
    /// The parent and grab cannot change after creation.
    ///
    /// # Errors
    ///
    /// Returns an error when the role, backend, or placement does not support the change.
    fn reconfigure_popup(
        &self,
        _placement: &PopupPlacement,
        _size: Size<CssPx, Css>,
    ) -> Result<(), PlatformError> {
        Err(Unsupported.into())
    }

    /// Updates the pop-up's visual extent and retains at least `drawable_height` logical pixels
    /// (excluding geometry insets) of backing space for a size transition.
    ///
    /// # Errors
    ///
    /// Returns an error when this surface cannot update its pop-up presentation.
    fn reconfigure_popup_presentation(
        &self,
        placement: &PopupPlacement,
        size: Size<CssPx, Css>,
        drawable_height: CssPx,
    ) -> Result<(), PlatformError> {
        let _ = drawable_height;
        self.reconfigure_popup(placement, size)
    }

    /// Whether the compositor dismissed this pop-up before the close event was delivered.
    #[must_use]
    fn popup_dismissed(&self) -> bool {
        false
    }

    /// Whether this pop-up surface supports live repositioning (`xdg_popup.reposition`).
    #[must_use]
    fn supports_popup_reposition(&self) -> bool {
        false
    }

    /// Starts a platform-driven outbound drag from the current active pointer or touch press
    /// on this surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend does not support outbound drags or no live press is
    /// active on this surface.
    fn begin_outbound_drag(&self, _payload: OutboundDragPayload) -> Result<(), PlatformError> {
        Err(Unsupported.into())
    }

    /// Cancels any active outbound drag initiated from this surface.
    fn cancel_outbound_drag(&self) {}

    /// Responds to an external drag event during its synchronous surface callback.
    ///
    /// During enter and motion this selects an action, clamped to the offer. During a
    /// drop this confirms the negotiated action after the destination has accepted the data.
    fn set_drag_action(&self, _action: DragAction) {}

    /// Requests a single-use external activation token quoting `grant` on this surface.
    ///
    /// Enqueues the protocol request synchronously before returning so closing this surface later
    /// in the same turn still quotes a live surface on the wire. Returns `None` when unsupported
    /// or when `grant` or this surface is no longer eligible.
    fn request_activation_token(
        &self,
        _grant: InputGrant,
        _app_id: Option<&str>,
    ) -> Option<PendingActivationToken> {
        None
    }

    /// Redeems a supplied activation token on this window once it has committed content.
    ///
    /// Success means the backend accepted the token, not that the compositor granted focus.
    ///
    /// # Errors
    ///
    /// Returns [`Unsupported`] when the backend, surface or token cannot be used for activation.
    fn activate_with_token(&self, _token: ActivationToken) -> Result<(), Unsupported> {
        Err(Unsupported)
    }

    /// Tells the platform where text is being typed and what kind, or that none is.
    ///
    /// One call rather than three, because the parts are only meaningful together: an input method
    /// told a caret moved but not that the field is still active places its candidate window over
    /// the text being composed.
    fn set_text_input(&self, state: Option<TextInput>);

    /// Abandons any half-composed accent so the next key stands alone.
    fn reset_dead_keys(&self) {}

    /// Publishes an accessibility tree update, building it only if anything is listening.
    ///
    /// The closure is what makes that possible: building a tree costs a walk of the document, and
    /// on a machine with no assistive technology running that walk would be pure waste on every
    /// frame. Nothing is built unless something is listening.
    ///
    /// It is a mutable closure reference rather than a value so that the trait stays usable behind
    /// a pointer.
    fn push_a11y_update(&self, build: &mut dyn FnMut() -> TreeUpdate);

    /// This surface seen as something a graphics API can draw into, when it is one.
    ///
    /// A backend with no native handles keeps the default and is invisible to the renderer.
    fn gpu(&self) -> Option<&dyn GpuSurface> {
        None
    }

    /// The same, as a shared handle rather than a borrow.
    ///
    /// A graphics API is given the handles once and keeps them for as long as it draws — it does
    /// not re-borrow them per frame — so a borrow is the wrong shape for the one caller there is.
    /// A backend that answers [`Surface::gpu`] answers this with `Some(self)`; one with no native
    /// handles keeps the default and both answers are `None` together.
    ///
    /// It cannot be derived from [`Surface::gpu`]: nothing can turn a shared handle to one trait
    /// into a shared handle to another, so each backend states it once.
    fn gpu_shared(self: std::sync::Arc<Self>) -> Option<std::sync::Arc<dyn GpuSurface>> {
        None
    }
}
