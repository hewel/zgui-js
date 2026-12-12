//! A surface that is a buffer, with no window behind it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use accesskit::TreeUpdate;
use zgui_geom::{Css, CssPx, Device, DevicePx, Edges, Point, Rect, Size};
use zgui_platform::{
    BlurRegion, BlurShape, CursorStyle, Decorations, FullscreenMode, InputRect, InputRegion, InputSerial,
    LayerPatch, LayerPlacement, PlatformError, PopupPlacement, Surface, SurfaceAttributes,
    SurfaceId, SurfaceRole, TextInput, Unsupported,
};

use crate::role::PopupParent;

/// How many accessibility nodes the surface keeps across the updates it retains.
///
/// A bound on nodes rather than on updates, because the two kinds of driver differ in exactly
/// that: a test publishes hundreds of small updates and replays them from the first, which a
/// bound on their number would cut short; a benchmark over a long list publishes an update of
/// tens of thousands of nodes per frame, which is what must not be held for thousands of frames.
/// Once the bound is passed the oldest updates go first, and a driver that wants the whole
/// sequence drains it as it goes.
pub const A11Y_LOG_NODES: usize = 1 << 20;

/// The retained accessibility updates and how many nodes they hold between them.
#[derive(Debug, Default)]
struct A11yLog {
    /// The updates, oldest first.
    updates: VecDeque<TreeUpdate>,
    /// How many nodes `updates` carry in total.
    nodes: usize,
}

impl A11yLog {
    /// Keeps `update`, letting the oldest updates go once the bound is passed.
    ///
    /// The one just pushed is never let go: a log holding the latest update is what
    /// [`last_a11y_update`](OffscreenSurface::last_a11y_update) answers from.
    fn push(&mut self, update: TreeUpdate) {
        self.nodes += update.nodes.len();
        self.updates.push_back(update);
        while self.nodes > A11Y_LOG_NODES && self.updates.len() > 1 {
            if let Some(oldest) = self.updates.pop_front() {
                self.nodes -= oldest.nodes.len();
            }
        }
    }
}

/// A region a surface was given: rectangles in CSS pixels, or `None` for the whole surface.
pub type Region = Option<Vec<Rect<CssPx, Css>>>;

/// Normalized background blur region recorded on an offscreen surface.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum RecordedBlurRegion {
    /// No background blur is requested.
    #[default]
    None,
    /// Background blur covers the entire surface extent.
    Full,
    /// Background blur covers the union of these surface-local CSS rectangles.
    Rects(Vec<Rect<CssPx, Css>>),
    /// Disjoint rounded masks in wire-canonical logical coordinates.
    Shapes(Vec<BlurShape>),
}

/// Normalized XDG-style window geometry rectangle recorded on an offscreen surface, in whole
/// surface-local CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedWindowGeometry {
    /// Horizontal offset from the surface's drawable origin.
    pub x: i32,
    /// Vertical offset from the surface's drawable origin.
    pub y: i32,
    /// Visual width of the declared window geometry.
    pub width: i32,
    /// Visual height of the declared window geometry.
    pub height: i32,
}

/// The currently presented solid-color fallback, in physical pixels.
///
/// Every pixel has the same RGBA value, so this frame need not store an output-sized buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LockFallbackFrame {
    size: Size<DevicePx, Device>,
}

impl LockFallbackFrame {
    /// The full extent covered by this presentation.
    #[must_use]
    pub fn size(self) -> Size<DevicePx, Device> {
        self.size
    }

    /// The presented RGBA8 pixel at `(x, y)`, or `None` outside the frame.
    #[must_use]
    pub fn pixel(self, x: u32, y: u32) -> Option<[u8; 4]> {
        if f64::from(x) < f64::from(self.size.width.0)
            && f64::from(y) < f64::from(self.size.height.0)
        {
            Some([0, 0, 0, 255])
        } else {
            None
        }
    }
}

#[derive(Debug)]
enum Presentation {
    Window { visible: bool },
    UnclaimedLock(LockFallbackFrame),
    ClaimedLock(Option<LockFallbackFrame>),
    RemovedLock,
}

