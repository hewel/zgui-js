//! Opening a device, refusing to, and what a renderer does around the edges of a frame.

mod support;

use zgui_bits::DamageSet;
use zgui_geom::{Scale, Size};
use zgui_render::{RenderTarget, Renderer};
use zgui_render_wgpu::wgpu;
use zgui_render_wgpu::{Acquisition, Builder, GroupPool, GroupPrecision, SrgbTier};
use zgui_scene::{BackdropFilter, Filter, GroupBoundary, Quad, Scene};

use support::{SIDE, device_lock, opaque, plain_renderer, present, rect};

/// A target the size of every other test's.
fn target() -> RenderTarget {
    RenderTarget::new(Size::new(SIDE, SIDE), Scale::new(1.0))
}

#[test]
fn with_every_backend_masked_out_the_failure_names_what_it_tried_and_does_not_fall_back() {
    let _device = device_lock();
    let failure = Builder::with_backends(wgpu::Backends::empty())
        .offscreen(target(), wgpu::TextureFormat::Bgra8Unorm, false)
        .expect_err("no backend can produce a device");
    assert!(
        failure.candidates.is_empty(),
        "nothing was enumerated, so nothing can have been rejected: {:?}",
        failure.candidates
    );
    assert!(
        failure.to_string().contains("no usable graphics device"),
        "{failure}"
    );
}

#[test]
fn a_rejected_adapter_is_named_with_the_reason_it_was_rejected() {
    // Every adapter of a backend that exists is enumerated and tried; if a machine has none, the
    // list is empty and there is nothing to assert about its contents. What is asserted either way
    // is that the failure is typed and carries the list rather than silently opening something
    // else — a window that appears and never paints is the outcome being refused here.
    let failure =
        zgui_render::GpuUnavailable::new().rejected("an adapter", "it would not produce a device");
    assert_eq!(failure.candidates.len(), 1);
    assert!(failure.to_string().contains('1'));
}

// wgpu reaches GL through EGL, which Apple platforms do not ship: `Backends::GL` enumerates
// nothing there, so the Err arm's non-empty candidate list is unmeetable.
#[cfg(not(target_vendor = "apple"))]
#[test]
fn the_gl_backend_is_enumerated_and_its_outcome_is_reported_rather_than_assumed() {
    // The plan enumerates the native backends and falls back to GL. Nothing in this workspace had
    // ever opened a GL device; this is the case that says what actually happens, on whatever
    // machine runs it. Either a device opens and the pattern draws, or the failure names the
    // adapter and the reason — the outcome being avoided is enumerating a backend that silently
    // cannot be opened.
    let _device = device_lock();
    let result = Builder::with_backends(wgpu::Backends::GL).offscreen(
        target(),
        wgpu::TextureFormat::Rgba8Unorm,
        false,
    );
    match result {
        Ok(mut renderer) => {
            let mut scene = Scene::new();
            scene.begin_frame(Size::new(SIDE, SIDE));
            let fill = scene
                .paints
                .add(zgui_scene::Paint::Solid(opaque(0, 128, 255)));
            scene.push_quad(Quad::filled(rect(0.0, 0.0, 64.0, 64.0), fill));
            scene.finish(&DamageSet::full());
            let pixels = present(&mut renderer, &scene);
            assert_eq!(
                pixels.rgba(32, 32),
                [0, 128, 255, 255],
                "a GL device that opens must also draw"
            );
            eprintln!("GL: opened and drew on {:?}", renderer.formats());
        }
        // A machine with no GL driver at all enumerates no adapter, so there is nothing to name.
        Err(failure) if failure.candidates.is_empty() => {
            eprintln!("GL unavailable: this machine enumerates no GL adapter");
        }
        Err(failure) => {
            for candidate in &failure.candidates {
                eprintln!("GL unavailable: {}: {}", candidate.name, candidate.reason);
            }
        }
    }
}

