//! An application driven against the headless platform, with a renderer that draws nowhere.
//!
//! Every stage of the real loop runs: the events are dispatched, the reactive work is flushed, the
//! document is restyled, laid out, painted into a display list and handed to a renderer. The only
//! thing that differs from a window on a screen is that the renderer records rather than drawing —
//! which is exactly the part the parking behaviour does not depend on.

#![allow(dead_code, unreachable_pub)]

pub mod churn;

use std::sync::{Arc, Mutex};

use zgui_atlas::TextureSink;
use zgui_bits::DamageSet;
use zgui_platform::Surface;
use zgui_platform_headless::Harness;
use zgui_render::{
    ExternalTexture, FrameOutcome, MemoryReport, RenderCapabilities, RenderTarget, Renderer,
    TargetPoolReport, TextureHandle,
};
use zgui_runtime::{App, AppError, MAINTENANCE_DELAY, Runtime};
use zgui_scene::Scene;
use zgui_view::{Anchor, BuildCx};

/// Builds an application whose window holds `view`, with the capture renderer under it.
pub fn app<V>(css: &str, view: V) -> Harness<Runtime>
where
    V: FnMut(&mut BuildCx<'_>) -> Box<dyn Anchor> + 'static,
{
    let handler = App::new()
        .with_title("test")
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(capture))
        .into_handler(view)
        .expect("the reactive runtime installs");
    Harness::new(handler)
}

/// The same, with a text engine and a rasteriser behind it.
///
/// The fixed face rather than a real one, deliberately: every number a painting assertion needs —
/// the advance of a cluster, the ascent a glyph is drawn above the baseline, the extent of its
/// pixels — is then computable by hand, so a test can say where a glyph *must* land instead of
/// recording where it happened to.
pub fn app_with_text<V>(css: &str, view: V) -> Harness<Runtime>
where
    V: FnMut(&mut BuildCx<'_>) -> Box<dyn Anchor> + 'static,
{
    Harness::new(text_handler(css, view))
}

/// The same again, over a platform the caller has already configured.
///
/// Anything the application reads *while it opens its window* — the desktop's colour scheme, what
/// monitors there are, what the backend can do — has to be true of the platform before the window
/// exists, and a harness that builds its own platform gives a test nowhere to say so.
pub fn app_with_text_on<V>(
    platform: zgui_platform_headless::Headless,
    css: &str,
    view: V,
) -> Harness<Runtime>
where
    V: FnMut(&mut BuildCx<'_>) -> Box<dyn Anchor> + 'static,
{
    Harness::over(platform, text_handler(css, view))
}

/// The application itself: the fixed face, the rasteriser, and the recording renderer.
///
/// The fixed face rather than a real one, deliberately: every number a painting assertion needs —
/// the advance of a cluster, the ascent a glyph is drawn above the baseline, the extent of its
/// pixels — is then computable by hand, so a test can say where a glyph *must* land instead of
/// recording where it happened to.
fn text_handler<V>(css: &str, view: V) -> Runtime
where
    V: FnMut(&mut BuildCx<'_>) -> Box<dyn Anchor> + 'static,
{
    App::new()
        .with_title("test")
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(capture))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| {
            std::sync::Arc::new(zgui_testkit_scene::MonoRaster::new())
        }))
        .into_handler(view)
        .expect("the reactive runtime installs")
}

/// Runs the idle maintenance wake that the last normal frame armed, if the loop parks on it.
///
/// The parked deadline must be no further than [`MAINTENANCE_DELAY`] away. Reaching it must build
/// no frame and leave no deadline, so a test that then expects a silent loop still catches a spin.
pub fn cross_maintenance(harness: &mut Harness<Runtime>) {
    let Some(deadline) = harness.parked_deadline() else {
        return;
    };
    let wait = deadline.saturating_duration_since(harness.now());
    assert!(
        wait <= MAINTENANCE_DELAY,
        "the loop parks {wait:?} out, later than the maintenance wake"
    );
    harness.advance(wait);
    assert_eq!(harness.pump(), 0, "the maintenance wake built a frame");
    assert_eq!(
        harness.parked_deadline(),
        None,
        "a deadline is still parked after the maintenance wake"
    );
}

/// The first line fragment in the window's layout, with the box it belongs to.
///
/// Read out of the fragment tree rather than assumed, because *where layout said* is the thing a
/// glyph assertion is testing against: a constant would be asserting the test's arithmetic. In the
/// line's own space, which is the space its primitives are pushed in.
pub fn first_line_box(
    window: &zgui_runtime::Window,
) -> zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device> {
    let layout = window.layout().borrow();
    for key in layout.keys() {
        for frag in layout.fragments_of_box(key) {
            let Some(fragment) = layout.fragment(*frag) else {
                continue;
            };
            if matches!(
                fragment.kind,
                zgui_layout::fragment::FragmentKind::Line { .. }
            ) {
                return fragment.border_box;
            }
        }
    }
    panic!("the document produced no line fragment at all");
}