/// A surface that is a buffer, with no window behind it.
///
/// Everything a real surface would do to a window is recorded instead, because a headless backend
/// exists to be asserted against. A test that cannot see whether a frame was asked for cannot
/// check the loop's parking, and the parking is what the whole of this backend is for.
///
/// Application frames come from whoever answers
/// [`SurfaceEvent::RedrawRequested`](zgui_platform::SurfaceEvent::RedrawRequested). A session
/// lock can also present its own opaque fallback before a renderer exists or after it goes away.
#[derive(Debug)]
pub struct OffscreenSurface {
    /// Which surface this is.
    id: SurfaceId,
    /// How large the buffer is, in physical pixels.
    size: Mutex<Size<DevicePx, Device>>,
    /// Explicit surface-local logical viewport extent, when known independently of `size / scale`.
    logical_size: Mutex<Option<Size<CssPx, Css>>>,
    /// How many physical pixels there are to a CSS pixel.
    scale_factor: Mutex<f64>,
    /// How fast the output this surface is on refreshes, in thousandths of a hertz.
    ///
    /// Zero means the platform does not say, which is what a backend that knows no rate reports.
    /// It is settable because how often a window answers a configure, and how often it ticks an
    /// animation, are both derived from it — so a suite that cannot move it cannot tell a loop that
    /// reads the output from one that assumes sixty hertz, and those two differ by a factor of four
    /// on the displays where the difference is felt.
    refresh_rate_millihertz: AtomicU32,
    /// How many frames have been asked for and not yet delivered.
    pending: AtomicU64,
    /// How many have been asked for in total.
    requested: AtomicU64,
    /// How many accessibility updates have been published.
    a11y_updates: AtomicU64,
    /// The most recent accessibility updates published, in order, kept so a test can read what a
    /// screen reader would have been told.
    ///
    /// A count alone cannot tell an update that carried the right tree from one that carried an
    /// empty one, and the tree is the whole point of the channel. A sequence is kept and not only
    /// the last, because an update is a *difference*: what it names is resolved against everything
    /// sent before it, so a check on one update alone would reject every correct incremental one.
    ///
    /// The sequence is bounded at [`A11Y_LOG_NODES`] nodes over all retained updates. A headless
    /// surface has a listener by default, so a whole tree is published for every frame that owes
    /// one, and a driver that runs for thousands of frames would otherwise retain every tree it was
    /// ever sent. A driver that wants the whole sequence drains it as it goes, through
    /// [`take_a11y_log`](OffscreenSurface::take_a11y_log).
    a11y_log: Mutex<A11yLog>,
    /// Whether an accessibility consumer listens. Without one, no update is built.
    a11y_listener: AtomicBool,
    /// Everything the surface was told about text input, in order.
    ///
    /// Whether an input method is wanted at all, and where its candidate window goes, is a state
    /// the surface is *told*: nothing about the document says it, so a test that cannot read what
    /// was said cannot tell a window that reports the caret from one that reports nothing and
    /// leaves every Japanese keyboard unable to type into it.
    text_input_log: Mutex<Vec<Option<TextInput>>>,
    /// Every cursor the surface was told to show, in order.
    ///
    /// Which cursor is over a window is a state the surface is *told*, exactly as text input is:
    /// nothing in the document, the fragment tree or the display list records it, so a test that
    /// cannot read what was said cannot tell a window that honours `cursor` from one that ignores
    /// it.
    cursor_log: Mutex<Vec<CursorStyle>>,
    /// Every change of shell placement the surface accepted, in order.
    layer_log: Mutex<Vec<LayerPatch>>,
    /// Every input region the surface was given, in order.
    input_region_log: Mutex<Vec<Region>>,
    /// Every opaque region the surface was given, in order.
    opaque_region_log: Mutex<Vec<Region>>,
    blur_shapes_supported: Option<Arc<AtomicBool>>,
    /// Normalized background blur region currently applied to this surface.
    blur_region: Mutex<RecordedBlurRegion>,
    /// Picture-bound blur region staged for the next buffer presentation.
    staged_blur: Mutex<Option<RecordedBlurRegion>>,
    staged_input: Mutex<Option<InputRegion>>,
    /// Previous committed blur saved across `pre_present` for rollback on failed present.
    pre_presented_blur: Mutex<Option<RecordedBlurRegion>>,
    /// Monotonic revision bumped whenever the recorded blur region changes.
    blur_revision: AtomicU64,
    /// Monotonic revision bumped whenever the declared window geometry changes.
    window_geometry_revision: AtomicU64,
    // The visual size while a currently projected pop-up uses a larger drawable.
    projected_popup_geometry: Mutex<Option<Size<i32, Css>>>,
    /// Every normalized background blur region accepted by this surface, in order.
    blur_region_log: Mutex<Vec<RecordedBlurRegion>>,
    /// What the offscreen compositor is showing on this surface.
    presentation: Mutex<Presentation>,
    /// The last title it was given.
    title: Mutex<String>,
    /// What the surface was most recently asked to be.
    ///
    /// Kept because most of a request is answered by the desktop and never read back: what a test
    /// can otherwise check about an application identifier, a window level or an icon is nothing at
    /// all, and an attribute nothing reads is an attribute that silently stops being sent.
    requested_attributes: Mutex<SurfaceAttributes>,
    /// The token of the latest press, as a test sets it.
    input_serial: Mutex<Option<InputSerial>>,
    popup_dismissed: AtomicBool,
    /// The input region to use when routing scripted pointer input.
    input_region: Mutex<InputRegion>,
    /// Last requested window decorations.
    decorations: Mutex<Decorations>,
    /// Last requested maximized flag.
    maximized: AtomicBool,
    /// Last requested minimized flag.
    minimized: AtomicBool,
    /// Last requested fullscreen mode.
    fullscreen: Mutex<Option<FullscreenMode>>,
    /// Number of platform move drags initiated on this surface.
    move_drags: AtomicU64,
    /// Whether a live pointer press is currently active on this surface.
    live_press: AtomicBool,
    /// Active outbound drag payload, if one is currently in flight.
    outbound_drag: Mutex<Option<zgui_platform::OutboundDragPayload>>,
    /// Number of outbound drags started on this surface.
    outbound_drags: AtomicU64,
    /// Number of outbound drags explicitly cancelled on this surface.
    outbound_drag_cancels: AtomicU64,
}

impl OffscreenSurface {
    /// A surface of `size`, hidden, with nothing recorded yet.
    pub fn new(id: SurfaceId, size: Size<DevicePx, Device>) -> Self {
        Self::new_inner(id, size, None)
    }

    pub(crate) fn with_blur_shapes(
        id: SurfaceId,
        size: Size<DevicePx, Device>,
        supported: Arc<AtomicBool>,
    ) -> Self {
        Self::new_inner(id, size, Some(supported))
    }

