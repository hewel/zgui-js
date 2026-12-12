//! An `image` element, from `src` to a laid-out picture, through the real frame loop.
//!
//! This is the wiring test the loader exists for: the view writes `src`, the attribute hook
//! queues it, a settle kicks the decode onto the blocking pool, the completion wakes the loop,
//! the next settle files the intrinsic and attaches the texels, and layout gives the box the
//! picture's natural size. Nothing here reaches into the loader — every assertion is against
//! what a user of the framework can observe: the fragment tree and the budget report.

mod support;

use web_time::{Duration, Instant};

use zgui_platform_headless::Harness;
use zgui_runtime::budget::CacheId;
use zgui_runtime::Runtime;
use zgui_view::{BuildCx, IntoView, View};

/// The fixture picture: two by two, opaque red, and — the part layout shows — 2×2 CSS pixels.
const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/red2x2.png");

/// No author sizing on the image at all: its size *is* the assertion. The element keeps its
/// vocabulary default — an inline block — which is what shrink-fits to the natural size.
const CSS: &str = "root { display: block; width: 400px; height: 300px }";

/// A window holding one image element pointed at `src`.
///
/// With a real (deterministic) text engine behind it, and that is load-bearing: an inline-block
/// image is placed by the line it sits on, and a window with no shaper breaks no lines.
fn window(src: String) -> Harness<Runtime> {
    support::app_with_text(CSS, move |cx: &mut BuildCx<'_>| {
        Box::new(
            zgui_elements::r#box()
                .class("root")
                .child(zgui_elements::image().src(Some(src.clone())))
                .into_view()
                .build(cx),
        )
    })
}

/// The border box of the image element's fragment, if it has one yet.
fn image_box(window: &zgui_runtime::Window) -> Option<(f32, f32)> {
    let document = window.document().borrow();
    let layout = window.layout().borrow();
    for key in layout.keys() {
        let node = layout.node(key);
        let Some(source) = node.source else {
            continue;
        };
        let Some(index) = document.store().index_of(source) else {
            continue;
        };
        if document.store().core(index).local_name().as_str() != "image" {
            continue;
        }
        let fragment = layout.fragments_of_box(key).first()?;
        let fragment = layout.fragment(*fragment)?;
        return Some((
            fragment.border_box.size.width.0,
            fragment.border_box.size.height.0,
        ));
    }
    None
}