/// [`first_line_box`] in device pixels, through the line's anchor: where a pointer aims at it.
pub fn first_line_on_device(
    window: &zgui_runtime::Window,
) -> zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device> {
    *lines_on_device(window)
        .first()
        .expect("the document produced no line fragment at all")
}

/// [`line_boxes`] in device pixels, through each line's anchor.
pub fn lines_on_device(
    window: &zgui_runtime::Window,
) -> Vec<zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device>> {
    let layout = window.layout().borrow();
    let placements = window.placements();
    let mut found = Vec::new();
    for key in layout.keys() {
        for frag in layout.fragments_of_box(key) {
            let Some(fragment) = layout.fragment(*frag) else {
                continue;
            };
            if matches!(
                fragment.kind,
                zgui_layout::fragment::FragmentKind::Line { .. }
            ) {
                found.push(fragment.on_device(fragment.border_box, &placements));
            }
        }
    }
    found
}

/// A renderer that records the display list instead of drawing it.
pub fn capture(
    _surface: &Arc<dyn Surface>,
    target: RenderTarget,
) -> Result<Box<dyn Renderer>, AppError> {
    let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
    renderer.configure(target);
    Ok(Box::new(renderer))
}

/// Summary of one frame submitted to [`FrameRecorder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawnFrame {
    /// Viewport height in device pixels.
    pub viewport_height: i32,
    /// Number of quad primitives emitted in the display list.
    pub quad_count: usize,
}

/// Recording renderer that wraps [`zgui_testkit_scene::CaptureRenderer`] and logs a [`DrawnFrame`]
/// for every drawn frame.
pub struct FrameRecorder {
    inner: zgui_testkit_scene::CaptureRenderer,
    frames: Option<Arc<Mutex<Vec<DrawnFrame>>>>,
    color_sprites: Option<Arc<Mutex<Vec<Vec<zgui_scene::SpriteTile>>>>>,
    memory: Option<MemoryReport>,
    pool: Option<TargetPoolReport>,
    composed_releases: usize,
    times_out: Option<std::rc::Rc<std::cell::Cell<bool>>>,
}

impl FrameRecorder {
    /// Builds a recorder configured for `target` and writing frame summaries into `frames`.
    pub fn new(target: RenderTarget, frames: Arc<Mutex<Vec<DrawnFrame>>>) -> Self {
        let mut inner = zgui_testkit_scene::CaptureRenderer::new();
        inner.configure(target);
        Self {
            inner,
            frames: Some(frames),
            color_sprites: None,
            memory: None,
            pool: None,
            composed_releases: 0,
            times_out: None,
        }
    }

    /// Builds a renderer configured for `target` that reports fixed GPU memory and target-pool
    /// snapshots for memory-accounting tests.
    pub fn accounting(target: RenderTarget, memory: MemoryReport, pool: TargetPoolReport) -> Self {
        let mut inner = zgui_testkit_scene::CaptureRenderer::new();
        inner.configure(target);
        Self {
            inner,
            frames: None,
            color_sprites: None,
            memory: Some(memory),
            pool: Some(pool),
            composed_releases: 0,
            times_out: None,
        }
    }

    /// Also records the [`zgui_scene::SpriteTile`] list of `scene.primitives.color_sprites` for
    /// each drawn frame.
    #[must_use]
    pub fn with_color_sprites(
        mut self,
        color_sprites: Arc<Mutex<Vec<Vec<zgui_scene::SpriteTile>>>>,
    ) -> Self {
        self.color_sprites = Some(color_sprites);
        self
    }

    /// How many times the runtime asked to release the composed target.
    pub fn composed_releases(&self) -> usize {
        self.composed_releases
    }

    /// Atlas pages that have actually reached the texture sink and not been destroyed.
    pub fn live_atlas_textures(&self) -> usize {
        self.inner.atlas().live_textures()
    }

    /// Simulates acquisition timeout after composing whenever the flag is set.
    pub fn with_timeout(mut self, times_out: std::rc::Rc<std::cell::Cell<bool>>) -> Self {
        self.times_out = Some(times_out);
        self
    }
}

impl Renderer for FrameRecorder {
    fn capabilities(&self) -> RenderCapabilities {
        self.inner.capabilities()
    }

