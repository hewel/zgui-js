//! Whether the content a scroll brings into a port is in the frame that brought it in.
//!
//! # Why an inner port and not the window
//!
//! A window's own scroller has the viewport for a port, so everything outside it is outside the
//! surface as well: the frame cuts its damage to the surface before anything reads it, the emit
//! walk never enters what is out of view, and a row arriving from below arrives with nothing said
//! about it. A port that is a *box on the page* is the other case. Its rows are out of the port and
//! squarely on the surface, so a scroll damages them, the walk enters them on every frame while
//! they paint nothing at all, and whatever it concludes about them down there travels with them
//! into view.
//!
//! # How a frame is asked what it drew
//!
//! Each row is filled with a colour no other row uses — the green channel is the row's index — so a
//! frame's display list can be asked which rows it holds without knowing a single fragment name.
//! The renderer draws nothing and keeps the quads.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use zgui_bits::DamageSet;
use zgui_geom::{Css, CssPx, Point};
use zgui_platform::{Surface, SurfaceEvent};
use zgui_render::{
    ExternalTexture, FrameOutcome, MemoryReport, RenderCapabilities, RenderTarget, Renderer,
    TextureHandle,
};
use zgui_runtime::{App, AppError, Runtime};
use zgui_scene::Scene;
use zgui_view::BuildCx;
use zgui_vocab::{Modifiers, ScrollDelta, ScrollPhase, Timestamp, WheelEvent};

/// One frame of the surface's refresh rate, rounded up past the deadline the park installs.
const FRAME: std::time::Duration = std::time::Duration::from_millis(20);

/// How many rows the list holds.
const ROWS: usize = 24;

/// How tall one row is, in CSS pixels.
const ROW: f32 = 20.0;

/// How tall the port is, in CSS pixels. Six rows fit; eighteen do not.
const PORT: f32 = 120.0;

/// What one frame put in its display list.
#[derive(Debug, Clone)]
struct Drawn {
    /// Every quad's top, height and green channel, which is what names its row.
    quads: Vec<(f32, f32, u8)>,
    /// Whether the frame damaged nothing, so its walk emitted nothing and nothing on the screen
    /// changed.
    undamaged: bool,
}

impl Drawn {
    /// The rows this frame drew, by index.
    fn rows(&self) -> Vec<usize> {
        let mut held: Vec<usize> = self
            .quads
            .iter()
            .filter(|(_, height, _)| (*height - ROW).abs() < 0.5)
            .map(|(_, _, green)| *green as usize)
            .filter(|row| *row < ROWS)
            .collect();
        held.sort_unstable();
        held.dedup();
        held
    }
}

/// The frames, in the order they were drawn.
type Log = Rc<RefCell<Vec<Drawn>>>;

/// A renderer that records each frame's quads and draws nothing.
struct Recorder {
    /// Where the frames go.
    log: Log,
    /// The surface it was pointed at.
    target: Option<RenderTarget>,
    /// Tiles go to plain memory, so the upload path still runs.
    atlas: zgui_atlas::MemorySink,
}

impl Renderer for Recorder {
    fn capabilities(&self) -> RenderCapabilities {
        RenderCapabilities::MINIMAL
    }