    fn new_inner(
        id: SurfaceId,
        size: Size<DevicePx, Device>,
        blur_shapes_supported: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            id,
            size: Mutex::new(size),
            logical_size: Mutex::new(None),
            scale_factor: Mutex::new(1.0),
            refresh_rate_millihertz: AtomicU32::new(0),
            pending: AtomicU64::new(0),
            requested: AtomicU64::new(0),
            a11y_updates: AtomicU64::new(0),
            a11y_log: Mutex::new(A11yLog::default()),
            a11y_listener: AtomicBool::new(true),
            text_input_log: Mutex::new(Vec::new()),
            cursor_log: Mutex::new(Vec::new()),
            layer_log: Mutex::new(Vec::new()),
            input_region_log: Mutex::new(Vec::new()),
            opaque_region_log: Mutex::new(Vec::new()),
            blur_shapes_supported,
            blur_region: Mutex::new(RecordedBlurRegion::None),
            staged_blur: Mutex::new(None),
            staged_input: Mutex::new(None),
            pre_presented_blur: Mutex::new(None),
            blur_revision: AtomicU64::new(0),
            window_geometry_revision: AtomicU64::new(0),
            projected_popup_geometry: Mutex::new(None),
            blur_region_log: Mutex::new(Vec::new()),
            presentation: Mutex::new(Presentation::Window { visible: false }),
            title: Mutex::new(String::new()),
            requested_attributes: Mutex::new(SurfaceAttributes::default()),
            input_serial: Mutex::new(None),
            popup_dismissed: AtomicBool::new(false),
            input_region: Mutex::new(InputRegion::Full),
            decorations: Mutex::new(Decorations::Full),
            maximized: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
            fullscreen: Mutex::new(None),
            move_drags: AtomicU64::new(0),
            live_press: AtomicBool::new(false),
            outbound_drag: Mutex::new(None),
            outbound_drags: AtomicU64::new(0),
            outbound_drag_cancels: AtomicU64::new(0),
        }
    }

    pub(crate) fn new_lock(id: SurfaceId, size: Size<DevicePx, Device>) -> Self {
        let mut surface = Self::new(id, size);
        surface.presentation = Mutex::new(Presentation::UnclaimedLock(LockFallbackFrame { size }));
        surface
    }

    pub(crate) fn claim_lock(&self) -> bool {
        let mut presentation = self.presentation.lock().expect("the presentation is not poisoned");
        let Presentation::UnclaimedLock(fallback) = *presentation else {
            return false;
        };
        *presentation = Presentation::ClaimedLock(Some(fallback));
        true
    }

    pub(crate) fn lock_is_claimed(&self) -> bool {
        matches!(
            *self.presentation.lock().expect("the presentation is not poisoned"),
            Presentation::ClaimedLock(_)
        )
    }

    pub(crate) fn release_lock(&self) {
        let mut presentation = self.presentation.lock().expect("the presentation is not poisoned");
        if matches!(*presentation, Presentation::ClaimedLock(_)) {
            *presentation = Presentation::UnclaimedLock(LockFallbackFrame { size: self.size() });
            self.pending.store(0, Ordering::Relaxed);
            *self.input_region.lock().expect("the input region is not poisoned") = InputRegion::Full;
            *self.blur_region.lock().expect("the blur region is not poisoned") = RecordedBlurRegion::None;
            *self.staged_blur.lock().expect("the staged blur is not poisoned") = None;
            *self.pre_presented_blur.lock().expect("the pre-presented blur is not poisoned") = None;
        }
    }

    pub(crate) fn remove_lock(&self) {
        *self.presentation.lock().expect("the presentation is not poisoned") =
            Presentation::RemovedLock;
        self.pending.store(0, Ordering::Relaxed);
    }

    /// The fallback pixels if they are what this output is presenting right now.
    #[must_use]
    pub fn lock_fallback_frame(&self) -> Option<LockFallbackFrame> {
        match *self.presentation.lock().expect("the presentation is not poisoned") {
            Presentation::UnclaimedLock(frame) => Some(frame),
            Presentation::ClaimedLock(frame) => frame,
            Presentation::Window { .. } | Presentation::RemovedLock => None,
        }
    }

    /// Records what the surface was asked to be.
    pub fn set_requested_attributes(&self, attributes: &SurfaceAttributes) {
        if let Some(size) = attributes.size {
            let logical = match &attributes.role {
                SurfaceRole::Popup(placement) => placement
                    .expand_visual_size(size)
                    .map(|(_, _, drawable)| {
                        Size::new(CssPx(drawable.width as f32), CssPx(drawable.height as f32))
                    })
                    .unwrap_or(size),
                _ => size,
            };
            *self
                .logical_size
                .lock()
                .expect("the logical size is not poisoned") = Some(logical);
        }
        *self
            .decorations
            .lock()
            .expect("the decorations are not poisoned") = attributes.decorations;
        *self
            .requested_attributes
            .lock()
            .expect("the attributes are not poisoned") = attributes.clone();
    }

    /// Sets the explicit surface-local logical viewport extent (including any popup geometry insets).
    pub fn set_logical_size(&self, size: Size<CssPx, Css>) {
        if size.width.0.is_finite()
            && size.height.0.is_finite()
            && size.width.0 > 0.0
            && size.height.0 > 0.0
        {
            *self
                .logical_size
                .lock()
                .expect("the logical size is not poisoned") = Some(size);
        }
    }

    /// The explicit logical viewport extent if recorded, otherwise `size / scale`.
    #[must_use]
    pub fn logical_size(&self) -> Size<CssPx, Css> {
        if let Some(logical) = *self
            .logical_size
            .lock()
            .expect("the logical size is not poisoned")
        {
            return logical;
        }
        let scale = self.scale_factor().max(f64::EPSILON);
        let size = self.size();
        Size::new(
            CssPx((f64::from(size.width.0) / scale) as f32),
            CssPx((f64::from(size.height.0) / scale) as f32),
        )
    }

    /// Last requested window decorations.
    #[must_use]
    pub fn decorations(&self) -> Decorations {
        *self.decorations.lock().expect("the decorations are not poisoned")
    }

    /// Current normalized background blur region recorded on this surface.
    #[must_use]
    pub fn blur_region(&self) -> RecordedBlurRegion {
        self.blur_region
            .lock()
            .expect("the blur region is not poisoned")
            .clone()
    }

    /// Monotonic revision incremented whenever [`OffscreenSurface::blur_region`] changes.
    #[must_use]
    pub fn blur_revision(&self) -> u64 {
        self.blur_revision.load(Ordering::Acquire)
    }

    /// Current normalized XDG-style window geometry rectangle in whole surface-local CSS pixels.
    #[must_use]
    pub fn window_geometry(&self) -> RecordedWindowGeometry {
        let logical = self.logical_size();
        let logical_w = f64::from(logical.width.0).round().max(1.0) as i32;
        let logical_h = f64::from(logical.height.0).round().max(1.0) as i32;
        let insets = match &self
            .requested_attributes
            .lock()
            .expect("the attributes are not poisoned")
            .role
        {
            SurfaceRole::Popup(placement) => placement
                .validated_geometry_insets()
                .unwrap_or_else(|_| Edges::new(0, 0, 0, 0)),
            _ => Edges::new(0, 0, 0, 0),
        };
        let visual = self.projected_popup_geometry.lock().expect("the geometry is not poisoned");
        let extent = visual.unwrap_or_else(|| Size::new(
            logical_w.saturating_sub(insets.left).saturating_sub(insets.right).max(1),
            logical_h.saturating_sub(insets.top).saturating_sub(insets.bottom).max(1),
        ));
        RecordedWindowGeometry {
            x: insets.left,
            y: insets.top,
            width: extent.width,
            height: extent.height,
        }
    }

    /// Monotonic revision incremented whenever [`OffscreenSurface::window_geometry`] changes.
    #[must_use]
    pub fn window_geometry_revision(&self) -> u64 {
        self.window_geometry_revision.load(Ordering::Acquire)
    }

    /// Every normalized background blur region accepted by this surface, in order.
    #[must_use]
    pub fn blur_region_log(&self) -> Vec<RecordedBlurRegion> {
        self.blur_region_log
            .lock()
            .expect("the blur region log is not poisoned")
            .clone()
    }

    /// How many times `begin_move_drag` was invoked on this surface.
    #[must_use]
    pub fn move_drag_count(&self) -> u64 {
        self.move_drags.load(Ordering::Relaxed)
    }

    /// Updates whether a live pointer press is active on this surface.
    pub fn set_live_press(&self, active: bool) {
        self.live_press.store(active, Ordering::Release);
    }

    /// How many outbound drags were started on this surface.
    #[must_use]
    pub fn outbound_drag_count(&self) -> u64 {
        self.outbound_drags.load(Ordering::Relaxed)
    }

    /// How many outbound drags were cancelled on this surface.
    #[must_use]
    pub fn outbound_drag_cancel_count(&self) -> u64 {
        self.outbound_drag_cancels.load(Ordering::Relaxed)
    }

    /// Current active outbound drag payload, if any.
    #[must_use]
    pub fn active_outbound_drag(&self) -> Option<zgui_platform::OutboundDragPayload> {
        self.outbound_drag
            .lock()
            .expect("the outbound drag is not poisoned")
            .clone()
    }

    /// What the surface was most recently asked to be.
    pub fn requested_attributes(&self) -> SurfaceAttributes {
        self.requested_attributes
            .lock()
            .expect("the attributes are not poisoned")
            .clone()
    }

    /// Sets the token [`Surface::input_serial`] answers with, as a press on a real desktop would.
    pub fn set_input_serial(&self, serial: Option<InputSerial>) {
        *self
            .input_serial
            .lock()
            .expect("the serial is not poisoned") = serial;
    }

    /// What the surface is to the desktop.
    pub fn role(&self) -> SurfaceRole {
        self.requested_attributes
            .lock()
            .expect("the attributes are not poisoned")
            .role
            .clone()
    }

    /// Where the shell layer sits now, with every accepted change applied, for a surface made as
    /// one.
    pub fn layer_placement(&self) -> Option<LayerPlacement> {
        match self.role() {
            SurfaceRole::Layer(placement) => Some(placement),
            _ => None,
        }
    }

    /// The effective layer-shell namespace for a layer surface, resolving `placement.namespace`
    /// with fallback to `application_id` and [`LayerPlacement::DEFAULT_NAMESPACE`], or `None` for
    /// non-layer roles.
    #[must_use]
    pub fn layer_namespace(&self) -> Option<String> {
        let attrs = self
            .requested_attributes
            .lock()
            .expect("the attributes are not poisoned");
        let SurfaceRole::Layer(placement) = &attrs.role else {
            return None;
        };
        Some(
            placement
                .effective_namespace(attrs.application_id.as_deref())
                .to_owned(),
        )
    }

    /// Where the pop-up was asked to sit, for a surface made as one.
    pub fn popup_placement(&self) -> Option<PopupPlacement> {
        match self.role() {
            SurfaceRole::Popup(placement) => Some(placement),
            _ => None,
        }
    }

    /// Every change of shell placement the surface accepted, in the order it was asked for.
    pub fn layer_log(&self) -> Vec<LayerPatch> {
        self.layer_log
            .lock()
            .expect("the log is not poisoned")
            .clone()
    }

    /// Every input region the surface was given, in the order it was given.
    pub fn input_region_log(&self) -> Vec<Region> {
        self.input_region_log
            .lock()
            .expect("the log is not poisoned")
            .clone()
    }

    /// Every opaque region the surface was given, in the order it was given.
    pub fn opaque_region_log(&self) -> Vec<Region> {
        self.opaque_region_log
            .lock()
            .expect("the log is not poisoned")
            .clone()
    }

    /// Simulates protocol dismissal before the corresponding close event is delivered.
    pub fn mark_popup_done(&self) {
        if self.popup_parent().is_some() {
            self.popup_dismissed.store(true, Ordering::Release);
        }
    }

    #[must_use]
    pub(crate) fn popup_parent_status(&self) -> PopupParent {
        if self.popup_dismissed() {
            return PopupParent::Unavailable;
        }
        let attributes = self.requested_attributes.lock().expect("the attributes are not poisoned");
        match attributes.role {
            SurfaceRole::Toplevel | SurfaceRole::Layer(_) | SurfaceRole::Popup(_) => {
                PopupParent::Ready
            }
            _ => PopupParent::IneligibleRole,
        }
    }

    #[must_use]
    pub(crate) fn popup_parent(&self) -> Option<SurfaceId> {
        let attributes = self.requested_attributes.lock().expect("the attributes are not poisoned");
        match &attributes.role {
            SurfaceRole::Popup(placement) => Some(placement.parent),
            _ => None,
        }
    }

    /// The pointer input region most recently applied to the surface.
    pub fn input_region(&self) -> InputRegion {
        self.input_region.lock().expect("the input region is not poisoned").clone()
    }

    /// How many frames have been asked for since this surface was created.
    pub fn redraws_requested(&self) -> u64 {
        self.requested.load(Ordering::Relaxed)
    }

    /// Whether a frame has been asked for and not yet delivered.
    pub fn has_pending_redraw(&self) -> bool {
        self.pending.load(Ordering::Relaxed) > 0
    }

    /// Takes the pending request, reporting whether there was one.
    ///
    /// Coalescing lives here: a hundred requests between two frames are one pending request and
    /// therefore one frame, which is exactly what the contract promises.
    pub fn take_pending_redraw(&self) -> bool {
        self.pending.swap(0, Ordering::Relaxed) > 0
    }

    /// Sets whether an accessibility consumer listens. The default is yes.
    ///
    /// With no listener the surface builds no update, as a platform surface does when no assistive
    /// technology has connected.
    pub fn set_a11y_listener(&self, listening: bool) {
        self.a11y_listener.store(listening, Ordering::Relaxed);
    }

    /// How many accessibility updates have been published.
    pub fn a11y_updates(&self) -> u64 {
        self.a11y_updates.load(Ordering::Relaxed)
    }

    /// The last accessibility update published, if one has been.
    pub fn last_a11y_update(&self) -> Option<TreeUpdate> {
        self.a11y_log
            .lock()
            .expect("the log is not poisoned")
            .updates
            .back()
            .cloned()
    }

    /// The accessibility updates published, in the order they were published, back to the bound
    /// of [`A11Y_LOG_NODES`].
    ///
    /// This is what a consumer holds: each update is applied over the ones before it, so a
    /// question about what the consumer can resolve is a question about the whole sequence.
    pub fn a11y_log(&self) -> Vec<TreeUpdate> {
        self.a11y_log
            .lock()
            .expect("the log is not poisoned")
            .updates
            .iter()
            .cloned()
            .collect()
    }

    /// Takes every accessibility update published since the last take, in order.
    ///
    /// For a driver that folds the updates as they arrive: the log is emptied, so nothing is
    /// cloned twice and nothing is retained past its reading. The count from
    /// [`a11y_updates`](OffscreenSurface::a11y_updates) is untouched.
    pub fn take_a11y_log(&self) -> Vec<TreeUpdate> {
        let mut log = self.a11y_log.lock().expect("the log is not poisoned");
        log.nodes = 0;
        log.updates.drain(..).collect()
    }

    /// Everything the surface was told about text input, in the order it was told.
    pub fn text_input_log(&self) -> Vec<Option<TextInput>> {
        self.text_input_log
            .lock()
            .expect("the log is not poisoned")
            .clone()
    }

    /// What the surface was last told about text input, if it has been told anything.
    ///
    /// The outer option is whether it was ever told; the inner one is what it was told — `None`
    /// being "no text is being typed here", which is a thing that has to be said.
    pub fn last_text_input(&self) -> Option<Option<TextInput>> {
        self.text_input_log
            .lock()
            .expect("the log is not poisoned")
            .last()
            .cloned()
    }

    /// Every cursor the surface was told to show, in the order it was told.
    pub fn cursor_log(&self) -> Vec<CursorStyle> {
        self.cursor_log
            .lock()
            .expect("the log is not poisoned")
            .clone()
    }

    /// The cursor the surface was last told to show, if it has been told at all.
    pub fn last_cursor(&self) -> Option<CursorStyle> {
        self.cursor_log
            .lock()
            .expect("the log is not poisoned")
            .last()
            .copied()
    }

    /// Whether the surface has been shown.
    pub fn is_visible(&self) -> bool {
        match *self.presentation.lock().expect("the presentation is not poisoned") {
            Presentation::Window { visible } => visible,
            Presentation::UnclaimedLock(_) | Presentation::ClaimedLock(_) => true,
            Presentation::RemovedLock => false,
        }
    }

    /// The title the surface was last given.
    pub fn title(&self) -> String {
        self.title
            .lock()
            .expect("the title is not poisoned")
            .clone()
    }

    /// Resizes the buffer, as a window manager would.
    pub fn resize(&self, size: Size<DevicePx, Device>) {
        let mut presentation = self.presentation.lock().expect("the presentation is not poisoned");
        if let Presentation::UnclaimedLock(frame) | Presentation::ClaimedLock(Some(frame)) =
            &mut *presentation
        {
            frame.size = size;
        }
        *self.size.lock().expect("the size is not poisoned") = size;
    }

    /// Changes the scale the surface is presented at, as moving to another output would.
    pub fn set_scale_factor(&self, scale_factor: f64) {
        *self.scale_factor.lock().expect("the scale is not poisoned") = scale_factor;
    }

    /// Puts the surface on an output that refreshes at `millihertz`, or on one that does not say.
    ///
    /// Dragging a window from a seventy-five hertz panel onto a two-hundred-and-forty hertz one is
    /// this call, and the two are four times apart in everything paced against the output.
    pub fn set_refresh_rate_millihertz(&self, millihertz: Option<u32>) {
        self.refresh_rate_millihertz
            .store(millihertz.unwrap_or(0), Ordering::Relaxed);
    }

    fn is_lock(&self) -> bool {
        !matches!(
            *self
                .presentation
                .lock()
                .expect("the presentation is not poisoned"),
            Presentation::Window { .. }
        ) || matches!(
            self.requested_attributes
                .lock()
                .expect("the attributes are not poisoned")
                .role,
            SurfaceRole::Lock(_)
        )
    }

    fn normalize_blur_region(&self, region: BlurRegion<'_>) -> Option<RecordedBlurRegion> {
        if self.is_lock() {
            return None;
        }
        Some(match region {
            BlurRegion::None => RecordedBlurRegion::None,
            BlurRegion::Full => RecordedBlurRegion::Full,
            BlurRegion::Rects(rects) => {
                let valid: Vec<_> = rects
                    .iter()
                    .copied()
                    .filter(|rect| {
                        let x = rect.origin.x.0;
                        let y = rect.origin.y.0;
                        let w = rect.size.width.0;
                        let h = rect.size.height.0;
                        x.is_finite()
                            && y.is_finite()
                            && w.is_finite()
                            && h.is_finite()
                            && (x + w).is_finite()
                            && (y + h).is_finite()
                            && w > 0.0
                            && h > 0.0
                    })
                    .collect();
                if valid.is_empty() {
                    RecordedBlurRegion::None
                } else {
                    RecordedBlurRegion::Rects(valid)
                }
            }
            BlurRegion::Shapes(shapes) if self.shape_mode() => {
                let valid: Vec<_> = shapes.iter().copied().filter_map(BlurShape::wire_canonical)
                    .take(BlurShape::MAX_COUNT).collect();
                if valid.is_empty() { RecordedBlurRegion::None } else { RecordedBlurRegion::Shapes(valid) }
            }
            _ => RecordedBlurRegion::None,
        })
    }

    fn shape_mode(&self) -> bool {
        self.blur_shapes_supported.as_ref().is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn commit_staged_blur(&self, normalized: RecordedBlurRegion) {
        let normalized = if matches!(normalized, RecordedBlurRegion::Shapes(_)) && !self.shape_mode() {
            RecordedBlurRegion::None
        } else {
            normalized
        };
        self.commit_blur_region(normalized, false);
    }

    fn commit_blur_region(&self, normalized: RecordedBlurRegion, request_redraw: bool) {
        let changed = {
            let mut slot = self
                .blur_region
                .lock()
                .expect("the blur region is not poisoned");
            let changed = *slot != normalized;
            *slot = normalized.clone();
            changed
        };
        self.blur_region_log
            .lock()
            .expect("the blur region log is not poisoned")
            .push(normalized);
        if changed {
            self.blur_revision.fetch_add(1, Ordering::Release);
            if request_redraw {
                self.request_redraw();
            }
        }
    }

    fn promote_staged_blur(&self) {
        let staged = self
            .staged_blur
            .lock()
            .expect("the staged blur is not poisoned")
            .take();
        if let Some(normalized) = staged {
            let prev = self.blur_region();
            *self
                .pre_presented_blur
                .lock()
                .expect("the pre-presented blur is not poisoned") = Some(prev);
            self.commit_staged_blur(normalized);
        } else {
            *self
                .pre_presented_blur
                .lock()
                .expect("the pre-presented blur is not poisoned") = None;
        }
    }
}