#[test]
fn what_the_device_can_do_is_read_off_the_device_and_published() {
    let Some(renderer) = plain_renderer() else {
        return;
    };
    let capabilities = renderer.capabilities();
    assert!(
        capabilities.max_texture_size >= 2048,
        "any device worth using can hold a surface-sized texture"
    );
    eprintln!(
        "capabilities: subpixel_text={} vector_compute={} mutable_texture_formats={} max_texture={}",
        capabilities.subpixel_text,
        capabilities.vector_compute,
        capabilities.mutable_texture_formats,
        capabilities.max_texture_size
    );
}

#[test]
fn the_formats_chosen_are_the_ones_the_startup_line_reports() {
    let Some(renderer) = plain_renderer() else {
        return;
    };
    let formats = renderer.formats();
    assert_eq!(formats.tier, SrgbTier::Native);
    assert!(!formats.surface.is_srgb());
    assert!(!formats.scene.is_srgb());
    assert_eq!(formats.scratch, wgpu::TextureFormat::Rgba8Unorm);
    assert_eq!(formats.alpha_mode, wgpu::CompositeAlphaMode::Opaque);
    assert!(formats.is_sound());
}

#[test]
fn resizing_keeps_the_composed_target_within_its_size_class_and_still_draws() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let configure = |renderer: &mut zgui_render_wgpu::WgpuRenderer, side| {
        renderer.configure(RenderTarget::new(Size::new(side, side), Scale::new(1.0)));
    };
    let small = renderer.memory().targets;
    configure(&mut renderer, 100);
    assert_eq!(renderer.memory().targets, small);

    configure(&mut renderer, 200);
    let medium = renderer.memory().targets;
    assert!(medium > small);
    configure(&mut renderer, 250);
    assert_eq!(renderer.memory().targets, medium);

    // Past it: reallocated, and the frame after it still composes correctly at the new extent.
    configure(&mut renderer, 300);
    assert!(renderer.memory().targets > medium);

    let mut scene = Scene::new();
    scene.begin_frame(Size::new(300, 300));
    let fill = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(255, 0, 0)));
    scene.push_quad(Quad::filled(rect(0.0, 0.0, 300.0, 300.0), fill));
    scene.finish(&DamageSet::full());
    let pixels = present(&mut renderer, &scene);
    assert_eq!(pixels.size(), Size::new(300, 300));
    assert_eq!(pixels.rgba(299, 299), [255, 0, 0, 255], "the far corner");
}

#[test]
fn narrow_surfaces_commit_only_their_composed_size_class() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let mut scene = Scene::new();
    for (w, h, bytes) in [
        (1920, 32, 524_288),
        (1280, 32, 327_680),
        (3840, 96, 1_966_080),
        (48, 1080, 327_680),
        (1920, 1080, 10_485_760),
    ] {
        renderer.release_composed_target();
        let size = Size::new(w, h);
        renderer.configure(RenderTarget::new(size, Scale::new(1.0)));
        scene.begin_frame(size);
        scene.finish(&DamageSet::full());
        assert!(matches!(
            renderer.draw(&scene, &DamageSet::new()),
            zgui_render::FrameOutcome::Presented(_)
        ));
        assert_eq!(renderer.memory().targets, bytes, "{w}x{h}");
    }
}

#[test]
fn narrow_size_class_boundaries_do_not_thrash_during_resize() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    for (boundary, bytes) in [(32, 1024 * 64), (64, 1024 * 128), (128, 1024 * 256)] {
        for height in [
            boundary + 1,
            boundary,
            boundary - 1,
            boundary + 1,
            boundary - 1,
        ] {
            renderer.configure(RenderTarget::new(Size::new(256, height), Scale::new(1.0)));
            assert_eq!(renderer.memory().targets, bytes, "height {height}");
        }
    }
}

fn two_color_scene(size: Size<i32, zgui_geom::Device>, damage: &DamageSet) -> Scene {
    let mut scene = Scene::new();
    scene.begin_frame(size);
    let red = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(255, 0, 0)));
    let blue = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(0, 0, 255)));
    scene.push_quad(Quad::filled(rect(0.0, 0.0, 64.0, 128.0), red));
    scene.push_quad(Quad::filled(
        rect(64.0, 0.0, (size.width - 64) as f32, 128.0),
        blue,
    ));
    scene.finish(damage);
    scene
}