    fn configure(&mut self, target: RenderTarget) {
        self.target = Some(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.target
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        self.log.borrow_mut().push(Drawn {
            quads: scene
                .primitives
                .quads
                .iter()
                .filter_map(|quad| {
                    let color = match scene.paints.get(quad.fill.id()?) {
                        Some(zgui_scene::Paint::Solid(color)) => *color,
                        _ => return None,
                    };
                    let green = (color.components()[1] * 255.0).round() as u8;
                    Some((quad.bounds[1], quad.bounds[3], green))
                })
                .collect(),
            undamaged: damage.is_empty(),
        });
        FrameOutcome::Presented(zgui_render::FrameStats {
            vector_passes: 0,
            draw_calls: 0,
            damage_px: 0,
            bytes_uploaded: 0,
            memory: MemoryReport::ZERO,
        })
    }

    fn register_external(&mut self, _texture: ExternalTexture) -> TextureHandle {
        TextureHandle(0)
    }

    fn release_external(&mut self, _handle: TextureHandle) {}

    fn memory(&self) -> MemoryReport {
        MemoryReport::ZERO
    }

    fn texture_sink(&mut self) -> &mut dyn zgui_atlas::TextureSink {
        &mut self.atlas
    }
}

/// A stylesheet giving every row a green channel equal to its index.
fn sheet() -> String {
    let mut css = format!(
        "root {{ display: block; width: 400px; height: 300px }}
         .port {{ display: block; width: 400px; height: {PORT}px; overflow: scroll }}
         .row {{ display: block; width: 400px; height: {ROW}px }}
        "
    );
    for row in 0..ROWS {
        css.push_str(&format!(
            ".r{row} {{ background-color: rgb(10, {row}, 10) }}\n"
        ));
    }
    css
}

/// A window holding one scroll port, smaller than the window, with [`ROWS`] coloured rows in it.
fn listing(log: &Log) -> zgui_platform_headless::Harness<Runtime> {
    let factory = Rc::clone(log);
    let css: &'static str = Box::leak(sheet().into_boxed_str());
    let handler = App::new()
        .with_title("arrival")
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(
            move |_surface: &Arc<dyn Surface>, target: RenderTarget| {
                let mut renderer = Recorder {
                    log: Rc::clone(&factory),
                    target: None,
                    atlas: zgui_atlas::MemorySink::default(),
                };
                renderer.configure(target);
                Ok::<Box<dyn Renderer>, AppError>(Box::new(renderer))
            },
        ))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            use zgui_view::{IntoView, View};
            let mut port = zgui_elements::column().class("port");
            for row in 0..ROWS {
                port = port.child(
                    zgui_elements::column()
                        .class("row")
                        .class(Box::leak(format!("r{row}").into_boxed_str()) as &'static str),
                );
            }
            Box::new(
                zgui_elements::column()
                    .class("root")
                    .child(port)
                    .into_view()
                    .build(cx),
            )
        })
        .expect("the reactive runtime installs");
    zgui_platform_headless::Harness::new(handler)
}

/// Turns the wheel `lines` lines over the port, without waiting for the glide to finish.
fn wheel(harness: &mut zgui_platform_headless::Harness<Runtime>, lines: f32) {
    harness.deliver_to_first(SurfaceEvent::Wheel {
        event: WheelEvent {
            id: zgui_vocab::PointerId::MOUSE,
            kind: zgui_vocab::PointerKind::Mouse,
            position: Point::<CssPx, Css>::new(CssPx(200.0), CssPx(60.0)),
            delta: ScrollDelta::Lines { x: 0.0, y: lines },
            phase: ScrollPhase::Discrete,
        },
        modifiers: Modifiers::NONE,
        timestamp: Timestamp::ORIGIN,
    });
}

/// The top edge of the first row, in device pixels, which is where the whole list is.
///
/// Read off the fragments rather than off the scroll offset, because what the assertion is about is
/// where the rows were drawn and the offset is one input to that.
fn first_row_top(harness: &zgui_platform_headless::Harness<Runtime>) -> f32 {
    let window = harness.app().windows().first().expect("one window");
    let layout = window.layout().borrow();
    let mut top: Option<f32> = None;
    for key in layout.keys() {
        for frag in layout.fragments_of_box(key) {
            let Some(fragment) = layout.fragment(*frag) else {
                continue;
            };
            if matches!(fragment.kind, zgui_layout::FragmentKind::Scrollbar { .. }) {
                continue;
            }
            let border = fragment.on_device(fragment.border_box, &window.placements());
            if (border.size.height.0 - ROW).abs() > 0.5 {
                continue;
            }
            top = Some(match top {
                Some(held) => held.min(border.origin.y.0),
                None => border.origin.y.0,
            });
        }
    }
    top.expect("the rows were laid out")
}

/// Every row lying wholly inside the port, given where the first one is.
fn covered(top: f32) -> Vec<usize> {
    (0..ROWS)
        .filter(|row| {
            let at = top + ROW * *row as f32;
            at >= -0.01 && at + ROW <= PORT + 0.01
        })
        .collect()
}

