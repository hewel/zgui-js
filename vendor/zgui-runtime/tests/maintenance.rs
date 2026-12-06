//! Idle resource maintenance is a wake, not a frame.

mod support;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use zgui_geom::{CssPx, Point, Rect, Size};
use zgui_platform::{
    AppHandler, Clock, IdlePolicy, PopupPlacement, SurfaceAttributes, SurfaceEvent,
};
use zgui_platform_headless::{Harness, Headless};
use zgui_reactive::RwSignal;
use zgui_reactive::prelude::{Get, Set};
use zgui_runtime::embed::{EmbedHost, EmbedMaintenanceCx, EmbedSyncCx, EmbedSyncReport};
use zgui_runtime::window::OCCLUDED_TRIM_DELAY;
use zgui_runtime::{
    App, ImagePolicy, ImageState, MAINTENANCE_DELAY, Runtime, WindowContent, WindowSpec,
};
use zgui_scene::{ChunkNote, ChunkPrims};
use zgui_view::{BuildCx, IntoView, Repeat, View, ViewHost};

use support::{DrawnFrame, FrameRecorder};

/// How many chunk insertions the first window's scene holds noted.
fn inserted_notes(harness: &Harness<Runtime>) -> usize {
    harness.app().windows()[0]
        .scene()
        .chunk_notes()
        .iter()
        .filter(|note| matches!(note, ChunkNote::Inserted { .. }))
        .count()
}

struct ObservedMaintenance(Rc<Cell<u32>>);

impl EmbedHost for ObservedMaintenance {
    fn sync(&mut self, _cx: &mut EmbedSyncCx<'_>) -> EmbedSyncReport {
        EmbedSyncReport::default()
    }