impl Surface for OffscreenSurface {
    fn id(&self) -> SurfaceId {
        self.id
    }

    fn size(&self) -> Size<DevicePx, Device> {
        *self.size.lock().expect("the size is not poisoned")
    }

    fn scale_factor(&self) -> f64 {
        *self.scale_factor.lock().expect("the scale is not poisoned")
    }

    fn refresh_rate_millihertz(&self) -> Option<u32> {
        match self.refresh_rate_millihertz.load(Ordering::Relaxed) {
            0 => None,
            rate => Some(rate),
        }
    }

    fn request_size(&self, size: Size<CssPx, Css>) -> Option<Size<DevicePx, Device>> {
        if !matches!(
            *self.presentation.lock().expect("the presentation is not poisoned"),
            Presentation::Window { .. }
        ) {
            return None;
        }
        let scale = self.scale_factor();
        let logical = {
            let mut attrs = self
                .requested_attributes
                .lock()
                .expect("the attributes are not poisoned");
            if let SurfaceRole::Popup(placement) = &attrs.role {
                let (visual, _insets, drawable) = placement.expand_visual_size(size).ok()?;
                attrs.size = Some(Size::new(
                    CssPx(visual.width as f32),
                    CssPx(visual.height as f32),
                ));
                Size::new(CssPx(drawable.width as f32), CssPx(drawable.height as f32))
            } else {
                size
            }
        };
        let taken = Size::new(
            DevicePx((f64::from(logical.width.0) * scale).round() as f32),
            DevicePx((f64::from(logical.height.0) * scale).round() as f32),
        );
        self.set_logical_size(logical);
        self.resize(taken);
        self.window_geometry_revision.fetch_add(1, Ordering::Release);
        Some(taken)
    }