/// Pumps the loop until the decode has landed and layout shows it, or fails loudly.
///
/// The probe and the decode run on real threads, so the loop legitimately parks while either is
/// in flight; what ends the wait is each completion's wake. Two conditions rather than one
/// because they land separately: the *probe* is what sizes the box, and the *decode* is what
/// fills the loader. The polling sleep is the test waiting on threads it does not own, not the
/// framework needing to be polled.
fn settle_until_shown(app: &mut Harness<Runtime>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.settle(64);
        let shown = {
            let window = &mut app.app_mut().windows_mut()[0];
            let sized = image_box(window) == Some((2.0, 2.0));
            let decoded = window
                .budget_report()
                .line(CacheId::DecodedImages)
                .report
                .resident
                > 0;
            sized && decoded
        };
        if shown {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the decode never reached layout; the box is at {:?}",
            image_box(&app.app_mut().windows_mut()[0])
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_file_src_becomes_a_naturally_sized_box_and_survives_forget() {
    let mut app = window(FIXTURE.to_owned());
    app.settle(8);

    // Before the decode lands the box is replaced, unsized, and drawn as nothing — the page is
    // already in its final shape for CSS-sized images, and for auto ones it is not wrong, only
    // not final. What matters is that the frame loop is parked, not spinning, while it waits;
    // `settle` returning is itself that assertion.

    settle_until_shown(&mut app);
    {
        let window = &mut app.app_mut().windows_mut()[0];
        let images = window.budget_report().line(CacheId::DecodedImages).report;
        assert!(images.resident > 0, "the loader holds what it decoded");
        assert_eq!(
            images.pinned, images.resident,
            "a picture that is on the screen is pinned, all of it"
        );

        // The whole point of the loader over the old embedder contract: a forgotten window gets
        // its pictures back by itself, because it kept their names.
        window.forget_caches();
        assert_eq!(
            window
                .budget_report()
                .line(CacheId::DecodedImages)
                .report
                .resident,
            0,
            "forget dropped the texels"
        );
    }
    settle_until_shown(&mut app);
    let window = &mut app.app_mut().windows_mut()[0];
    assert!(
        window
            .budget_report()
            .line(CacheId::DecodedImages)
            .report
            .resident
            > 0,
        "the re-decode restored what forget dropped, from the source the loader kept"
    );
}

#[test]
fn in_memory_bytes_travel_the_same_wire_as_a_path() {
    let bytes = zgui_image::ImageBytes::new(std::fs::read(FIXTURE).expect("the fixture exists"));
    let mut app = window(bytes.url());
    app.settle(8);
    settle_until_shown(&mut app);
}

struct AccountingEmbedHost {
    report: zgui_runtime::EmbedMemoryReport,
}

impl zgui_runtime::EmbedHost for AccountingEmbedHost {
    fn sync(&mut self, _cx: &mut zgui_runtime::EmbedSyncCx<'_>) -> zgui_runtime::EmbedSyncReport {
        zgui_runtime::EmbedSyncReport::default()
    }

    fn memory(&self) -> zgui_runtime::EmbedMemoryReport {
        self.report
    }
}

#[test]
fn window_memory_snapshot_is_live_pre_frame_and_avoids_atlas_double_counting() {
    use std::sync::Arc;
    use zgui_runtime::{
        App, AppError, BufferIdentity, DecodedBufferSnapshot, EmbedMemoryReport, EncodedSourceKind,
        ImageBlobs, ImagePolicy,
    };

    let red_bytes: Arc<[u8]> = Arc::from(std::fs::read(FIXTURE).expect("fixture exists"));
    let unused_bytes: Arc<[u8]> = Arc::from(vec![7u8, 8, 9, 10]);
    let blobs = ImageBlobs::new(21);
    let raw_pixels: Arc<Vec<u8>> = Arc::new([0u8, 255, 0, 255].repeat(4));
    let raw_uri = blobs
        .register_raw_rgba(2, 2, Arc::clone(&raw_pixels), true)
        .unwrap();

    let memory = zgui_render::MemoryReport {
        fixed: 1_000,
        targets: 2_000,
        scratch: 500,
        atlases: 4_096,
        buffers: 256,
    };
    let pool = zgui_render::TargetPoolReport {
        resident: 800,
        lent: 300,
        leases: 5,
    };
    let embed_report = EmbedMemoryReport {
        callback_owned: 700,
        producer_owned: 9_999,
    };

    let policy = ImagePolicy::package_only([
        ("red.png".to_owned(), Arc::clone(&red_bytes)),
        ("unused.png".to_owned(), Arc::clone(&unused_bytes)),
    ])
    .with_blobs(blobs);

    let raw_uri_build = raw_uri.clone();
    let handler = App::new()
        .with_title("memory-snapshot")
        .with_size(400.0, 300.0)
        .with_stylesheet("root { display: block; width: 400px; height: 300px } .pic { width: 20px; height: 20px }")
        .with_image_policy(policy)
        .with_renderer(Box::new(move |_surface, target| {
            Ok::<Box<dyn zgui_render::Renderer>, AppError>(Box::new(
                support::FrameRecorder::accounting(target, memory, pool),
            ))
        }))
        .with_embed(Box::new(move || {
            Box::new(AccountingEmbedHost {
                report: embed_report,
            })
        }))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::r#box()
                    .class("root")
                    .child(zgui_elements::image().class("pic").src(Some("red.png".to_owned())))
                    .child(zgui_elements::image().class("pic").src(Some(raw_uri_build.clone())))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime installs");

    let mut harness = Harness::new(handler);

    // Pre-frame-1 `&self` safety: reads live limits, policy sources, and GPU/embed totals
    // before any budget pass has run (no stale default Entries report).
    {
        let window = &harness.app().windows()[0];
        let limits = window.cache_limits();
        let pre = window.memory_snapshot();
        assert_eq!(pre.budget_epoch, 0);
        assert_eq!(
            pre.images.decoded.soft_limit_bytes,
            Some(limits.decoded_image_bytes)
        );
        assert_eq!(
            pre.paint_chunks.soft_limit_bytes,
            Some(limits.paint_chunk_bytes)
        );
        assert_eq!(
            pre.shaped_paragraphs.limit_entries,
            Some(limits.shaped_paragraphs as u64)
        );
        assert_eq!(
            pre.placed_vector_drawings.limit_entries,
            Some(limits.placed_drawings as u64)
        );
        assert_eq!(pre.images.legacy_registered_bytes, 0);
        assert!(pre.images.encoded_sources.iter().any(|s| {
            s.kind == EncodedSourceKind::PackageAsset
                && s.identity == BufferIdentity::of_slice(&red_bytes)
                && s.bytes == red_bytes.len() as u64
        }));
        assert!(pre.images.encoded_sources.iter().any(|s| {
            s.kind == EncodedSourceKind::BlobRawRgba
                && s.identity == BufferIdentity::of_slice(raw_pixels.as_slice())
                && s.bytes == raw_pixels.len() as u64
        }));
        assert_eq!(pre.gpu.fixed_bytes, 1_000);
        assert_eq!(pre.gpu.targets_bytes, 2_000);
        assert_eq!(pre.gpu.scratch_bytes, 500);
        assert_eq!(pre.gpu.atlases_bytes, 4_096);
        assert_eq!(pre.gpu.buffers_bytes, 256);
        assert_eq!(pre.gpu.pooled_targets.resident_bytes, 800);
        assert_eq!(pre.gpu.pooled_targets.pinned_bytes, 300);
        assert_eq!(pre.gpu.pooled_targets.evictable_bytes, 500);
        assert_eq!(pre.gpu.pooled_target_leases, 5);
        assert_eq!(pre.gpu.embed_callback_owned_bytes, 700);
        assert_eq!(pre.gpu.embed_producer_owned_bytes, 9_999);
        assert_eq!(
            pre.gpu.total_device_bytes,
            memory.total() + embed_report.callback_owned,
            "total_device_bytes excludes producer_owned and never double-counts pooled_targets or atlas_logical"
        );
    }

    // Drive frames until both images settle and upload into the atlas.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ready = harness.app_mut().windows_mut()[0].poll_image_barrier();
        harness.settle(8);
        let all_ready = harness.app().windows()[0]
            .image_resources()
            .resources
            .iter()
            .all(|r| r.state == zgui_runtime::ImageState::Ready);
        if ready && all_ready {
            break;
        }
        assert!(Instant::now() < deadline, "images did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }

    let window = &harness.app().windows()[0];
    let post = window.memory_snapshot();
    assert!(post.budget_epoch > 0);
    assert_eq!(post.images.live_sources, 2);
    assert_eq!(post.images.orphaned_sources, 0);
    assert_eq!(post.images.decoded.resident_bytes, 32);
    assert_eq!(post.images.decoded.pinned_bytes, 32);
    assert_eq!(post.images.decoded.evictable_bytes, 0);
    assert!(post.images.in_flight_queued_buffers.is_empty());
    assert!(
        post.images
            .decoded_buffers
            .contains(&DecodedBufferSnapshot {
                identity: BufferIdentity::of_slice(raw_pixels.as_slice()),
                pinned: true,
            }),
        "premultiplied RawRgbaBlob shares its backing allocation in decoded_buffers"
    );

    let red_src = post
        .images
        .encoded_sources
        .iter()
        .find(|s| s.identity == BufferIdentity::of_slice(&red_bytes))
        .expect("red.png listed");
    assert!(red_src.referenced_by_surface);
    let unused_src = post
        .images
        .encoded_sources
        .iter()
        .find(|s| s.identity == BufferIdentity::of_slice(&unused_bytes))
        .expect("unused.png listed");
    assert!(!unused_src.referenced_by_surface);

    assert!(
        post.atlas_logical.total_logical_bytes > 0,
        "uploaded image tiles populate atlas_logical"
    );
    assert_eq!(
        post.atlas_logical.glyph_and_image.resident_bytes
            + post.atlas_logical.vector_layers.resident_bytes,
        post.atlas_logical.total_logical_bytes
    );
    assert_eq!(
        post.gpu.total_device_bytes,
        window.renderer().memory().total() + window.embed_memory_report().callback_owned,
        "atlas_logical is sub-attribution only and must never be added to gpu.total_device_bytes"
    );
}

#[test]
fn probe_image_demand_scans_skip_idle_and_unchanged_second_pass() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use zgui_interned::ClassName;
    use zgui_runtime::{App, FramePhaseTimings, FrameProbe, ImageBlobs, ImagePolicy};
    use zgui_view::{Dom, NodeRef};

    #[derive(Default)]
    struct PhaseLog(RefCell<Vec<FramePhaseTimings>>);
    impl FrameProbe for PhaseLog {
        fn frame_ended(&self, window: &zgui_runtime::Window) {
            if let Some(done) = window.completed_frame() {
                self.0.borrow_mut().push(done.phases);
            }
        }
    }

    // Static image with an unrelated class edit runs pass #1 once and skips pass #2.
    let probe = Rc::new(PhaseLog::default());
    let blobs = ImageBlobs::new(22);
    let uri = blobs
        .register_raw_rgba(2, 2, Arc::new([255u8, 0, 0, 255].repeat(4)), true)
        .unwrap();
    let other_ref = NodeRef::new();
    let other_ref_build = other_ref;
    let handler = App::new()
        .with_title("probe-demand")
        .with_size(400.0, 300.0)
        .with_stylesheet("root { display: block; width: 400px; height: 300px } .pic { width: 20px; height: 20px } .other { width: 10px; height: 10px } .alt { width: 25px }")
        .with_image_policy(ImagePolicy::package_assets([]).with_blobs(blobs))
        .with_probe(Rc::clone(&probe) as Rc<dyn FrameProbe>)
        .with_renderer(Box::new(support::capture))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::r#box()
                    .class("root")
                    .child(zgui_elements::image().class("pic").src(Some(uri.clone())))
                    .child(zgui_elements::r#box().class("other").node_ref(other_ref_build))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime installs");
    let mut harness = Harness::new(handler);
    harness.settle(8);
    probe.0.borrow_mut().clear();

    let other_id = other_ref.get_untracked().expect("other mounted");
    let window = &harness.app().windows()[0];
    window
        .dom()
        .toggle_class(other_id, ClassName::new("alt"), true);
    zgui_platform::Surface::request_redraw(window.surface().as_ref());
    harness.settle(8);

    let frames = probe.0.borrow();
    assert!(!frames.is_empty());
    for phases in frames.iter() {
        assert_eq!(phases.image_demand_scans, 1);
        assert_eq!(phases.image_second_pass_scans, 0);
        assert_eq!(phases.image_demand_nodes_scanned, 1);
        assert_eq!(phases.image_decodes_kicked, 0);
        assert_eq!(phases.image_probes_kicked, 0);
    }
}

#[test]
fn cover_image_waits_for_probe_and_decodes_target_class_once() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use zgui_runtime::{App, FramePhaseTimings, FrameProbe, ImageBlobs, ImagePolicy, ImageState};

    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        let pixels = [230u8, 50, 50, 255].repeat((width * height) as usize);
        writer.write_image_data(&pixels).expect("png data");
        drop(writer);
        out
    }

    #[derive(Default)]
    struct LoadLog {
        phases: RefCell<Vec<FramePhaseTimings>>,
        attached_variants: RefCell<Vec<u32>>,
    }
    impl FrameProbe for LoadLog {
        fn frame_ended(&self, window: &zgui_runtime::Window) {
            if let Some(done) = window.completed_frame() {
                self.phases.borrow_mut().push(done.phases);
            }
            for resource in window.image_resources().resources {
                if let Some(variant) = resource.attached_variant {
                    self.attached_variants.borrow_mut().push(variant);
                }
            }
        }
    }

    // 320x180 PNG inside a 127x82 `object-fit: cover` tile demands ceil(320 * 82 / 180) = 146px
    // -> class 256. Waiting for the header probe avoids a speculative 128px decode followed by 256px.
    let probe = Rc::new(LoadLog::default());
    let blobs = ImageBlobs::new(23);
    let uri = blobs
        .register(Arc::from(solid_png(320, 180)))
        .expect("register png blob");
    let handler = App::new()
        .with_title("cover-single-decode")
        .with_size(400.0, 300.0)
        .with_stylesheet(
            ".root { display: block; width: 400px; height: 300px } \
             .thumb { display: block; width: 127px; height: 82px; object-fit: cover }",
        )
        .with_image_policy(ImagePolicy::package_assets([]).with_blobs(blobs))
        .with_probe(Rc::clone(&probe) as Rc<dyn FrameProbe>)
        .with_renderer(Box::new(support::capture))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::r#box()
                    .class("root")
                    .child(zgui_elements::image().class("thumb").src(Some(uri.clone())))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime installs");
    let mut harness = Harness::new(handler);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        harness.settle(32);
        let ready = harness.app().windows()[0]
            .image_resources()
            .resources
            .iter()
            .any(|res| res.state == ImageState::Ready && res.attached_variant == Some(256));
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cover image never reached ready class 256: {:?}",
            harness.app().windows()[0].image_resources().resources
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let phases = probe.phases.borrow();
    let total_probes: u32 = phases.iter().map(|p| p.image_probes_kicked).sum();
    let total_decodes: u32 = phases.iter().map(|p| p.image_decodes_kicked).sum();
    assert_eq!(total_probes, 1, "expected exactly one header probe");
    assert_eq!(
        total_decodes, 1,
        "cover image must decode target class 256 once without a speculative 128px decode"
    );
    let attached = probe.attached_variants.borrow();
    assert!(!attached.is_empty(), "expected attached variant 256");
    assert!(
        attached.iter().all(|&variant| variant == 256),
        "unexpected intermediate attached variants: {:?}",
        *attached
    );
}