    fn maintain(&mut self, _cx: &mut EmbedMaintenanceCx<'_>) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn a_maintenance_deadline_trims_without_painting_or_presenting() {
    let maintained = Rc::new(Cell::new(0));
    let mut harness = support::app(
        "root { display: block; width: 400px; height: 300px }",
        |cx: &mut BuildCx<'_>| Box::new(zgui_elements::r#box().into_view().build(cx)),
    );
    harness.app_mut().windows_mut()[0]
        .install_embed_host(Box::new(ObservedMaintenance(Rc::clone(&maintained))));
    harness.settle(8);
    harness.reset_counts();

    harness.advance(MAINTENANCE_DELAY);
    assert_eq!(maintained.get(), 1, "the idle maintenance hook ran once");
    assert_eq!(harness.pump(), 0, "maintenance did not build a frame");
    assert_eq!(
        harness.frames_requested(),
        0,
        "maintenance requested no redraw"
    );

    assert_eq!(
        harness.run_for(Duration::from_secs(10), Duration::from_secs(1)),
        0,
        "a parked static document did no continuing CPU or frame work"
    );
    assert_eq!(maintained.get(), 1, "maintenance did not re-arm itself");
}

#[test]
fn a_maintenance_wake_notes_every_recorded_chunk_for_the_next_frame() {
    // The renderer gives its resident chunks back when the window goes idle, and a chunk is made
    // resident again only from a note. A painting that never encodes again is otherwise served
    // afresh by every later frame that draws it.
    let mut harness = support::app(
        "root { display: block; width: 400px; height: 300px }
         box { display: block; width: 100px; height: 40px; background-color: rgb(9, 90, 9) }",
        |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::column()
                    .class("root")
                    .child(zgui_elements::r#box())
                    .child(zgui_elements::r#box())
                    .into_view()
                    .build(cx),
            )
        },
    );
    harness.settle(8);
    let before = inserted_notes(&harness);

    harness.advance(MAINTENANCE_DELAY);
    let after = inserted_notes(&harness);
    assert!(
        after > before,
        "the idle release left the chunks un-noted: {before} notes before it, {after} after"
    );
}

const ART: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <defs><linearGradient id="ink"><stop stop-color="#f00"/><stop offset="1" stop-color="#00f"/></linearGradient></defs>
  <path d="M0 0 L24 4 L6 24 Z" fill="url(#ink)"/>
</svg>"##;

fn painted_window() -> Harness<Runtime> {
    painted_window_with_timeout(Rc::new(Cell::new(false)))
}

fn painted_window_with_timeout(times_out: Rc<Cell<bool>>) -> Harness<Runtime> {
    painted_window_with_log(times_out, Arc::new(Mutex::new(Vec::new())))
}

fn painted_window_with_log(
    times_out: Rc<Cell<bool>>,
    frames: Arc<Mutex<Vec<DrawnFrame>>>,
) -> Harness<Runtime> {
    let runtime = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(
            "root { display: block; width: 400px; height: 300px }
             .swatch { display: block; width: 64px; height: 32px; background-color: rgb(32, 128, 224) }
             text { display: block }
             .art { display: block; width: 32px; height: 32px }",
        )
        .with_renderer(Box::new(move |_, target| {
            Ok(Box::new(
                FrameRecorder::new(target, Arc::clone(&frames)).with_timeout(Rc::clone(&times_out)),
            ))
        }))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::column()
                    .child(zgui_elements::r#box().class("swatch"))
                    .child(zgui_elements::text().child("Cold trim"))
                    .child(zgui_elements::vector().class("art").document(ART))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime");
    let mut harness = Harness::new(runtime);
    harness.settle(8);
    harness
}

fn recorder(harness: &Harness<Runtime>) -> &FrameRecorder {
    harness.app().windows()[0]
        .renderer()
        .as_any()
        .and_then(|renderer| renderer.downcast_ref())
        .expect("frame recorder")
}

#[test]
fn occlusion_trims_a_previously_idle_window_and_reveal_rebuilds_its_paint() {
    for already_idle in [false, true] {
        let mut harness = painted_window();
        if already_idle {
            harness.advance(MAINTENANCE_DELAY + Duration::from_secs(1));
            assert_eq!(harness.parked_deadline(), None);
        }
        let window = &harness.app().windows()[0];
        let paint_records = window.painter().cache().len();
        let atlas_bytes = window.content().resident_bytes();
        assert!(paint_records > 0);
        assert!(window.content().glyphs_held() > 0);
        assert!(window.content().layer_bytes() > 0);
        let textures = recorder(&harness).live_atlas_textures();
        assert!(textures >= 2, "the sink received glyph and vector pages");

        harness.deliver_to_first(SurfaceEvent::Occluded(true));
        harness.settle(8);
        let last_millisecond = Duration::from_millis(1);
        harness.reset_counts();
        if already_idle {
            harness.advance(OCCLUDED_TRIM_DELAY - last_millisecond);
            assert_eq!(recorder(&harness).composed_releases(), 0);
            // These are two distinct no-frame deadlines; count only the cold wake below.
            harness.reset_counts();
            harness.advance(last_millisecond);
        } else {
            // The loop had parked on ordinary maintenance first. Its subsequent idle pass
            // must service the now-overdue cold trim rather than waiting for another event.
            harness.advance(OCCLUDED_TRIM_DELAY);
        }
        assert_eq!(recorder(&harness).composed_releases(), 1);
        assert_eq!(
            recorder(&harness).live_atlas_textures(),
            0,
            "trim flushed the destroys"
        );
        let window = &harness.app().windows()[0];
        assert!(window.painter().cache().is_empty());
        assert_eq!(window.content().resident_bytes(), 0);
        assert_eq!(harness.pump(), 0);
        assert_eq!(harness.parked_deadline(), None);

        harness.deliver_to_first(SurfaceEvent::Occluded(false));
        assert!(harness.settle(8) > 0);
        let window = &harness.app().windows()[0];
        assert_eq!(window.painter().cache().len(), paint_records);
        assert_eq!(window.content().resident_bytes(), atlas_bytes);
        assert_eq!(recorder(&harness).live_atlas_textures(), textures);
        assert!(window.stale_replay_resources().is_empty());
    }
}

#[test]
fn a_background_timer_and_repeated_occlusion_leave_the_original_trim_deadline() {
    let mut harness = painted_window();
    let trim_at = harness.now() + OCCLUDED_TRIM_DELAY;
    harness.deliver_to_first(SurfaceEvent::Occluded(true));
    harness.settle(8);
    let fired = Rc::new(Cell::new(false));
    let flag = Rc::clone(&fired);
    let tick = OCCLUDED_TRIM_DELAY - Duration::from_secs(1);
    harness.app().windows()[0]
        .host()
        .schedule(tick, Repeat::Once, Rc::new(move || flag.set(true)));
    harness.settle(8);
    harness.run_for(tick, Duration::from_secs(1));
    assert!(fired.get());
    assert_eq!(recorder(&harness).composed_releases(), 0);

    harness.deliver_to_first(SurfaceEvent::Occluded(true));
    assert_eq!(harness.parked_deadline(), Some(trim_at));
    harness.advance(Duration::from_secs(1));
    assert_eq!(recorder(&harness).composed_releases(), 1);
    assert_eq!(harness.parked_deadline(), None);

    let fired_again = Rc::clone(&fired);
    fired.set(false);
    harness.app().windows()[0].host().schedule(
        Duration::ZERO,
        Repeat::Once,
        Rc::new(move || fired_again.set(true)),
    );
    harness.settle(8);
    assert!(fired.get());
    assert_eq!(recorder(&harness).live_atlas_textures(), 0);
    assert_eq!(harness.parked_deadline(), None);
}

#[test]
fn revealing_before_the_trim_deadline_keeps_the_composed_target() {
    let mut harness = painted_window();
    harness.deliver_to_first(SurfaceEvent::Occluded(true));
    harness.settle(8);
    harness.advance(OCCLUDED_TRIM_DELAY - Duration::from_millis(1));
    harness.deliver_to_first(SurfaceEvent::Occluded(false));
    harness.settle(8);
    harness.advance(OCCLUDED_TRIM_DELAY);
    assert_eq!(recorder(&harness).composed_releases(), 0);
    assert_eq!(harness.parked_deadline(), None);
}

#[test]
fn failed_starvation_probes_keep_the_first_trim_deadline() {
    let times_out = Rc::new(Cell::new(false));
    let mut harness = painted_window_with_timeout(Rc::clone(&times_out));
    times_out.set(true);
    harness.app().windows()[0]
        .host()
        .schedule(Duration::ZERO, Repeat::Once, Rc::new(|| {}));
    harness.settle(8);
    assert!(harness.app().windows()[0].is_starved());

    harness.run_for(OCCLUDED_TRIM_DELAY, Duration::from_secs(1));
    assert!(harness.app().windows()[0].is_starved());
    assert_eq!(recorder(&harness).composed_releases(), 1);
    assert_eq!(recorder(&harness).live_atlas_textures(), 0);

    times_out.set(false);
    let probe = harness.parked_deadline().expect("retry survives the trim");
    harness.advance(probe.duration_since(harness.now()));
    harness.settle(8);
    assert!(!harness.app().windows()[0].is_starved());
    assert!(recorder(&harness).live_atlas_textures() >= 2);
    harness.advance(OCCLUDED_TRIM_DELAY);
    assert_eq!(recorder(&harness).composed_releases(), 1);
}

#[test]
fn an_open_popup_allocates_its_first_glyph_page_for_its_extent() {
    let platform = Headless::new();
    let mut runtime = App::new()
        .with_renderer(Box::new(support::capture))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .with_stylesheet("root, text { display: block }")
        .into_handler(|cx: &mut BuildCx<'_>| Box::new(zgui_elements::r#box().into_view().build(cx)))
        .expect("runtime");
    runtime.surfaces_available(&platform);
    let parent = runtime.windows()[0].surface().id();
    for (side, initial, glyph_bytes) in [(320.0, Some(256), 65_536), (600.0, None, 1_048_576)] {
        let placement = PopupPlacement::below(
            parent,
            Rect::new(
                Point::new(CssPx(0.0), CssPx(0.0)),
                Size::new(CssPx(20.0), CssPx(20.0)),
            ),
        );
        let mut attributes = SurfaceAttributes::popup(placement);
        attributes.size = Some(Size::new(CssPx(side), CssPx(side)));
        let popup = runtime
            .open_surface(
                &platform,
                WindowSpec::new(
                    attributes,
                    WindowContent::default(),
                    Box::new(|cx: &mut BuildCx<'_>| {
                        Box::new(zgui_elements::text().child("Popup").into_view().build(cx))
                    }),
                ),
            )
            .expect("open popup");
        let id = runtime.surface_id(popup).expect("popup surface");
        runtime.surface_event(&platform, id, SurfaceEvent::RedrawRequested);
        let window = runtime
            .windows()
            .iter()
            .find(|window| window.surface().id() == id)
            .unwrap();
        assert_eq!(window.content().atlas().initial_texture_size(), initial);
        assert_eq!(window.content().resident_bytes(), glyph_bytes);
    }
}

const RED_PNG: &[u8] = include_bytes!("fixtures/red2x2.png");

fn publish_images(harness: &mut Harness<Runtime>) {
    for _ in 0..8 {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !harness.app_mut().windows_mut()[0].poll_image_barrier() {
            assert!(Instant::now() < deadline, "native image workers stalled");
            std::thread::yield_now();
        }
        harness.settle(8);
        if harness.app().windows()[0]
            .image_resources()
            .resources
            .iter()
            .all(|resource| {
                !resource.visible
                    || matches!(
                        resource.state,
                        ImageState::Ready | ImageState::Failed | ImageState::Canceled
                    )
            })
        {
            return;
        }
    }
    panic!(
        "native image resources never settled: {:?}",
        harness.app().windows()[0].image_resources()
    );
}

#[test]
fn occlusion_trim_preserves_uploaded_images_across_reveal() {
    let runtime = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(
            "root { display: block; width: 400px; height: 300px }
             text { display: block }
             .art { display: block; width: 32px; height: 32px }
             image { display: block; width: 32px; height: 32px }",
        )
        .with_renderer(Box::new(|_, target| {
            Ok(Box::new(FrameRecorder::new(
                target,
                Arc::new(Mutex::new(Vec::new())),
            )))
        }))
        .with_image_policy(ImagePolicy::package_only([(
            "assets/red.png".to_owned(),
            Arc::from(RED_PNG),
        )]))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::column()
                    .child(zgui_elements::text().child("Cold trim with image"))
                    .child(zgui_elements::vector().class("art").document(ART))
                    .child(zgui_elements::image().src(Some("assets/red.png".to_owned())))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime");
    let mut harness = Harness::new(runtime);
    harness.settle(8);
    publish_images(&mut harness);

    let window = &harness.app().windows()[0];
    let paint_records = window.painter().cache().len();
    let glyphs_before = window.content().glyphs_held();
    let layers_before = window.content().layer_bytes();
    let bytes_before = window.content().resident_bytes();
    let image_bytes_before = window.content().image_bytes();
    let textures_before = recorder(&harness).live_atlas_textures();
    assert!(paint_records > 0);
    assert!(glyphs_before > 0);
    assert!(layers_before > 0);
    assert!(image_bytes_before > 0);
    assert_eq!(window.image_resources().resources.len(), 1);
    assert!(window.image_resources().resources[0].uploaded);
    assert!(textures_before >= 2);

    harness.deliver_to_first(SurfaceEvent::Occluded(true));
    harness.settle(8);
    harness.advance(OCCLUDED_TRIM_DELAY);

    assert_eq!(recorder(&harness).composed_releases(), 1);
    let window = &harness.app().windows()[0];
    assert!(window.painter().cache().is_empty());
    assert_eq!(window.content().glyphs_held(), 0);
    assert_eq!(window.content().layer_bytes(), 0);
    assert!(
        window.content().resident_bytes() < bytes_before,
        "reconstructible glyph page must be evicted while occluded"
    );
    assert!(
        recorder(&harness).live_atlas_textures() < textures_before,
        "evicted glyph texture must be destroyed on flush"
    );
    assert!(
        recorder(&harness).live_atlas_textures() >= 1,
        "uploaded image atlas page must remain resident across occlusion trim"
    );
    assert_eq!(
        window.content().image_bytes(),
        image_bytes_before,
        "uploaded image tile bytes must survive occlusion trim"
    );
    assert!(
        window.image_resources().resources[0].uploaded,
        "uploaded image residency must remain true so reveal avoids async re-decode flicker"
    );

    harness.deliver_to_first(SurfaceEvent::Occluded(false));
    assert!(harness.settle(8) > 0);
    let window = &harness.app().windows()[0];
    // Partial-damage image publication can omit a 0x0 PAINTS_NOTHING TextRun that full-damage
    // reveal re-encodes, so check at least as many cache records plus exact painted resources.
    assert!(window.painter().cache().len() >= paint_records);
    assert_eq!(window.content().glyphs_held(), glyphs_before);
    assert_eq!(window.content().layer_bytes(), layers_before);
    assert_eq!(window.content().resident_bytes(), bytes_before);
    assert_eq!(window.content().image_bytes(), image_bytes_before);
    assert_eq!(recorder(&harness).live_atlas_textures(), textures_before);
    assert!(window.image_resources().resources[0].uploaded);
    assert!(window.stale_replay_resources().is_empty());
}

#[test]
fn a_compact_popup_doubles_its_progressive_atlas_from_256_to_512_and_1024() {
    let platform = Headless::new();
    // Keep 5-glyph lines inside the 320x320 popup viewport with tight line-height so every
    // 96px MonoRaster glyph (48x77px, right at the 96px atlas promotion ceiling) paints and
    // exercises page doubling 256 -> 512 -> 1024 inside one live PopupSurface.
    let lines = |count: usize| -> String {
        let chars: Vec<char> = ('!'..='z').take(count).collect();
        chars
            .chunks(5)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let label = RwSignal::new(lines(1));
    let mut runtime = App::new()
        .with_renderer(Box::new(support::capture))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .with_stylesheet("root { display: block } text { display: block; font-size: 96px; line-height: 2px; white-space: pre }")
        .into_handler(|cx: &mut BuildCx<'_>| Box::new(zgui_elements::r#box().into_view().build(cx)))
        .expect("runtime");
    runtime.surfaces_available(&platform);
    let parent = runtime.windows()[0].surface().id();
    let placement = PopupPlacement::below(
        parent,
        Rect::new(
            Point::new(CssPx(0.0), CssPx(0.0)),
            Size::new(CssPx(20.0), CssPx(20.0)),
        ),
    );
    let mut attributes = SurfaceAttributes::popup(placement);
    attributes.size = Some(Size::new(CssPx(320.0), CssPx(320.0)));
    let popup = runtime
        .open_surface(
            &platform,
            WindowSpec::new(
                attributes,
                WindowContent::default(),
                Box::new(move |cx: &mut BuildCx<'_>| {
                    Box::new(
                        zgui_elements::text()
                            .child(move || label.get())
                            .into_view()
                            .build(cx),
                    )
                }),
            ),
        )
        .expect("open popup");
    let id = runtime.surface_id(popup).expect("popup surface");

    let draw_and_report = |runtime: &mut Runtime| {
        let _ = runtime.idle(&platform);
        runtime.surface_event(&platform, id, SurfaceEvent::RedrawRequested);
        let window = runtime
            .windows()
            .iter()
            .find(|window| window.surface().id() == id)
            .expect("popup window");
        assert_eq!(window.content().atlas().initial_texture_size(), Some(256));
        (
            window.content().resident_bytes(),
            window.content().report().textures,
        )
    };

    // 1 glyph -> initial 256x256 R8 page (65,536 B).
    assert_eq!(draw_and_report(&mut runtime), (65_536, 1));

    // 20 distinct 48x77px glyphs overflow 256x256 -> second 512x512 page (65,536 + 262,144 B).
    label.set(lines(20));
    assert_eq!(draw_and_report(&mut runtime), (65_536 + 262_144, 2));

    // 90 distinct 48x77px glyphs overflow 256 + 512 -> third 1024x1024 page.
    label.set(lines(90));
    assert_eq!(
        draw_and_report(&mut runtime),
        (65_536 + 262_144 + 1_048_576, 3)
    );
}

fn pointer_move() -> SurfaceEvent {
    SurfaceEvent::Pointer {
        event: zgui_vocab::PointerEvent::mouse(Point::new(CssPx(20.0), CssPx(20.0))),
        action: zgui_vocab::PointerAction::Moved,
        modifiers: zgui_vocab::Modifiers::NONE,
        timestamp: zgui_vocab::Timestamp::ORIGIN,
    }
}

#[test]
fn starved_trim_then_housekeeping_timer_still_repaints_full_on_probe_and_input_recovery() {
    for recover_via_input in [false, true] {
        let times_out = Rc::new(Cell::new(false));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut harness = painted_window_with_log(Rc::clone(&times_out), Arc::clone(&frames));
        let window = &harness.app().windows()[0];
        let paint_records_before = window.painter().cache().len();
        let atlas_bytes_before = window.content().resident_bytes();
        let textures_before = recorder(&harness).live_atlas_textures();
        assert!(paint_records_before > 0);
        assert!(textures_before >= 2);
        assert!(
            frames
                .lock()
                .unwrap()
                .last()
                .expect("initial frame")
                .quad_count
                > 0,
            "initial frame emitted visible quad content"
        );

        // Starve the surface and let cold trim fire at 5s.
        times_out.set(true);
        harness.app().windows()[0]
            .host()
            .schedule(Duration::ZERO, Repeat::Once, Rc::new(|| {}));
        harness.settle(8);
        assert!(harness.app().windows()[0].is_starved());

        harness.run_for(OCCLUDED_TRIM_DELAY, Duration::from_secs(1));
        assert!(harness.app().windows()[0].is_starved());
        assert_eq!(recorder(&harness).composed_releases(), 1);
        assert_eq!(recorder(&harness).live_atlas_textures(), 0);
        assert!(harness.app().windows()[0].painter().cache().is_empty());

        let frames_before_timer = frames.lock().unwrap().len();
        let notes_before_timer = harness.app().windows()[0].scene().chunk_notes().len();
        assert!(notes_before_timer > 0, "cold trim recorded retired chunks");

        // Run a background housekeeping timer while still starved and trimmed.
        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        harness.app().windows()[0].host().schedule(
            Duration::ZERO,
            Repeat::Once,
            Rc::new(move || flag.set(true)),
        );
        harness.settle(8);
        assert!(
            fired.get(),
            "housekeeping timer callback must still execute"
        );
        assert!(harness.app().windows()[0].is_starved());
        assert_eq!(
            frames.lock().unwrap().len(),
            frames_before_timer,
            "skipped trimmed frame must not call renderer.draw"
        );
        assert_eq!(
            harness.app().windows()[0].scene().chunk_notes().len(),
            notes_before_timer,
            "skipped trimmed frame must not retire pending chunk notes"
        );
        assert!(harness.app().windows()[0].painter().cache().is_empty());

        // Recover without SurfaceEvent::Occluded(false): first via probe, then via input wake.
        times_out.set(false);
        if recover_via_input {
            harness.deliver_to_first(pointer_move());
        } else {
            let probe = harness
                .parked_deadline()
                .expect("retry probe survives housekeeping timer");
            harness.advance(probe.duration_since(harness.now()));
        }
        harness.settle(8);

        let window = &harness.app().windows()[0];
        assert!(!window.is_starved());
        let drawn = frames.lock().unwrap();
        assert_eq!(
            drawn.len(),
            frames_before_timer + 1,
            "recovery must submit a drawn frame (recover_via_input={recover_via_input})"
        );
        assert!(
            drawn.last().unwrap().quad_count > 0,
            "recovery frame must repaint full visible content instead of a blank frame \
             (recover_via_input={recover_via_input})"
        );
        assert_eq!(window.painter().cache().len(), paint_records_before);
        assert_eq!(window.content().resident_bytes(), atlas_bytes_before);
        assert_eq!(recorder(&harness).live_atlas_textures(), textures_before);
        assert!(window.scene().chunk_notes().is_empty());
        assert!(window.stale_replay_resources().is_empty());
    }
}

#[test]
fn cold_trim_after_maintenance_drops_evicted_chunk_payloads_from_scene_notes() {
    let mut harness = painted_window();
    harness.advance(MAINTENANCE_DELAY);
    assert!(
        inserted_notes(&harness) > 0,
        "ordinary maintenance re-notes cached chunks"
    );
    let weak_payloads: Vec<Weak<ChunkPrims>> = harness.app().windows()[0]
        .scene()
        .chunk_notes()
        .iter()
        .filter_map(|note| match note {
            ChunkNote::Inserted { prims, .. } => Some(Arc::downgrade(prims)),
            ChunkNote::Retired { .. } => None,
        })
        .collect();
    assert!(!weak_payloads.is_empty());

    harness.deliver_to_first(SurfaceEvent::Occluded(true));
    harness.settle(8);
    harness.advance(OCCLUDED_TRIM_DELAY);

    assert_eq!(recorder(&harness).composed_releases(), 1);
    assert_eq!(
        inserted_notes(&harness),
        0,
        "cold trim must discard invalidated Inserted chunk notes"
    );
    assert!(
        weak_payloads.iter().all(|weak| weak.upgrade().is_none()),
        "parked scene must drop every evicted Arc<ChunkPrims> payload"
    );
    let window = &harness.app().windows()[0];
    assert_eq!(window.memory_snapshot().paint_chunks.resident_bytes, 0);
    assert!(
        !window.scene().chunk_notes().is_empty()
            && window
                .scene()
                .chunk_notes()
                .iter()
                .all(|note| matches!(note, ChunkNote::Retired { .. })),
        "required chunk retirements must be preserved for the renderer"
    );

    harness.deliver_to_first(SurfaceEvent::Occluded(false));
    assert!(harness.settle(8) > 0);
    assert!(harness.app().windows()[0].scene().chunk_notes().is_empty());
}

#[test]
fn direct_window_queue_occluded_arms_trim_deadline_idempotently() {
    let mut harness = painted_window();
    harness.advance(MAINTENANCE_DELAY + Duration::from_secs(1));
    assert_eq!(harness.parked_deadline(), None);

    let trim_at = harness.now() + OCCLUDED_TRIM_DELAY;
    assert!(
        harness.app_mut().windows_mut()[0].queue(SurfaceEvent::Occluded(true)),
        "first direct queue(Occluded(true)) transitions state and arms trim deadline"
    );
    assert_eq!(
        harness.app().windows()[0].merged_deadline(harness.now()),
        Some(trim_at)
    );
    // Settling the queued occlusion frame arms ordinary 2s maintenance ahead of the 5s trim.
    harness.app().windows()[0].request_frame();
    harness.settle(8);
    harness.advance(MAINTENANCE_DELAY);
    assert_eq!(recorder(&harness).composed_releases(), 0);
    assert_eq!(harness.parked_deadline(), Some(trim_at));

    assert!(
        !harness.app_mut().windows_mut()[0].queue(SurfaceEvent::Occluded(true)),
        "repeat queue(Occluded(true)) must be idempotent"
    );
    assert_eq!(
        harness.app().windows()[0].merged_deadline(harness.now()),
        Some(trim_at),
        "repeat occlusion must not shift the original trim deadline"
    );

    harness.advance(OCCLUDED_TRIM_DELAY - MAINTENANCE_DELAY);
    assert_eq!(recorder(&harness).composed_releases(), 1);
    assert!(harness.app().windows()[0].painter().cache().is_empty());
}

#[test]
fn an_unserviced_earlier_render_deadline_cannot_starve_occluded_trim() {
    let platform = Headless::new();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let logged = Arc::clone(&frames);
    let mut runtime = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(
            "root { display: block; width: 400px; height: 300px }
             text { display: block }
             .art { display: block; width: 32px; height: 32px }",
        )
        .with_renderer(Box::new(move |_, target| {
            Ok(Box::new(FrameRecorder::new(target, Arc::clone(&logged))))
        }))
        .with_text_engine(Box::new(|| {
            Box::new(zgui_layout::Paragraphs::new(
                zgui_testkit_scene::MonoShaper::new(),
            ))
        }))
        .with_glyph_raster(Box::new(|| Arc::new(zgui_testkit_scene::MonoRaster::new())))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::column()
                    .child(zgui_elements::text().child("Stalled redraw"))
                    .child(zgui_elements::vector().class("art").document(ART))
                    .into_view()
                    .build(cx),
            )
        })
        .expect("runtime");