#[test]
fn two_allocating_resizes_carry_the_last_drawn_pixels() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let original = two_color_scene(target().size, &DamageSet::full());
    present(&mut renderer, &original);
    let carried_bytes = renderer.memory().targets;
    for width in [200, 300] {
        renderer.configure(RenderTarget::new(Size::new(width, SIDE), Scale::new(1.0)));
    }
    let active_300 = (512 * SIDE * 4) as u64;
    assert_eq!(
        renderer.memory().targets,
        active_300 + carried_bytes,
        "memory().targets must include carried_bytes() until draw() carries the old allocation"
    );

    let mut exposed = DamageSet::new();
    exposed.absorb(zgui_geom::Rect::new(
        zgui_geom::Point::new(SIDE, 0),
        Size::new(300 - SIDE, SIDE),
    ));
    let scene = two_color_scene(Size::new(300, SIDE), &exposed);
    assert!(matches!(
        renderer.draw(&scene, &exposed),
        zgui_render::FrameOutcome::Presented(_)
    ));
    assert_eq!(
        renderer.memory().targets,
        active_300,
        "carried allocation must be dropped once draw() completes the carry"
    );
    let carried = renderer.read_presented().expect("offscreen pixels");
    assert_eq!(carried.rgba(8, 8), [255, 0, 0, 255]);
    assert_eq!(carried.rgba(299, 8), [0, 0, 255, 255]);
    assert_eq!(carried, present(&mut renderer, &scene));
}

#[test]
fn releasing_composed_drops_both_allocations_and_repaints_undamaged_input() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let scene = two_color_scene(target().size, &DamageSet::new());
    let before = present(&mut renderer, &scene);
    let original = renderer.memory().targets;
    renderer.set_present_gate(Box::new(|| false));
    assert_eq!(
        renderer.draw(&scene, &DamageSet::full()),
        zgui_render::FrameOutcome::Skipped(zgui_render::SkipReason::Held)
    );
    renderer.configure(RenderTarget::new(Size::new(200, SIDE), Scale::new(1.0)));
    let expected_resized = (256 * SIDE * 4) as u64;
    let before_release = renderer.memory().targets;
    assert_eq!(before_release, original + expected_resized);
    let freed = renderer.release_composed_target();
    let after_release = renderer.memory().targets;
    assert_eq!(after_release, 0);
    assert_eq!(freed, before_release - after_release);
    assert_eq!(renderer.release_composed_target(), 0);
    assert_eq!(renderer.read_composed().size(), Size::new(0, 0));
    assert!(!renderer.shifts_composed_pixels());
    assert!(!matches!(
        renderer.present_held(),
        zgui_render::FrameOutcome::Presented(_)
    ));
    renderer.configure(target());
    assert_eq!(
        renderer.memory().targets,
        0,
        "configure must not reallocate"
    );

    renderer.set_present_gate(Box::new(|| true));
    let zgui_render::FrameOutcome::Presented(stats) = renderer.draw(&scene, &DamageSet::new())
    else {
        panic!("a released target needs a new frame even with no incoming damage");
    };
    assert_eq!(stats.damage_px, (SIDE * SIDE) as u64);
    assert_eq!(renderer.read_presented().expect("offscreen pixels"), before);
}