/// A row that scrolls into the port is drawn by the frame that brought it there.
///
/// The port is scrolled one detent at a time, and after every frame the rows the display list holds
/// are compared against the rows the port's own rectangle now covers. A row wholly inside the port
/// and absent from the frame is a hole on the screen: the scroll damaged the whole port, so nothing
/// downstream is going to draw it either.
#[test]
fn a_row_scrolled_into_a_port_is_in_the_frame_that_brought_it_in() {
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut harness = listing(&log);
    harness.settle(8);
    let mounted = covered(first_row_top(&harness));
    log.borrow_mut().clear();

    let mut arrived: Vec<usize> = Vec::new();
    let mut frames = 0_u32;
    for _ in 0..6 {
        wheel(&mut harness, 1.0);
        for _ in 0..10 {
            let before = log.borrow().len();
            harness.advance(FRAME);
            harness.pump();
            if log.borrow().len() == before {
                continue;
            }
            // The last steps of a smooth scroll can move the port by less than a device pixel,
            // and a frame that damaged nothing keeps every pixel of the frame before it.
            let last = log.borrow().last().expect("a frame was drawn").clone();
            if last.undamaged {
                continue;
            }
            frames += 1;
            let top = first_row_top(&harness);
            let want = covered(top);
            let drawn = last.rows();
            let missing: Vec<usize> = want
                .iter()
                .copied()
                .filter(|row| !drawn.contains(row))
                .collect();
            assert!(
                missing.is_empty(),
                "rows {missing:?} lie wholly inside the port with its first row at {top} and the \
                 frame that scrolled them there drew {drawn:?}"
            );
            for row in want {
                if !mounted.contains(&row) && !arrived.contains(&row) {
                    arrived.push(row);
                }
            }
        }
    }

    // The control. Every assertion above is vacuous over a port that never moved, and a port whose
    // rows were all on the screen when it opened asks nothing at all: what is under test is the
    // record a row acquires while it is hidden, so a row that was never hidden is not a witness.
    assert!(frames > 0, "the port drew no frames at all");
    assert!(
        arrived.len() >= 6,
        "only {arrived:?} arrived from outside the port, over {frames} frames, and rows \
         {mounted:?} were already in it when it opened"
    );
}

const RED_PNG: &[u8] = include_bytes!("fixtures/red2x2.png");

#[derive(Clone)]
struct RecordedImage {
    source: String,
    state: zgui_runtime::ImageState,
    visible: bool,
    uploaded: bool,
}

#[derive(Default)]
struct DemandProbe {
    frames: RefCell<Vec<(zgui_runtime::FramePhaseTimings, Vec<RecordedImage>)>>,
}

impl zgui_runtime::FrameProbe for DemandProbe {
    fn frame_ended(&self, window: &zgui_runtime::Window) {
        let Some(completed) = window.completed_frame() else {
            return;
        };
        let resources = window
            .image_resources()
            .resources
            .into_iter()
            .map(|r| RecordedImage {
                source: r.source,
                state: r.state,
                visible: r.visible,
                uploaded: r.uploaded,
            })
            .collect();
        self.frames.borrow_mut().push((completed.phases, resources));
    }
}

fn recorder_factory(
    log: &Log,
) -> Box<dyn FnMut(&Arc<dyn Surface>, RenderTarget) -> Result<Box<dyn Renderer>, AppError>> {
    let factory = Rc::clone(log);
    Box::new(move |_surface: &Arc<dyn Surface>, target: RenderTarget| {
        let mut renderer = Recorder {
            log: Rc::clone(&factory),
            target: None,
            atlas: zgui_atlas::MemorySink::default(),
        };
        renderer.configure(target);
        Ok(Box::new(renderer))
    })
}