    runtime.surfaces_available(&platform);
    let surface_id = runtime.windows()[0].surface().id();
    runtime.surface_event(&platform, surface_id, SurfaceEvent::RedrawRequested);
    assert_eq!(frames.lock().unwrap().len(), 1);
    assert!(!runtime.windows()[0].painter().cache().is_empty());

    // Advance past ordinary maintenance so only the timer and occluded trim are active.
    platform
        .virtual_clock()
        .advance(MAINTENANCE_DELAY + Duration::from_secs(1));
    let _ = runtime.idle(&platform);

    let occluded_at = platform.virtual_clock().now();
    let trim_at = occluded_at + OCCLUDED_TRIM_DELAY;
    runtime.surface_event(&platform, surface_id, SurfaceEvent::Occluded(true));

    // Schedule an earlier window timer (1s < 5s) and refuse to deliver any redraws.
    let timer_fired = Rc::new(Cell::new(false));
    let flag = Rc::clone(&timer_fired);
    runtime.windows()[0].host().schedule(
        Duration::from_secs(1),
        Repeat::Once,
        Rc::new(move || flag.set(true)),
    );
    assert_eq!(
        runtime.idle(&platform),
        IdlePolicy::BlockUntil(occluded_at + Duration::from_secs(1))
    );

    // At 1s, the render deadline becomes due, but the compositor never delivers RedrawRequested.
    platform.virtual_clock().advance(Duration::from_secs(1));
    runtime.deadline_reached(&platform);
    assert_eq!(
        runtime.idle(&platform),
        IdlePolicy::BlockUntil(trim_at),
        "an overdue unserviced render deadline must still park the 5s occluded trim deadline"
    );
    assert!(!timer_fired.get());
    assert_eq!(frames.lock().unwrap().len(), 1);

    // At 5s, cold trim must execute without drawing even while the 1s timer remains unserviced.
    platform
        .virtual_clock()
        .advance(OCCLUDED_TRIM_DELAY - Duration::from_secs(1));
    runtime.deadline_reached(&platform);
    let _ = runtime.idle(&platform);

    let recorder = runtime.windows()[0]
        .renderer()
        .as_any()
        .and_then(|renderer| renderer.downcast_ref::<FrameRecorder>())
        .expect("frame recorder");
    assert_eq!(recorder.composed_releases(), 1);
    assert_eq!(recorder.live_atlas_textures(), 0);
    assert!(runtime.windows()[0].painter().cache().is_empty());
    assert_eq!(
        frames.lock().unwrap().len(),
        1,
        "occluded trim must run without drawing a frame"
    );
    assert!(!timer_fired.get());
}