#[test]
fn idle_trim_releases_effect_uniforms_and_readback_staging() {
    use std::sync::LazyLock;
    use zgui_render_wgpu::{EffectProgram, ParamsField, ParamsLayout, Pixels};
    use zgui_scene::{ShadedQuad, ShaderParams, ShaderReads};
    use zgui_wgsl::ShaderMode;

    static SOURCE: LazyLock<String> = LazyLock::new(|| {
        zgui_wgsl::effect(
            ShaderMode::Paint,
            "
            struct Params { color: vec4<f32> }
            fn shade(input: ShaderInput, params: Params) -> vec4<f32> { return params.color; }
            ",
        )
    });
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let mode = ShaderMode::Paint;
    let id = zgui_scene::declare_shader("idle-trim-test", mode, ShaderReads::NOTHING, &[], 0.0);
    zgui_render_wgpu::declare(
        id,
        EffectProgram {
            mode,
            label: "test.idle-trim",
            representation: &[],
            source: &SOURCE,
            params: ParamsLayout {
                size: 16,
                fields: &[ParamsField {
                    name: "color",
                    offset: 0,
                    size: 16,
                }],
            },
        },
    );
    let mut scene = Scene::new();
    scene.begin_frame(target().size);
    renderer.release_idle_resources();
    let idle = renderer.memory().buffers;

    let params = [1.0_f32, 0.0, 0.0, 1.0].map(f32::to_ne_bytes);
    let slot = scene
        .shader_params
        .intern(ShaderParams::of(params.as_flattened()));
    scene.push_shaded(ShadedQuad::new(rect(0.0, 0.0, 48.0, 48.0), id, slot));
    scene.finish(&DamageSet::full());
    let before = present(&mut renderer, &scene);
    assert_eq!(
        before.rgba(24, 24),
        [255, 0, 0, 255],
        "the shader read its uniform"
    );
    assert!(renderer.release_idle_resources() > 0);
    assert_eq!(
        renderer.memory().buffers,
        idle,
        "effect uniforms survived trim"
    );

    let mut banded = Pixels::nothing();
    assert!(renderer.read_presented_bands(&mut banded, &[]));
    assert_eq!(banded, before);
    let staging_bytes = renderer.memory().buffers - idle;
    assert_eq!(staging_bytes, 65_536);
    assert_eq!(renderer.release_idle_resources(), staging_bytes);
    assert_eq!(renderer.memory().buffers, idle);
    assert_eq!(present(&mut renderer, &scene), before);
}

#[test]
fn idle_buffer_trimming_reuploads_retained_side_tables() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    let fill = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(233, 71, 29)));
    scene.push_quad(Quad::filled(rect(8.0, 8.0, 48.0, 48.0), fill));
    scene.finish(&DamageSet::full());

    assert_eq!(
        present(&mut renderer, &scene).rgba(24, 24),
        [233, 71, 29, 255]
    );
    renderer.release_idle_resources();
    assert_eq!(
        present(&mut renderer, &scene).rgba(24, 24),
        [233, 71, 29, 255],
        "an unchanged paint table was restored after its GPU allocation was trimmed"
    );
}

#[test]
fn only_a_frame_that_will_be_presented_tells_the_compositor_it_is_coming() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _device = device_lock();
    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    let built = Builder::new()
        .with_pre_present(Box::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }))
        .offscreen(target(), wgpu::TextureFormat::Bgra8Unorm, false);
    let Ok(mut renderer) = built else {
        return;
    };

    assert_eq!(
        notified.load(Ordering::Relaxed),
        0,
        "nothing is announced before a frame is drawn"
    );

    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    scene.finish(&DamageSet::full());

    for answer in [
        Acquisition::Timeout,
        Acquisition::Occluded,
        Acquisition::Outdated,
        Acquisition::Lost,
        Acquisition::Validation,
    ] {
        renderer.inject_surface_fault(answer, 1);
        renderer.draw(&scene, &DamageSet::full());
        assert_eq!(
            notified.load(Ordering::Relaxed),
            0,
            "a {answer:?} acquisition announced a frame that cannot be presented"
        );
    }

    renderer.draw(&scene, &DamageSet::new());
    assert_eq!(
        notified.load(Ordering::Relaxed),
        1,
        "the successful retry did not present the composed target after the failures"
    );

    renderer.inject_surface_fault(Acquisition::Suboptimal, 1);
    renderer.draw(&scene, &DamageSet::full());
    assert_eq!(
        notified.load(Ordering::Relaxed),
        2,
        "a suboptimal texture is still presented and must be announced"
    );
}