fn drain_image_barrier(harness: &mut zgui_platform_headless::Harness<Runtime>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ready = harness.app_mut().windows_mut()[0].poll_image_barrier();
        harness.settle(8);
        let all_settled = harness.app().windows()[0]
            .image_resources()
            .resources
            .iter()
            .all(|r| {
                r.attached_variant.is_some()
                    && (!r.visible || r.state == zgui_runtime::ImageState::Ready)
            });
        if ready && all_settled {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "strict image barrier did not settle: {:?}",
            harness.app().windows()[0].image_resources().resources
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn app_builder(title: &str, css: &'static str, probe: &Rc<DemandProbe>, log: &Log) -> App {
    App::new()
        .with_title(title)
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_probe(Rc::clone(probe) as Rc<dyn zgui_runtime::FrameProbe>)
        .with_renderer(recorder_factory(log))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
}

#[test]
fn image_demand_dirty_gate_skips_idle_and_unchanged_second_pass_while_honoring_mid_frame_updates() {
    use std::cell::Cell;
    use zgui_interned::{AttrName, ClassName, ElementName};
    use zgui_runtime::{ImageBlobs, ImagePolicy, ImageState};
    use zgui_view::{Dom, IntoView, NodeRef, View};
    use zgui_vocab::TransformOverride;

    // 1. Image-free document steady frame has 0 demand scans and 0 second-pass scans.
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let box_ref = NodeRef::new();
        let box_ref_build = box_ref;
        let handler = app_builder(
            "idle",
            "root { display: block; width: 400px; height: 300px } .b { width: 20px; height: 20px } .alt { width: 40px; height: 20px }",
            &probe,
            &log,
        )
            .into_handler(move |cx: &mut BuildCx<'_>| {
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(zgui_elements::column().class("b").node_ref(box_ref_build))
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        probe.frames.borrow_mut().clear();

        let box_id = box_ref.get_untracked().expect("box mounted");
        let window = &harness.app().windows()[0];
        window
            .dom()
            .toggle_class(box_id, ClassName::new("alt"), true);
        window.surface().request_redraw();
        harness.settle(8);

        let seen = probe.frames.borrow();
        assert!(!seen.is_empty(), "expected a frame after mutating box");
        for (phases, _) in seen.iter() {
            assert_eq!(phases.image_demand_scans, 0);
            assert_eq!(phases.image_second_pass_scans, 0);
            assert_eq!(phases.image_demand_nodes_scanned, 0);
            assert_eq!(phases.image_decodes_kicked, 0);
            assert_eq!(phases.image_probes_kicked, 0);
        }
    }

    // 2. Static <image> with unrelated box update runs 1 demand scan and skips the second pass.
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let other_ref = NodeRef::new();
        let other_ref_build = other_ref;
        let policy = ImagePolicy::package_only([("red.png".to_owned(), Arc::from(RED_PNG))]);
        let handler = app_builder(
            "static-image",
            "root { display: block; width: 400px; height: 300px } .pic { width: 20px; height: 20px } .other { width: 10px; height: 10px } .alt { width: 30px }",
            &probe,
            &log,
        )
        .with_image_policy(policy)
            .into_handler(move |cx: &mut BuildCx<'_>| {
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(zgui_elements::image().class("pic").src(Some("red.png".to_owned())))
                        .child(zgui_elements::column().class("other").node_ref(other_ref_build))
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        drain_image_barrier(&mut harness);

        let (total_probes, total_decodes) = probe.frames.borrow().iter().fold((0u32, 0u32), |(p, d), (ph, _)| {
            (p + ph.image_probes_kicked, d + ph.image_decodes_kicked)
        });
        assert_eq!(total_probes, 1, "initial load kicks exactly one probe");
        assert_eq!(total_decodes, 1, "initial load kicks exactly one decode");

        probe.frames.borrow_mut().clear();
        let other_id = other_ref.get_untracked().expect("other box mounted");
        let window = &harness.app().windows()[0];
        window
            .dom()
            .toggle_class(other_id, ClassName::new("alt"), true);
        window.surface().request_redraw();
        harness.settle(8);

        let seen = probe.frames.borrow();
        assert!(!seen.is_empty());
        for (phases, _) in seen.iter() {
            assert_eq!(phases.image_demand_scans, 1);
            assert_eq!(phases.image_second_pass_scans, 0);
            assert_eq!(phases.image_demand_nodes_scanned, 1);
            assert_eq!(phases.image_decodes_kicked, 0);
            assert_eq!(phases.image_probes_kicked, 0);
        }
    }

    // 3. Mid-frame scroll listener mounting new <image> rows triggers the second pass and
    //    attaches/kicks in the same frame with zero blank frames.
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let blobs = ImageBlobs::new(11);
        let existing_uri = blobs
            .register_raw_rgba(2, 2, Arc::from([255u8, 0, 0, 255].repeat(4)), true)
            .unwrap();
        let late_raw_uri = blobs
            .register_raw_rgba(2, 2, Arc::from([0u8, 0, 255, 255].repeat(4)), true)
            .unwrap();
        let policy = ImagePolicy::package_assets([("late.png".to_owned(), Arc::from(RED_PNG))])
            .with_blobs(blobs);
        let existing_build = existing_uri.clone();
        let late_raw_build = late_raw_uri.clone();
        let existing_ref = NodeRef::new();
        let existing_ref_build = existing_ref;
        let mounted_late = Rc::new(Cell::new(false));
        let mounted_late_cb = Rc::clone(&mounted_late);
        let css: &'static str = Box::leak(
            format!(
                "{}\n.pic {{ display: block; width: 20px; height: 20px }}\n",
                sheet()
            )
            .into_boxed_str(),
        );
        let handler = app_builder("scroll-mount", css, &probe, &log)
            .with_image_policy(policy)
            .into_handler(move |cx: &mut BuildCx<'_>| {
                let dom = cx.dom().clone();
                let mounted_late_cb = Rc::clone(&mounted_late_cb);
                let late_raw_build = late_raw_build.clone();
                let mut port = zgui_elements::column().class("port").on(
                    zgui_view::events::SCROLL,
                    move |ev: &mut zgui_view::EventCx<'_, _>| {
                        if mounted_late_cb.replace(true) {
                            return;
                        }
                        let anchor = existing_ref_build.get_untracked();
                        let raw_img = dom.create_element(ElementName::new("image"));
                        dom.set_classes(raw_img, &[ClassName::new("pic")]);
                        dom.set_attribute(raw_img, AttrName::new("src"), Some(&late_raw_build));
                        dom.insert(ev.target, raw_img, anchor);

                        let png_img = dom.create_element(ElementName::new("image"));
                        dom.set_classes(png_img, &[ClassName::new("pic")]);
                        dom.set_attribute(png_img, AttrName::new("src"), Some("late.png"));
                        dom.insert(ev.target, png_img, anchor);
                    },
                );
                port = port.child(
                    zgui_elements::image()
                        .class("pic")
                        .src(Some(existing_build.clone()))
                        .node_ref(existing_ref_build),
                );
                for row in 0..ROWS {
                    port = port.child(zgui_elements::column().class("row").class(
                        Box::leak(format!("r{row}").into_boxed_str()) as &'static str,
                    ));
                }
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(port)
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        probe.frames.borrow_mut().clear();

        wheel(&mut harness, 1.0);
        for _ in 0..6 {
            harness.advance(FRAME);
            harness.pump();
            if mounted_late.get() {
                break;
            }
        }

        assert!(mounted_late.get(), "scroll listener should have fired");
        let seen = probe.frames.borrow();
        let (phases, resources) = seen
            .iter()
            .find(|(ph, _)| ph.image_second_pass_scans == 1)
            .expect("mid-frame mount must execute second-pass observe_demand");
        assert_eq!(phases.image_demand_scans, 2);
        assert_eq!(phases.image_second_pass_scans, 1);
        assert_eq!(
            phases.image_demand_nodes_scanned, 4,
            "1 live node in pass 1 + 3 live nodes in pass 2"
        );
        assert_eq!(phases.image_probes_kicked, 1, "late.png probe kicked same frame");
        assert_eq!(
            phases.image_decodes_kicked, 1,
            "late.png decode kicked same frame"
        );
        let raw_entry = resources
            .iter()
            .find(|r| r.source == late_raw_uri)
            .expect("late RawRgba image tracked in same frame");
        assert_eq!(
            raw_entry.state,
            ImageState::Ready,
            "late RawRgba attaches and uploads in the same frame with zero blank frames"
        );
        assert!(raw_entry.uploaded);
    }

    // 4a. Mid-frame opacity change (0 -> 1) triggers pass #2 AND preserves layout-driven decode
    //     while opacity: 0 (no blank-frame pop on fade-in).
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let img_ref = NodeRef::new();
        let img_ref_build = img_ref;
        let revealed = Rc::new(Cell::new(false));
        let revealed_cb = Rc::clone(&revealed);
        let policy = ImagePolicy::package_only([("hidden.png".to_owned(), Arc::from(RED_PNG))]);
        let css: &'static str = Box::leak(
            format!(
                "{}\n.hidden-pic {{ display: block; width: 20px; height: 20px; opacity: 0 }}\n",
                sheet()
            )
            .into_boxed_str(),
        );
        let handler = app_builder("scroll-opacity", css, &probe, &log)
            .with_image_policy(policy)
            .into_handler(move |cx: &mut BuildCx<'_>| {
                let dom = cx.dom().clone();
                let revealed_cb = Rc::clone(&revealed_cb);
                let mut port = zgui_elements::column().class("port").on(
                    zgui_view::events::SCROLL,
                    move |_ev: &mut zgui_view::EventCx<'_, _>| {
                        if revealed_cb.replace(true) {
                            return;
                        }
                        let img_id = img_ref_build.get_untracked().expect("image mounted");
                        dom.set_style_property(img_id, "opacity", Some("1"));
                    },
                );
                port = port.child(
                    zgui_elements::image()
                        .class("hidden-pic")
                        .src(Some("hidden.png".to_owned()))
                        .node_ref(img_ref_build),
                );
                for row in 0..ROWS {
                    port = port.child(zgui_elements::column().class("row").class(
                        Box::leak(format!("r{row}").into_boxed_str()) as &'static str,
                    ));
                }
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(port)
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        drain_image_barrier(&mut harness);

        // Before reveal: opacity: 0 marks `visible == false`, yet layout demand still probed
        // intrinsic size and pre-decoded the pixels (so fade-in never flashes blank).
        let before_res = &harness.app().windows()[0].image_resources().resources[0];
        assert!(!before_res.visible);
        assert_eq!(before_res.requested_variant, Some(2));
        assert!(before_res.attached_variant.is_some());
        assert!(
            harness.app().windows()[0]
                .memory_snapshot()
                .images
                .decoded
                .resident_bytes
                > 0
        );

        probe.frames.borrow_mut().clear();
        wheel(&mut harness, 1.0);
        for _ in 0..6 {
            harness.advance(FRAME);
            harness.pump();
            if revealed.get() {
                break;
            }
        }

        assert!(revealed.get());
        let seen = probe.frames.borrow();
        let (phases, resources) = seen
            .iter()
            .find(|(ph, _)| ph.image_second_pass_scans == 1)
            .expect("mid-frame opacity change must trigger second-pass observe_demand");
        assert_eq!(phases.image_demand_scans, 2);
        assert!(
            resources
                .iter()
                .any(|r| r.source == "hidden.png" && r.visible && r.uploaded && r.state == ImageState::Ready),
            "second-pass scan updates visibility to true and uploads pre-decoded pixels in the same frame"
        );
    }

    // 4b. Mid-frame imperative set_transform_override (fast path) publishes placements and
    //     updates `visible` in pass #2 via scene.spatial.writes() without an extra layout pass.
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let blobs = ImageBlobs::new(12);
        let uri = blobs
            .register_raw_rgba(2, 2, Arc::from([255u8, 0, 0, 255].repeat(4)), true)
            .unwrap();
        let uri_build = uri.clone();
        let img_ref = NodeRef::new();
        let img_ref_build = img_ref;
        let transformed = Rc::new(Cell::new(false));
        let transformed_cb = Rc::clone(&transformed);
        let policy = ImagePolicy::package_assets([]).with_blobs(blobs);
        let css: &'static str = Box::leak(
            format!(
                "{}\n.pic {{ display: block; width: 20px; height: 20px }}\n",
                sheet()
            )
            .into_boxed_str(),
        );
        let handler = app_builder("scroll-transform-fast", css, &probe, &log)
            .with_image_policy(policy)
            .into_handler(move |cx: &mut BuildCx<'_>| {
                let dom = cx.dom().clone();
                let transformed_cb = Rc::clone(&transformed_cb);
                let mut port = zgui_elements::column().class("port").on(
                    zgui_view::events::SCROLL,
                    move |_ev: &mut zgui_view::EventCx<'_, _>| {
                        if transformed_cb.replace(true) {
                            return;
                        }
                        let img_id = img_ref_build.get_untracked().expect("image mounted");
                        dom.set_transform_override(img_id, TransformOverride::new(0.0, 0.0, 1.0));
                    },
                );
                port = port.child(
                    zgui_elements::image()
                        .class("pic")
                        .src(Some(uri_build.clone()))
                        .node_ref(img_ref_build),
                );
                for row in 0..ROWS {
                    port = port.child(zgui_elements::column().class("row").class(
                        Box::leak(format!("r{row}").into_boxed_str()) as &'static str,
                    ));
                }
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(port)
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        // Establish the node's spatial slot + unbounded travel while translated outside the
        // 400x120 scrollport so subsequent transform overrides take the relayout-free fast path.
        let img_id = img_ref.get_untracked().expect("image mounted");
        {
            let window = &harness.app().windows()[0];
            window
                .dom()
                .set_transform_override(img_id, TransformOverride::new(500.0, 0.0, 1.0));
            window.surface().request_redraw();
        }
        harness.settle(8);
        let before_res = &harness.app().windows()[0].image_resources().resources[0];
        assert!(
            !before_res.visible,
            "image translated past the right edge of the scrollport must start invisible"
        );
        probe.frames.borrow_mut().clear();

        wheel(&mut harness, 1.0);
        for _ in 0..6 {
            harness.advance(FRAME);
            harness.pump();
            if transformed.get() {
                break;
            }
        }

        assert!(transformed.get());
        let seen = probe.frames.borrow();
        let (phases, resources) = seen
            .iter()
            .find(|(ph, _)| ph.image_second_pass_scans == 1)
            .expect("imperative transform override must trigger second-pass observe_demand");
        assert_eq!(phases.image_demand_scans, 2);
        assert_eq!(
            phases.relaid_out_passes + phases.held_layout_passes,
            1,
            "fast-path transform override skips a second layout pass and trips the spatial.writes() gate"
        );
        assert!(
            resources.iter().any(|r| r.source == uri && r.visible),
            "fast-path transform override must publish placements so pass #2 updates r.visible to true"
        );
    }

    // 4c. Mid-frame first imperative set_transform_override (slow path without prior SpatialId /
    //     unbounded travel) marks Dirty::REFRAGMENT, triggers pass #2 layout, and updates `visible`.
    {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let probe = Rc::new(DemandProbe::default());
        let blobs = ImageBlobs::new(13);
        let uri = blobs
            .register_raw_rgba(2, 2, Arc::from([0u8, 255, 0, 255].repeat(4)), true)
            .unwrap();
        let uri_build = uri.clone();
        let img_ref = NodeRef::new();
        let img_ref_build = img_ref;
        let transformed = Rc::new(Cell::new(false));
        let transformed_cb = Rc::clone(&transformed);
        let policy = ImagePolicy::package_assets([]).with_blobs(blobs);
        let css: &'static str = Box::leak(
            format!(
                "{}\n.pic {{ display: block; width: 20px; height: 20px }}\n",
                sheet()
            )
            .into_boxed_str(),
        );
        let handler = app_builder("scroll-transform-slow", css, &probe, &log)
            .with_image_policy(policy)
            .into_handler(move |cx: &mut BuildCx<'_>| {
                let dom = cx.dom().clone();
                let transformed_cb = Rc::clone(&transformed_cb);
                let mut port = zgui_elements::column().class("port").on(
                    zgui_view::events::SCROLL,
                    move |_ev: &mut zgui_view::EventCx<'_, _>| {
                        if transformed_cb.replace(true) {
                            return;
                        }
                        let img_id = img_ref_build.get_untracked().expect("image mounted");
                        dom.set_transform_override(img_id, TransformOverride::new(500.0, 0.0, 1.0));
                    },
                );
                port = port.child(
                    zgui_elements::image()
                        .class("pic")
                        .src(Some(uri_build.clone()))
                        .node_ref(img_ref_build),
                );
                for row in 0..ROWS {
                    port = port.child(zgui_elements::column().class("row").class(
                        Box::leak(format!("r{row}").into_boxed_str()) as &'static str,
                    ));
                }
                Box::new(
                    zgui_elements::column()
                        .class("root")
                        .child(port)
                        .into_view()
                        .build(cx),
                )
            })
            .expect("runtime installs");
        let mut harness = zgui_platform_headless::Harness::new(handler);
        harness.settle(8);
        let before_res = &harness.app().windows()[0].image_resources().resources[0];
        assert!(
            before_res.visible,
            "image inside scrollport must start visible before first transform override"
        );
        probe.frames.borrow_mut().clear();

        wheel(&mut harness, 1.0);
        for _ in 0..6 {
            harness.advance(FRAME);
            harness.pump();
            if transformed.get() {
                break;
            }
        }

        assert!(transformed.get());
        let seen = probe.frames.borrow();
        let (phases, resources) = seen
            .iter()
            .find(|(ph, _)| ph.image_second_pass_scans == 1)
            .expect("slow-path transform override must trigger pass #2 layout and observe_demand");
        assert_eq!(phases.image_demand_scans, 2);
        assert_eq!(
            phases.relaid_out_passes + phases.held_layout_passes,
            2,
            "first transform override without SpatialId must re-enter lay_out() via Dirty::REFRAGMENT"
        );
        assert!(
            resources.iter().any(|r| r.source == uri && !r.visible),
            "slow-path transform override must update r.visible to false in pass #2"
        );
    }
}