    fn configure(&mut self, target: RenderTarget) {
        self.inner.configure(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.inner.target()
    }

    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self.inner.texture_sink()
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn release_composed_target(&mut self) -> u64 {
        self.composed_releases += 1;
        self.inner.release_composed_target()
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        let mut outcome = self.inner.draw(scene, damage);
        if self.times_out.as_ref().is_some_and(|flag| flag.get()) {
            outcome = FrameOutcome::Skipped(zgui_render::SkipReason::Timeout);
        }
        if let (Some(memory), FrameOutcome::Presented(stats)) = (self.memory, &mut outcome) {
            stats.memory = memory;
        }
        if let Some(frames) = &self.frames {
            frames.lock().expect("frame log lock").push(DrawnFrame {
                viewport_height: scene.viewport().height,
                quad_count: scene.primitives.quads.len(),
            });
        }
        if let Some(color_sprites) = &self.color_sprites {
            color_sprites.lock().expect("color sprite log lock").push(
                scene
                    .primitives
                    .color_sprites
                    .iter()
                    .map(|sprite| sprite.tile)
                    .collect(),
            );
        }
        outcome
    }

    fn register_external(&mut self, texture: ExternalTexture) -> TextureHandle {
        self.inner.register_external(texture)
    }

    fn release_external(&mut self, handle: TextureHandle) {
        self.inner.release_external(handle);
    }

    fn memory(&self) -> MemoryReport {
        self.memory.unwrap_or_else(|| self.inner.memory())
    }

    fn target_pool(&self) -> TargetPoolReport {
        self.pool.unwrap_or_else(|| self.inner.target_pool())
    }
}

/// Replays every accessibility update the window published into the consumer that really reads
/// them, and reads every node the way an assistive technology does.
///
/// The check that cannot be self-satisfied. Applying an update is only half the contract: a
/// consumer resolves an explicit relation with `node_by_id(..).unwrap()` at the moment something
/// *asks* for a name, on a thread this process does not own and cannot catch. So the whole
/// sequence is applied — updates are differences, and a relation into a node sent three frames ago
/// is perfectly valid — and then every node is read.
///
/// The alternative, a hand-written set of "identifiers seen so far", cannot express the failure it
/// exists to catch: nodes *leave* the tree, and a set that only grows reports a relation into a
/// dropped subtree as resolvable.
pub fn replay_a11y(harness: &zgui_platform_headless::Harness<zgui_runtime::Runtime>) {
    /// A change handler that records nothing: the claim is that the updates apply and resolve.
    struct Silent;

    impl accesskit_consumer::TreeChangeHandler for Silent {
        fn node_added(&mut self, _: &accesskit_consumer::Node<'_>) {}
        fn node_updated(
            &mut self,
            _: &accesskit_consumer::Node<'_>,
            _: &accesskit_consumer::Node<'_>,
        ) {
        }
        fn focus_moved(
            &mut self,
            _: Option<&accesskit_consumer::Node<'_>>,
            _: Option<&accesskit_consumer::Node<'_>>,
        ) {
        }
        fn node_removed(&mut self, _: &accesskit_consumer::Node<'_>) {}
    }

    fn read(node: accesskit_consumer::Node<'_>) {
        // The two accessors that resolve a relation without checking it, and therefore the two an
        // update carrying a dangling identifier crashes in.
        let _ = node.label();
        let _ = node.controls().count();
        for child in node.children() {
            read(child);
        }
    }

    let log = harness
        .platform()
        .offscreens()
        .first()
        .expect("a surface was created")
        .a11y_log();
    let mut updates = log.into_iter();
    let first = updates
        .next()
        .expect("the window published an accessibility update");
    let mut tree = accesskit_consumer::Tree::new(first, true);
    read(tree.state().root());
    for update in updates {
        tree.update_and_process_changes(update, &mut Silent);
        read(tree.state().root());
    }
}

/// A consumer's copy of the tree, built from every update the window's surface was handed.
///
/// What an assistive technology holds after applying the whole sequence, which is the thing a
/// claim about where a node *is* has to be checked against: a rectangle is stated relative to the
/// nearest transform above it, and only the consumer composes them.
pub fn a11y_tree(
    harness: &zgui_platform_headless::Harness<zgui_runtime::Runtime>,
) -> accesskit_consumer::Tree {
    struct Silent;
    impl accesskit_consumer::TreeChangeHandler for Silent {
        fn node_added(&mut self, _: &accesskit_consumer::Node<'_>) {}
        fn node_updated(
            &mut self,
            _: &accesskit_consumer::Node<'_>,
            _: &accesskit_consumer::Node<'_>,
        ) {
        }
        fn focus_moved(
            &mut self,
            _: Option<&accesskit_consumer::Node<'_>>,
            _: Option<&accesskit_consumer::Node<'_>>,
        ) {
        }
        fn node_removed(&mut self, _: &accesskit_consumer::Node<'_>) {}
    }
    let log = harness
        .platform()
        .offscreens()
        .first()
        .expect("a surface was created")
        .a11y_log();
    let mut updates = log.into_iter();
    let first = updates
        .next()
        .expect("the window published an accessibility update");
    let mut tree = accesskit_consumer::Tree::new(first, true);
    for update in updates {
        tree.update_and_process_changes(update, &mut Silent);
    }
    tree
}

/// Every line fragment in the window's layout, in the order the tree reports them.
///
/// The plural of [`first_line_box`]: a fixture that wraps has a line box per line, and where the
/// *later* ones sit is what a fractional line height decides.
pub fn line_boxes(
    window: &zgui_runtime::Window,
) -> Vec<zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device>> {
    let layout = window.layout().borrow();
    let mut found = Vec::new();
    for key in layout.keys() {
        for frag in layout.fragments_of_box(key) {
            let Some(fragment) = layout.fragment(*frag) else {
                continue;
            };
            if matches!(
                fragment.kind,
                zgui_layout::fragment::FragmentKind::Line { .. }
            ) {
                found.push(fragment.border_box);
            }
        }
    }
    found
}