#[test]
fn a_frame_the_platform_is_not_ready_for_is_held_and_presented_later() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use zgui_render::{FrameOutcome, SkipReason};

    let _device = device_lock();
    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    let built = Builder::new()
        .with_pre_present(Box::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }))
        .offscreen(target(), wgpu::TextureFormat::Bgra8Unorm, false);
    let Ok(mut renderer) = built else {
        return;
    };
    let ready = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&ready);
    renderer.set_present_gate(Box::new(move || gate.load(Ordering::Relaxed)));

    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    scene.finish(&DamageSet::full());

    let outcome = renderer.draw(&scene, &DamageSet::full());
    assert_eq!(outcome, FrameOutcome::Skipped(SkipReason::Held));
    assert!(
        outcome.retires_damage(),
        "the held frame's work was submitted"
    );
    assert_eq!(
        notified.load(Ordering::Relaxed),
        0,
        "a held frame was announced"
    );

    assert!(matches!(
        renderer.present_held(),
        FrameOutcome::Presented(_)
    ));
    assert_eq!(notified.load(Ordering::Relaxed), 1);
    assert_eq!(
        renderer.present_held(),
        FrameOutcome::Skipped(SkipReason::Undamaged),
        "one held frame was presented twice"
    );

    // A configure between the two makes the held frame obsolete.
    assert_eq!(
        renderer.draw(&scene, &DamageSet::full()),
        FrameOutcome::Skipped(SkipReason::Held)
    );
    renderer.configure(RenderTarget::new(
        Size::new(SIDE + 8, SIDE),
        Scale::new(1.0),
    ));
    assert!(!matches!(
        renderer.present_held(),
        FrameOutcome::Presented(_)
    ));
    assert_eq!(notified.load(Ordering::Relaxed), 1);

    // The composed target still owes the surface, so an undamaged frame presents it.
    ready.store(true, Ordering::Relaxed);
    assert!(matches!(
        renderer.draw(&scene, &DamageSet::new()),
        FrameOutcome::Presented(_)
    ));
}

#[test]
fn an_empty_scene_composes_a_frame_that_holds_nothing() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    scene.finish(&DamageSet::full());

    let outcome = renderer.draw(&scene, &DamageSet::full());
    let stats = outcome.stats().expect("the frame reached its target");
    assert_eq!(
        stats.draw_calls, 2,
        "clearing the one damaged rectangle, then the copy to the surface"
    );
    assert!(outcome.retires_damage());

    let pixels = renderer
        .read_presented()
        .expect("a stand-in surface can be read back");
    assert_eq!(pixels.rgba(64, 64), [0, 0, 0, 0], "nothing was drawn");
}

#[test]
fn an_external_texture_is_registered_under_a_handle_of_the_renderers_own() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let first = renderer.register_external(zgui_render::ExternalTexture {
        id: zgui_scene::ExternalTextureId(7),
        handle: zgui_render::TextureHandle(0),
        size: Size::new(16, 16),
        premultiplied: true,
    });
    let second = renderer.register_external(zgui_render::ExternalTexture {
        id: zgui_scene::ExternalTextureId(8),
        handle: zgui_render::TextureHandle(0),
        size: Size::new(16, 16),
        premultiplied: true,
    });
    assert_ne!(
        first, second,
        "two textures do not share one handle, whatever the caller passed in"
    );
    renderer.release_external(first);
}

#[test]
fn what_the_renderer_holds_is_reported_in_the_parts_a_budget_is_written_against() {
    let Some(renderer) = plain_renderer() else {
        return;
    };
    let memory = renderer.memory();
    // The composed target is allocated at its size class, four bytes to the texel. Asserting the
    // figure rather than that it is positive is what catches it being reported in the units a
    // device budgets a render pass in — eight bytes for a four-byte texel — which would put every
    // memory budget out by a factor of two against an atlas measured in real bytes.
    let class = zgui_render_wgpu::target::scene_texture::composed_size_class(SIDE) as u64;
    assert_eq!(
        memory.targets,
        4 * class * class,
        "the composed target is held, and reported in the bytes it occupies"
    );
    assert!(memory.buffers > 0, "the instance buffers are held");
    assert_eq!(memory.atlases, 0, "nothing has been cached yet");
    assert_eq!(
        memory.total(),
        memory.fixed + memory.targets + memory.scratch + memory.atlases + memory.buffers
    );
}