    fn set_min_size(&self, _size: Option<Size<CssPx, Css>>) {}

    fn set_max_size(&self, _size: Option<Size<CssPx, Css>>) {}

    fn request_redraw(&self) {
        self.pending.store(1, Ordering::Relaxed);
        self.requested.fetch_add(1, Ordering::Relaxed);
    }

    fn pre_present_notify(&self) {
        self.promote_staged_blur();
    }

    fn pre_present_frame(&self, _size: Size<i32, Device>, _scale: f64) {
        self.pre_present_notify();
    }

    fn set_title(&self, title: &str) {
        *self.title.lock().expect("the title is not poisoned") = title.to_owned();
    }

    fn set_visible(&self, visible: bool) {
        match &mut *self.presentation.lock().expect("the presentation is not poisoned") {
            Presentation::Window { visible: shown } => *shown = visible,
            Presentation::ClaimedLock(fallback) => {
                *fallback = (!visible).then(|| LockFallbackFrame { size: self.size() });
            }
            Presentation::UnclaimedLock(_) | Presentation::RemovedLock => {}
        }
    }

    fn set_decorations(&self, decorations: Decorations) {
        *self.decorations.lock().expect("the decorations are not poisoned") = decorations;
        self.requested_attributes
            .lock()
            .expect("the attributes are not poisoned")
            .decorations = decorations;
    }