#[test]
fn a_small_renderer_reserves_small_memory_blocks() {
    let Some(renderer) = plain_renderer() else {
        return;
    };
    // Only a backend with a block allocator gives a report.
    let Some(report) = renderer.gpu().device().generate_allocator_report() else {
        return;
    };
    // With wgpu's default hints, the first blocks are 128 MiB and 64 MiB.
    assert!(
        report.total_reserved_bytes <= 32 << 20,
        "a renderer that holds a few textures reserves {} bytes in {} blocks",
        report.total_reserved_bytes,
        report.blocks.len()
    );
}

#[test]
fn a_default_device_asks_for_no_timestamp_queries_and_times_nothing() {
    if zgui_render_wgpu::gpu::timing::requested() {
        eprintln!("skipped: GPU pass timing was asked for through the environment");
        return;
    }
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    assert!(
        !renderer
            .gpu()
            .device()
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY),
        "timestamp queries are asked for only when timing is on"
    );
    assert!(!renderer.gpu_timing_enabled());
    assert_eq!(renderer.gpu_timed_frames(), None);
    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    scene.finish(&DamageSet::full());
    present(&mut renderer, &scene);
    assert!(renderer.take_gpu_timings().is_empty());
}

#[test]
fn a_lost_device_is_rebuilt_and_the_frame_after_it_draws_the_same_pixels() {
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    renderer.set_group_precision(GroupPrecision::High);
    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    let fill = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(0, 200, 100)));
    scene.push_quad(Quad::filled(rect(16.0, 16.0, 64.0, 64.0), fill));
    scene.finish(&DamageSet::full());

    let before = present(&mut renderer, &scene);

    // The driver reports a loss on whatever thread it likes and the frame loop reads the flag, so
    // this is exactly what a real loss delivers to the renderer.
    renderer
        .gpu()
        .loss()
        .report(wgpu::DeviceLostReason::Unknown, "injected by a test");

    let outcome = renderer.draw(&scene, &DamageSet::full());
    assert_eq!(
        outcome,
        zgui_render::FrameOutcome::Recovered,
        "the frame that notices the loss rebuilds instead of drawing"
    );
    assert!(
        !renderer.gpu().loss().is_lost(),
        "the rebuilt device is not the lost one"
    );
    assert_eq!(
        renderer.memory().atlases,
        0,
        "nothing a device held survives it"
    );
    assert_eq!(
        renderer.group_precision(),
        GroupPrecision::High,
        "the group precision is a setting, and settings survive"
    );

    let after = present(&mut renderer, &scene);
    assert_eq!(
        before.max_difference(&after),
        0,
        "the frame after recovery draws what the frame before it drew"
    );
}

#[test]
fn two_hundred_frames_of_nested_groups_and_backdrops_hold_the_same_device_memory_as_five() {
    // Every isolated target is a lease rather than an allocation, so a frame that isolates four
    // groups, blurs each of them and frosts a panel over the lot has to cost the pool the same
    // targets on its two-hundredth frame as on its fifth. Measuring it over a run rather than
    // asserting that the pool has a release path is the difference between a leak that shows up in
    // a test and one that shows up as an out-of-memory an hour into a session.
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let scene = |step: i32| {
        let mut scene = Scene::new();
        scene.begin_frame(Size::new(SIDE, SIDE));
        let white = scene
            .paints
            .add(zgui_scene::Paint::Solid(opaque(255, 255, 255)));
        scene.push_quad(Quad::filled(
            rect(0.0, 0.0, SIDE as f32, SIDE as f32),
            white,
        ));
        let mut open: Vec<GroupBoundary> = Vec::new();
        for level in 0..4 {
            let boundary = GroupBoundary::start(
                rect(8.0 + level as f32, 8.0, 100.0, 100.0),
                0.7,
                zgui_scene::peniko::BlendMode::default(),
                [Filter::Blur(3.0), Filter::Contrast(1.2)]
                    .into_iter()
                    .collect(),
            );
            scene.push_group(boundary.clone());
            open.push(boundary);
        }
        let paint = scene
            .paints
            .add(zgui_scene::Paint::Solid(opaque((step * 7) as u8, 40, 90)));
        scene.push_quad(Quad::filled(rect(24.0, 24.0, 60.0, 60.0), paint));
        while let Some(boundary) = open.pop() {
            scene.push_group(boundary.end());
        }
        scene.push_backdrop(BackdropFilter::new(
            rect(20.0, 20.0, 60.0, 60.0),
            [Filter::Blur(5.0)].into_iter().collect(),
        ));
        scene.finish(&DamageSet::full());
        scene
    };

    for step in 0..5 {
        renderer.draw(&scene(step), &DamageSet::full());
    }
    let held = |memory: zgui_render::MemoryReport| memory.targets + memory.atlases + memory.scratch;
    let settled = held(renderer.memory());
    assert!(
        renderer.groups().peak() >= 4,
        "four levels were open at once, and the pool lent {}",
        renderer.groups().peak()
    );
    for step in 5..200 {
        renderer.draw(&scene(step), &DamageSet::full());
    }
    // The bound is one-sided because a leak shows as growth. The buffers are left out: the upload
    // belt keeps staging chunks up to a high-water mark that rises and falls with the driver's
    // completion timing, so in an optimised build it can sit above its early value without any
    // leak.
    assert!(
        held(renderer.memory()) <= settled,
        "a hundred and ninety-five more frames allocated nothing: {} <= {settled}",
        held(renderer.memory())
    );
    assert_eq!(renderer.groups().lent(), 0, "and every lease came back");
}

#[test]
fn sibling_backdrops_return_their_captures_before_the_next_one_is_taken() {
    // A backdrop copies what is beneath it and filters the copy. Each copy is a full-surface target,
    // so a copy held to the end of the frame makes the pool grow with the number of backdrops. At
    // the budget the pool then degrades every later target to half resolution.
    let Some(mut renderer) = plain_renderer() else {
        return;
    };
    let allocated = GroupPool::new(Size::new(SIDE, SIDE), 0)
        .allocated_extent(zgui_render_wgpu::TargetScale::Full);
    let one_full = u64::from(GroupPool::FORMAT.block_copy_size(None).unwrap_or(8))
        * allocated.width as u64
        * allocated.height as u64;
    renderer.set_group_budget(4 * one_full);

    let mut scene = Scene::new();
    scene.begin_frame(Size::new(SIDE, SIDE));
    let white = scene
        .paints
        .add(zgui_scene::Paint::Solid(opaque(255, 255, 255)));
    scene.push_quad(Quad::filled(
        rect(0.0, 0.0, SIDE as f32, SIDE as f32),
        white,
    ));
    for index in 0..12 {
        let (column, row) = ((index % 4) as f32, (index / 4) as f32);
        scene.push_backdrop(BackdropFilter::new(
            rect(4.0 + column * 30.0, 4.0 + row * 40.0, 24.0, 24.0),
            [Filter::Blur(2.0)].into_iter().collect(),
        ));
    }
    scene.finish(&DamageSet::full());
    present(&mut renderer, &scene);

    assert!(
        renderer.groups().peak() <= 3,
        "a copy and the two blur targets are all one backdrop needs at once, and the pool lent {}",
        renderer.groups().peak()
    );
    assert_eq!(
        renderer.groups().degraded(),
        0,
        "and no lease was reduced to half resolution"
    );
    assert_eq!(renderer.groups().lent(), 0);
}