    fn set_resizable(&self, resizable: bool) {
        self.requested_attributes
            .lock()
            .expect("the attributes are not poisoned")
            .resizable = resizable;
    }

    fn set_maximized(&self, maximized: bool) {
        self.maximized.store(maximized, Ordering::Relaxed);
    }

    fn is_maximized(&self) -> bool {
        self.maximized.load(Ordering::Relaxed)
    }

    fn set_minimized(&self, minimized: bool) {
        self.minimized.store(minimized, Ordering::Relaxed);
    }

    fn is_minimized(&self) -> Option<bool> {
        Some(self.minimized.load(Ordering::Relaxed))
    }

    fn set_fullscreen(&self, mode: Option<FullscreenMode>) {
        *self.fullscreen.lock().expect("the fullscreen state is not poisoned") = mode;
    }

    fn fullscreen(&self) -> Option<FullscreenMode> {
        *self.fullscreen.lock().expect("the fullscreen state is not poisoned")
    }

    fn begin_move_drag(&self) -> Result<(), Unsupported> {
        self.move_drags.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn begin_outbound_drag(
        &self,
        payload: zgui_platform::OutboundDragPayload,
    ) -> Result<(), PlatformError> {
        if !self.live_press.load(Ordering::Acquire)
            || payload.items.is_empty()
            || payload.allowed_actions == zgui_platform::DragActions::None
        {
            return Err(Unsupported.into());
        }
        *self
            .outbound_drag
            .lock()
            .expect("the outbound drag is not poisoned") = Some(payload);
        self.outbound_drags.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn cancel_outbound_drag(&self) {
        let mut slot = self
            .outbound_drag
            .lock()
            .expect("the outbound drag is not poisoned");
        if slot.take().is_some() {
            self.outbound_drag_cancels.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn input_serial(&self) -> Option<InputSerial> {
        *self
            .input_serial
            .lock()
            .expect("the serial is not poisoned")
    }

    fn set_cursor(&self, cursor: CursorStyle) {
        self.cursor_log
            .lock()
            .expect("the log is not poisoned")
            .push(cursor);
    }

    fn set_layer_placement(&self, patch: &LayerPatch) -> Result<(), Unsupported> {
        let mut attributes = self
            .requested_attributes
            .lock()
            .expect("the attributes are not poisoned");
        let SurfaceRole::Layer(placement) = &mut attributes.role else {
            return Err(Unsupported);
        };
        patch.apply_to(placement);
        self.window_geometry_revision.fetch_add(1, Ordering::Release);
        self.layer_log
            .lock()
            .expect("the log is not poisoned")
            .push(patch.clone());
        Ok(())
    }

    fn set_pointer_passthrough(&self, passthrough: bool) -> Result<(), Unsupported> {
        *self.input_region.lock().expect("the input region is not poisoned") =
            if passthrough { InputRegion::Empty } else { InputRegion::Full };
        Ok(())
    }

    fn set_input_region(&self, region: Option<&[Rect<CssPx, Css>]>) -> Result<(), Unsupported> {
        self.input_region_log
            .lock()
            .expect("the log is not poisoned")
            .push(region.map(<[_]>::to_vec));
        let next = match region {
            None => InputRegion::Full,
            Some([]) => InputRegion::Empty,
            Some(rects) => InputRegion::Rects(
                rects
                    .iter()
                    .map(|rect| InputRect {
                        x: rect.origin.x.0.floor() as i32,
                        y: rect.origin.y.0.floor() as i32,
                        width: rect.size.width.0.ceil().max(0.0) as i32,
                        height: rect.size.height.0.ceil().max(0.0) as i32,
                    })
                    .collect(),
            ),
        };
        *self
            .input_region
            .lock()
            .expect("the input region is not poisoned") = next;
        Ok(())
    }

    fn set_opaque_region(&self, region: Option<&[Rect<CssPx, Css>]>) {
        self.opaque_region_log
            .lock()
            .expect("the log is not poisoned")
            .push(region.map(<[_]>::to_vec));
    }

    fn prefers_blur_shapes(&self) -> bool {
        self.shape_mode() && !self.is_lock()
    }

    fn set_blur_region(&self, region: BlurRegion<'_>) {
        *self.staged_blur.lock().expect("the staged blur is not poisoned") = None;
        *self
            .pre_presented_blur
            .lock()
            .expect("the pre-presented blur is not poisoned") = None;
        let Some(normalized) = self.normalize_blur_region(region) else {
            return;
        };
        self.commit_blur_region(normalized, true);
    }

    fn logical_extent_for(&self, size: Size<i32, Device>, scale: f64) -> Size<CssPx, Css> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let current_size = self.size();
        let matching_current = (current_size.width.0.round() as i32) == size.width
            && (current_size.height.0.round() as i32) == size.height
            && (self.scale_factor() - scale).abs() < 1e-5;
        if matching_current
            && let Some(logical) = *self
                .logical_size
                .lock()
                .expect("the logical size is not poisoned")
        {
            return logical;
        }
        Size::new(
            CssPx((f64::from(size.width.max(1)) / scale) as f32),
            CssPx((f64::from(size.height.max(1)) / scale) as f32),
        )
    }

    fn stage_blur_region_for_present(&self, region: BlurRegion<'_>) {
        let Some(normalized) = self.normalize_blur_region(region) else {
            return;
        };
        *self.staged_blur.lock().expect("the staged blur is not poisoned") = Some(normalized);
    }

    fn clear_staged_blur_region(&self) {
        *self.staged_blur.lock().expect("the staged blur is not poisoned") = None;
        *self
            .pre_presented_blur
            .lock()
            .expect("the pre-presented blur is not poisoned") = None;
    }

    fn finalize_presented_blur(&self) {
        // Fallback for non-wgpu test renderers that do not invoke `pre_present_frame`.
        let staged = self
            .staged_blur
            .lock()
            .expect("the staged blur is not poisoned")
            .take();
        *self
            .pre_presented_blur
            .lock()
            .expect("the pre-presented blur is not poisoned") = None;
        if let Some(normalized) = staged {
            self.commit_staged_blur(normalized);
        }
    }

    fn rollback_unpresented_blur(&self) {
        *self.staged_blur.lock().expect("the staged blur is not poisoned") = None;
        let previous = self
            .pre_presented_blur
            .lock()
            .expect("the pre-presented blur is not poisoned")
            .take();
        if let Some(previous) = previous {
            self.commit_blur_region(previous, false);
        }
    }

    fn apply_idle_blur_region(&self, region: BlurRegion<'_>) {
        *self.staged_blur.lock().expect("the staged blur is not poisoned") = None;
        *self
            .pre_presented_blur
            .lock()
            .expect("the pre-presented blur is not poisoned") = None;
        let Some(normalized) = self.normalize_blur_region(region) else {
            return;
        };
        self.commit_blur_region(normalized, false);
    }

    fn set_shell_input_region(&self, region: &InputRegion) -> Result<(), PlatformError> {
        let log_entry = match region {
            InputRegion::Full => None,
            InputRegion::Empty => Some(Vec::new()),
            InputRegion::Rects(rects) => Some(
                rects
                    .iter()
                    .map(|rect| {
                        Rect::new(
                            Point::new(CssPx(rect.x as f32), CssPx(rect.y as f32)),
                            Size::new(CssPx(rect.width as f32), CssPx(rect.height as f32)),
                        )
                    })
                    .collect(),
            ),
            _ => None,
        };
        self.input_region_log
            .lock()
            .expect("the log is not poisoned")
            .push(log_entry);
        let mut held = self.input_region.lock().expect("the input region is not poisoned");
        if let (InputRegion::Rects(held), InputRegion::Rects(rects)) = (&mut *held, region) {
            held.clone_from(rects);
        } else {
            *held = region.clone();
        }
        Ok(())
    }

    fn stage_shell_input_region(&self, region: Option<&InputRegion>) {
        *self.staged_input.lock().expect("input staging lock poisoned") = region.cloned();
    }

    fn finalize_presented_shell_input(&self) {
        // Offscreen renderers can present without invoking the platform buffer handoff.
        let input = self.staged_input.lock().expect("input staging lock poisoned").take();
        if let Some(input) = input {
            let _ = self.set_shell_input_region(&input);
        }
    }

    fn reconfigure_layer(
        &self,
        placement: &LayerPlacement,
        size: Size<CssPx, Css>,
    ) -> Result<(), PlatformError> {
        let changed = {
            let mut attrs = self
                .requested_attributes
                .lock()
                .expect("the attributes are not poisoned");
            let SurfaceRole::Layer(old) = &attrs.role else {
                return Err(Unsupported.into());
            };
            if old.monitor != placement.monitor {
                return Err(PlatformError::Backend(
                    "moving a layer surface to another output requires reopening it".to_owned(),
                ));
            }
            if old.namespace != placement.namespace {
                return Err(PlatformError::Backend(
                    "changing a layer surface's namespace requires reopening it".to_owned(),
                ));
            }
            // A fixture has no compositor to assign stretched dimensions.
            if [size.width.0, size.height.0]
                .into_iter()
                .any(|axis| !axis.is_finite() || axis <= 0.0)
            {
                return Err(PlatformError::Backend(
                    "offscreen layers require resolved positive dimensions".to_owned(),
                ));
            }
            if old != placement || attrs.size != Some(size) {
                attrs.role = SurfaceRole::Layer(placement.clone());
                attrs.size = Some(size);
                true
            } else {
                false
            }
        };
        if changed {
            self.request_size(size);
            self.request_redraw();
        }
        Ok(())
    }

    fn reconfigure_popup(
        &self,
        placement: &PopupPlacement,
        size: Size<CssPx, Css>,
    ) -> Result<(), PlatformError> {
        self.reconfigure_popup_presentation(placement, size, CssPx(0.0))
    }

    fn reconfigure_popup_presentation(
        &self,
        placement: &PopupPlacement,
        size: Size<CssPx, Css>,
        drawable_height: CssPx,
    ) -> Result<(), PlatformError> {
        if self.popup_dismissed() {
            return Err(Unsupported.into());
        }
        let (visual_i32, _, mut expanded) = placement.expand_visual_size(size)?;
        if drawable_height.0 > size.height.0 {
            expanded = placement.expand_visual_size(Size::new(size.width, drawable_height))?.2;
        }
        let changed = {
            let mut attrs = self
                .requested_attributes
                .lock()
                .expect("the attributes are not poisoned");
            let SurfaceRole::Popup(old) = &attrs.role else {
                return Err(Unsupported.into());
            };
            if old.parent != placement.parent || old.grab != placement.grab {
                return Err(PlatformError::Backend(
                    "changing a pop-up's parent or grab requires reopening it".to_owned(),
                ));
            }
            let visual_size = Size::new(
                CssPx(visual_i32.width as f32),
                CssPx(visual_i32.height as f32),
            );
            if old != placement || attrs.size != Some(visual_size) {
                attrs.role = SurfaceRole::Popup(placement.clone());
                attrs.size = Some(visual_size);
                true
            } else {
                false
            }
        };
        *self.projected_popup_geometry.lock().expect("the geometry is not poisoned") =
            (drawable_height.0 > 0.0).then_some(visual_i32);
        let scale = self.scale_factor();
        let device = Size::new(
            DevicePx((f64::from(expanded.width) * scale).round() as f32),
            DevicePx((f64::from(expanded.height) * scale).round() as f32),
        );
        if changed {
            self.window_geometry_revision.fetch_add(1, Ordering::Release);
        }
        self.set_logical_size(Size::new(CssPx(expanded.width as f32), CssPx(expanded.height as f32)));
        if device != self.size() {
            self.resize(device);
            self.request_redraw();
        }
        Ok(())
    }

    fn popup_dismissed(&self) -> bool {
        self.popup_dismissed.load(Ordering::Acquire)
    }

    fn supports_popup_reposition(&self) -> bool {
        matches!(
            self.requested_attributes
                .lock()
                .expect("the attributes are not poisoned")
                .role,
            SurfaceRole::Popup(_)
        )
    }

    fn set_text_input(&self, state: Option<TextInput>) {
        self.text_input_log
            .lock()
            .expect("the log is not poisoned")
            .push(state);
    }

    fn push_a11y_update(&self, build: &mut dyn FnMut() -> TreeUpdate) {
        if !self.a11y_listener.load(Ordering::Relaxed) {
            return;
        }
        // By default, whatever drives a headless surface is the listener. What it was told is kept
        // rather than discarded: an assertion about the tree is the only one that can tell a
        // channel that carries the document from one that carries nothing.
        let update = build();
        let mut log = self.a11y_log.lock().expect("the log is not poisoned");
        log.push(update);
        drop(log);
        self.a11y_updates.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::OffscreenSurface;
    use zgui_geom::{DevicePx, Size};
    use zgui_platform::{Surface, SurfaceId};

    #[test]
    fn shape_mode_tracks_independent_capabilities_and_normalizes_wire_values() {
        use super::{Arc, AtomicBool, RecordedBlurRegion};
        use crate::Headless;
        use zgui_platform::{BlurRegion, BlurShape, PlatformCx, SurfaceAttributes};

        for ext_first in [false, true] {
            let mut platform = Headless::new();
            let surface = platform.create_surface(&SurfaceAttributes::default()).unwrap();
            let set_ext: fn(&mut Headless, bool) = Headless::set_background_blur_supported;
            let set_shapes: fn(&mut Headless, bool) = Headless::set_blur_shapes_supported;
            let (first, second) = if ext_first { (set_ext, set_shapes) } else { (set_shapes, set_ext) };
            first(&mut platform, true);
            assert!(platform.capabilities().supports_background_blur);
            assert_eq!(surface.prefers_blur_shapes(), !ext_first);
            second(&mut platform, true);
            assert!(surface.prefers_blur_shapes());
            first(&mut platform, false);
            assert!(platform.capabilities().supports_background_blur);
            assert_eq!(surface.prefers_blur_shapes(), ext_first);
            second(&mut platform, false);
            assert!(!platform.capabilities().supports_background_blur);
        }

        let size = Size::new(DevicePx(400.0), DevicePx(400.0));
        let normal = OffscreenSurface::with_blur_shapes(SurfaceId::new(1), size, Arc::new(AtomicBool::new(true)));
        let lock = OffscreenSurface::new_lock(SurfaceId::new(2), size);
        let shape = BlurShape {
            x: -2.83, y: 0.0, width: 8.0, height: 12.0, radii: [-1.0, 3.2, 0.0, 0.0],
            corner_exponent: 2.83, opacity: 0.2,
        };
        let payload = [BlurShape { opacity: 0.001, ..shape }, shape];
        normal.set_blur_region(BlurRegion::Shapes(&payload));
        lock.set_blur_region(BlurRegion::Shapes(&payload));
        let RecordedBlurRegion::Shapes(shapes) = normal.blur_region() else { panic!("no recorded shapes") };
        assert_eq!(shapes, [BlurShape {
            x: -724.0 / 256.0, radii: [0.0, 819.0 / 256.0, 0.0, 0.0],
            corner_exponent: 724.0 / 256.0, opacity: 51.0 / 256.0, ..shape
        }]);
        assert!(!lock.prefers_blur_shapes());
        assert_eq!(lock.blur_region(), RecordedBlurRegion::None);
    }

    /// A surface four hundred pixels square.
    fn surface() -> OffscreenSurface {
        OffscreenSurface::new(
            SurfaceId::new(1),
            Size::new(DevicePx(400.0), DevicePx(400.0)),
        )
    }

    /// An update carrying `nodes` nodes, which is what a frame that moved that many publishes.
    fn update_of(nodes: usize) -> accesskit::TreeUpdate {
        accesskit::TreeUpdate {
            nodes: (0..nodes)
                .map(|n| {
                    (
                        accesskit::NodeId(n as u64),
                        accesskit::Node::new(accesskit::Role::Unknown),
                    )
                })
                .collect(),
            tree: None,
            tree_id: accesskit::TreeId::ROOT,
            focus: accesskit::NodeId(0),
        }
    }

    #[test]
    fn the_accessibility_log_keeps_every_small_update_and_counts_them_all() {
        let surface = surface();
        for _ in 0..1_000 {
            surface.push_a11y_update(&mut || update_of(3));
        }
        assert_eq!(surface.a11y_updates(), 1_000);
        assert_eq!(
            surface.a11y_log().len(),
            1_000,
            "a test replays the sequence from its first update, so small updates are all kept"
        );
        assert_eq!(surface.take_a11y_log().len(), 1_000);
        assert!(surface.a11y_log().is_empty(), "taking the log empties it");
        assert_eq!(
            surface.a11y_updates(),
            1_000,
            "the count is what was published, whatever was taken"
        );
    }

    #[test]
    fn no_listener_builds_no_accessibility_update() {
        let surface = surface();
        surface.set_a11y_listener(false);
        let mut built = 0;
        surface.push_a11y_update(&mut || {
            built += 1;
            update_of(3)
        });
        assert_eq!(built, 0);
        assert_eq!(surface.a11y_updates(), 0);

        surface.set_a11y_listener(true);
        surface.push_a11y_update(&mut || {
            built += 1;
            update_of(3)
        });
        assert_eq!(built, 1, "a listener that arrives gets the next update");
    }

    #[test]
    fn the_accessibility_log_lets_the_oldest_large_updates_go() {
        let surface = surface();
        let each = super::A11Y_LOG_NODES / 4;
        for _ in 0..40 {
            surface.push_a11y_update(&mut || update_of(each));
        }
        let kept = surface.a11y_log();
        assert_eq!(
            kept.len(),
            4,
            "a driver that runs for thousands of frames must not hold a tree per frame"
        );
        assert_eq!(surface.a11y_updates(), 40);
        assert_eq!(
            surface.last_a11y_update().map(|update| update.nodes.len()),
            Some(each)
        );
    }

    #[test]
    fn a_hundred_requests_between_two_frames_are_one_frame() {
        let surface = surface();
        for _ in 0..100 {
            surface.request_redraw();
        }
        assert!(surface.take_pending_redraw());
        assert!(!surface.take_pending_redraw());
        assert_eq!(
            surface.redraws_requested(),
            100,
            "the requests are still counted; it is the frames that coalesce"
        );
    }

    #[test]
    fn an_output_that_says_nothing_about_its_rate_is_told_apart_from_one_that_does() {
        let surface = surface();
        assert_eq!(
            surface.refresh_rate_millihertz(),
            None,
            "a backend that knows no rate must not invent one"
        );
        surface.set_refresh_rate_millihertz(Some(240_000));
        assert_eq!(surface.refresh_rate_millihertz(), Some(240_000));
        surface.set_refresh_rate_millihertz(None);
        assert_eq!(surface.refresh_rate_millihertz(), None);
    }

    #[test]
    fn a_surface_starts_hidden_and_is_shown_only_when_asked() {
        let surface = surface();
        assert!(!surface.is_visible());
        surface.set_visible(true);
        assert!(surface.is_visible());
    }
}
