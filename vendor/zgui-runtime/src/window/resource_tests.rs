//! Scheduling gates pause actual codec jobs, not fabricated readiness records.
use std::{sync::Arc, time::{Duration, Instant}};
use zgui_platform_headless::Harness;
use zgui_render::Renderer;
use zgui_view::{AttrName, BuildCx, ClassName, DomHandle, ElementName, IntoView, View};
use crate::{App, ImagePolicy, ImageState, Runtime};

fn raster() -> Arc<[u8]> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 512, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 255].repeat(512)).unwrap();
    }
    bytes.into()
}

fn publish(app: &mut Harness<Runtime>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        while !app.app_mut().windows_mut()[0].poll_image_barrier() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        app.settle(8);
        if app.app().windows()[0].image_resources().resources.iter().all(|resource| {
            !resource.visible || matches!(resource.state, ImageState::Ready | ImageState::Canceled)
        }) { return; }
        assert!(Instant::now() < deadline);
    }
}

#[test]
fn delayed_dpr_decode_keeps_old_attachment_pending_then_source_replacement_retires_it() {
    let handler = App::new().with_size(400.0, 300.0)
        .with_stylesheet("image { display:block; width:64px; height:16px }")
        .with_image_policy(ImagePolicy::package_only([
            ("wide.png".into(), raster()),
            ("replacement.png".into(), Arc::from(include_bytes!("../../tests/fixtures/red2x2.png").as_slice())),
        ]))
        .with_renderer(Box::new(|_, target| {
            let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
            renderer.configure(target);
            Ok(Box::new(renderer))
        }))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(zgui_elements::image().class("picture").src(Some(String::from("wide.png"))).into_view().build(cx))
        }).unwrap();
    let mut app = Harness::new(handler);
    app.settle(8);
    publish(&mut app);
    let original = app.app().windows()[0].image_resources().resources[0].clone();
    let release = app.app().windows()[0].images.hold_next_for_tests();
    app.deliver_to_first(zgui_platform::SurfaceEvent::ScaleFactorChanged {
        scale_factor: 2.0,
        size: zgui_geom::Size::new(zgui_geom::DevicePx(800.0), zgui_geom::DevicePx(600.0)),
    });
    app.settle(8);
    let time = app.now();
    let frames = app.frames_requested();
    for _ in 0..16 {
        assert!(!app.app_mut().windows_mut()[0].poll_image_barrier());
        let waiting = app.app().windows()[0].image_resources().resources[0].clone();
        assert_eq!(waiting.id, original.id);
        assert_eq!(waiting.state, ImageState::Loading);
        assert!(waiting.requested_variant > waiting.attached_variant);
    }
    assert_eq!(app.now(), time);
    assert_eq!(app.frames_requested(), frames);
    let window = &app.app().windows()[0];
    let node = window.nodes_with_class("picture")[0];
    DomHandle::from_rc(window.dom().clone()).set_attribute(node, AttrName::new("src"), Some("replacement.png"));
    window.request_frame();
    app.settle(8);
    let before_release = app.app().windows()[0].image_resources();
    assert!(before_release.resources.iter().any(|resource| resource.id == original.id && resource.state == ImageState::Canceled));
    release.send(()).unwrap();
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources();
    let active = ready.resources.iter().find(|resource| resource.state == ImageState::Ready).unwrap();
    assert_eq!(active.source, "replacement.png");
    assert_ne!(active.id, original.id);
    assert!(active.attached_variant >= active.requested_variant);
    assert_eq!(app.now(), time);
    // Detachment follows the native document's frame-end retirement path.
    let window = &app.app().windows()[0];
    DomHandle::from_rc(window.dom().clone()).detach(node);
    window.request_frame();
    app.settle(8);
    assert!(app.app().windows()[0].image_resources().resources.iter().all(|resource| {
        resource.state == ImageState::Canceled && resource.attached_variant.is_none() && !resource.visible
    }));
    app.shut_down();
}

const LIVE_SOURCE: &str = "assets/live-policy-image.png";

fn live_window(bytes: Arc<[u8]>) -> Harness<Runtime> {
    let handler = App::new().with_size(400.0, 300.0)
        .with_stylesheet("image { display:block; width:64px; height:16px }")
        .with_image_policy(ImagePolicy::package_assets([(LIVE_SOURCE.into(), bytes)]))
        .with_renderer(Box::new(|_, target| {
            let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
            renderer.configure(target);
            Ok(Box::new(renderer))
        }))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(zgui_elements::image().class("picture")
                .src(Some(String::from(LIVE_SOURCE))).into_view().build(cx))
        }).unwrap();
    Harness::new(handler)
}

/// Ordinary reactive/native wakes must suffice: this never calls the strict publication barrier.
fn await_live_image(app: &mut Harness<Runtime>) -> crate::ImageResource {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.settle(8);
        let resources = app.app().windows()[0].image_resources();
        assert!(resources.failures.is_empty(), "{resources:?}");
        assert!(resources.graphics_failure.is_none(), "{resources:?}");
        if let Some(image) = resources.resources.iter().find(|image| {
            image.source == LIVE_SOURCE && image.state != ImageState::Canceled
        }) {
            assert_ne!(image.state, ImageState::Failed, "{resources:?}");
            if image.state == ImageState::Ready {
                assert!(image.uploaded);
                return image.clone();
            }
        }
        assert!(Instant::now() < deadline, "live package image never rendered: {resources:?}");
        std::thread::yield_now();
    }
}

fn replace_live_owner(app: &mut Harness<Runtime>, bytes: Arc<[u8]>) {
    let window = &mut app.app_mut().windows_mut()[0];
    let dom = DomHandle::from_rc(window.dom().clone());
    let old = window.nodes_with_class("picture")[0];
    let parent = dom.parent(old).unwrap();
    dom.set_attribute(old, AttrName::new("src"), Some("old-before-mount.png"));
    let start = window.image_source_checkpoint();
    let image = dom.create_element(ElementName::new("image"));
    dom.set_classes(image, &[ClassName::new("picture")]);
    dom.set_attribute(image, AttrName::new("src"), Some(LIVE_SOURCE));
    dom.insert(parent, image, None);
    let mount_writes = window.seal_image_source_writes(start);
    dom.set_attribute(old, AttrName::new("src"), Some("old-after-mount.png"));
    dom.detach(old);
    window.replace_image_policy_with_mount_writes(
        ImagePolicy::package_assets([(LIVE_SOURCE.into(), bytes)]),
        mount_writes,
    );
    assert!(window.image_resources().resources.iter().all(|image| image.state == ImageState::Canceled));
    assert_eq!(window.images.held_bytes(), 0, "the retired package cannot remain in the loader cache");
}

fn blue_png() -> Arc<[u8]> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&[0, 0, 255, 255].repeat(4)).unwrap();
    }
    bytes.into()
}

#[test]
fn live_package_images_publish_asynchronously_and_same_path_reload_uses_new_bytes() {
    let red: Arc<[u8]> = Arc::from(include_bytes!("../../tests/fixtures/red2x2.png").as_slice());
    let mut app = live_window(Arc::clone(&red));
    let first = await_live_image(&mut app);
    let first_texels = app.app().windows()[0].images.decoded_texels_for_tests(LIVE_SOURCE).unwrap();
    assert_eq!(&first_texels[..4], &[255, 0, 0, 255]);

    replace_live_owner(&mut app, blue_png());
    let second = await_live_image(&mut app);
    assert_ne!(first.id, second.id);
    assert!(second.generation > first.generation);
    assert_eq!(second.source, first.source, "the package path deliberately stays identical");
    let second_texels = app.app().windows()[0].images.decoded_texels_for_tests(LIVE_SOURCE).unwrap();
    assert_eq!(&second_texels[..4], &[0, 0, 255, 255], "real native decoding must use the new package generation");
    assert_eq!(&first_texels[..4], &[255, 0, 0, 255], "previous immutable readers retain their own bytes");

    // Hold an actual old-generation re-decode across the next owner replacement. Canceling
    // publication must not wait for its blocking worker, nor let its same-path bytes attach.
    let release_old = app.app().windows()[0].images.hold_next_for_tests();
    app.app_mut().windows_mut()[0].forget_caches();
    app.settle(8);
    replace_live_owner(&mut app, red);
    let third = await_live_image(&mut app);
    assert!(third.generation > second.generation);
    release_old.send(()).unwrap();
    app.settle(8);
    let third_texels = app.app().windows()[0].images.decoded_texels_for_tests(LIVE_SOURCE).unwrap();
    assert_eq!(&third_texels[..4], &[255, 0, 0, 255]);
    app.shut_down();
}

#[test]
fn retained_swap_placeholder_tiles_share_safely_and_free_on_completion_or_forget() {
    let red: Arc<[u8]> = Arc::from(include_bytes!("../../tests/fixtures/red2x2.png").as_slice());
    let blue = blue_png();
    let blobs = crate::ImageBlobs::new(21);
    let b1 = blobs.register(Arc::clone(&red)).unwrap();
    let b1_for_view = b1.clone();
    let handler = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(
            "column { display:flex; flex-direction:column } \
             image { display:block; width:32px; height:32px } \
             image.second { clip-path:circle(50%) }",
        )
        .with_image_policy(ImagePolicy::package_only([]).with_blobs(blobs.clone()))
        .with_renderer(Box::new(|_, target| {
            let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
            renderer.configure(target);
            Ok(Box::new(renderer))
        }))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::column()
                    .child(zgui_elements::image().class("first").src(Some(b1_for_view.clone())))
                    .child(zgui_elements::image().class("second").src(Some(b1_for_view.clone())))
                    .into_view()
                    .build(cx),
            )
        })
        .unwrap();
    let mut app = Harness::new(handler);
    app.settle(8);
    publish(&mut app);

    let (n1, n2, k1, k2, h1) = {
        let window = &app.app().windows()[0];
        let n1 = window.nodes_with_class("first")[0];
        let n2 = window.nodes_with_class("second")[0];
        let k1 = zgui_view_dom::id::to_document(n1).unwrap();
        let k2 = zgui_view_dom::id::to_document(n2).unwrap();
        let h1 = window.images.attached_handle_for_tests(k1).unwrap();
        assert_eq!(window.images.attached_handle_for_tests(k2), Some(h1));
        assert!(window.content.image_tile_resident(h1));
        (n1, n2, k1, k2, h1)
    };

    // Detaching one node after starting a swap must keep the shared tile alive for its sibling.
    let b2 = blobs.register(Arc::clone(&blue)).unwrap();
    {
        let window = &app.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        dom.set_attribute(n1, AttrName::new("src"), Some(&b2));
        window.request_frame();
    }
    app.settle(8);
    {
        let window = &app.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        dom.set_attribute(n1, AttrName::new("src"), None);
        window.request_frame();
    }
    app.settle(8);
    {
        let window = &app.app().windows()[0];
        assert_eq!(window.images.attached_handle_for_tests(k1), None);
        assert_eq!(window.images.attached_handle_for_tests(k2), Some(h1));
        assert!(window.content.image_tile_resident(h1));
    }

    // Swapping the last holder with same-turn old-blob release keeps h1 resident until b2 lands,
    // then immediately frees h1 from the atlas once h2 replaces it.
    let b2_fresh = blobs.register(Arc::clone(&blue)).unwrap();
    {
        let window = &app.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        dom.set_attribute(n2, AttrName::new("src"), Some(&b2_fresh));
        window.request_frame();
    }
    assert!(blobs.release(&b1));
    app.settle(8);
    {
        let window = &app.app().windows()[0];
        assert_eq!(window.images.attached_handle_for_tests(k2), Some(h1));
        assert!(window.content.image_tile_resident(h1));
    }
    publish(&mut app);
    let h2 = {
        let window = &app.app().windows()[0];
        let h2 = window.images.attached_handle_for_tests(k2).unwrap();
        assert_ne!(h2, h1);
        assert!(window.content.image_tile_resident(h2));
        assert!(
            !window.content.image_tile_resident(h1),
            "released placeholder tile must be freed once replacement attaches"
        );
        h2
    };

    // Swapping a clip-path-only holder must also free its derived clipped tile after paint drops
    // the replay hold.
    let b3 = blobs.register(Arc::clone(&red)).unwrap();
    {
        let window = &app.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        dom.set_attribute(n2, AttrName::new("src"), Some(&b3));
        window.request_frame();
    }
    assert!(blobs.release(&b2_fresh));
    app.settle(8);
    assert!(app.app().windows()[0].content.image_tile_resident(h2));
    publish(&mut app);
    let h3 = {
        let window = &app.app().windows()[0];
        let h3 = window.images.attached_handle_for_tests(k2).unwrap();
        assert_ne!(h3, h2);
        assert!(window.content.image_tile_resident(h3));
        assert!(
            !window.content.image_tile_resident(h2),
            "released clipped placeholder tile must be freed after paint replaces it"
        );
        h3
    };

    // Forgetting caches while holding a released placeholder must clear both attachment and tile.
    let b4 = blobs.register(Arc::clone(&blue)).unwrap();
    {
        let window = &app.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        dom.set_attribute(n2, AttrName::new("src"), Some(&b4));
        window.request_frame();
    }
    assert!(blobs.release(&b3));
    app.settle(8);
    assert!(app.app().windows()[0].content.image_tile_resident(h3));
    app.app_mut().windows_mut()[0].forget_caches();
    {
        let window = &app.app().windows()[0];
        assert_eq!(window.images.attached_handle_for_tests(k2), None);
        assert!(
            !window.content.image_tile_resident(h3),
            "forget_caches must drop tiles retained only as swap placeholders"
        );
    }
    app.shut_down();
}

fn solid_rgba(width: u32, height: u32, rgba: [u8; 4]) -> Arc<Vec<u8>> {
    Arc::new(rgba.repeat((width * height) as usize))
}

fn open_atlas_test_window(
    width: f32,
    height: f32,
    role: zgui_platform::SurfaceRole,
    css: &str,
    blobs: crate::ImageBlobs,
    sources: Vec<(&'static str, String)>,
) -> Harness<Runtime> {
    let mut app = App::new()
        .with_size(width, height)
        .with_stylesheet(css)
        .with_image_policy(ImagePolicy::package_only([]).with_blobs(blobs))
        .with_renderer(Box::new(|_, target| {
            let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
            renderer.configure(target);
            Ok(Box::new(renderer))
        }));
    app.attributes_mut().role = role;
    let handler = app
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let mut col = zgui_elements::column().class("host");
            for (class, src) in &sources {
                col = col.child(zgui_elements::image().class(*class).src(Some(src.clone())));
            }
            Box::new(col.into_view().build(cx))
        })
        .unwrap();
    Harness::new(handler)
}

#[test]
fn small_layer_atlas_baseline_scales_pages_and_preserves_oversize_mipped_and_toplevel_behavior() {
    let layer_role = || {
        zgui_platform::SurfaceRole::Layer(zgui_platform::LayerPlacement::new(
            zgui_platform::Layer::Top,
        ))
    };

    // 1. Empty pool allocates zero atlas textures regardless of baseline.
    let mut empty_layer = open_atlas_test_window(
        640.0,
        36.0,
        layer_role(),
        "column { display:flex; }",
        crate::ImageBlobs::new(100),
        Vec::new(),
    );
    empty_layer.settle(8);
    {
        let window = &empty_layer.app().windows()[0];
        assert_eq!(window.content.atlas().limits().texture_size, 1024);
        assert_eq!(window.content.atlas().initial_texture_size(), Some(256));
        assert_eq!(
            window.content.atlas().limits().soft_bytes,
            Some(crate::window::ATLAS_SOFT_BYTES),
        );
        assert_eq!(window.content.report().textures, 0);
        assert_eq!(window.content.resident_bytes(), 0);
    }
    empty_layer.shut_down();

    // 2. Small strip layer with one small image allocates a single 256×256 RGBA8 page (262,144 B).
    let blobs = crate::ImageBlobs::new(101);
    let icon = blobs
        .register_raw_rgba(32, 32, solid_rgba(32, 32, [255, 0, 0, 255]), true)
        .unwrap();
    let mut small_layer = open_atlas_test_window(
        640.0,
        36.0,
        layer_role(),
        "column { display:flex; flex-direction:row; } image { display:block; width:32px; height:32px; }",
        blobs.clone(),
        vec![("icon", icon)],
    );
    small_layer.settle(8);
    let icon_handle = {
        let window = &small_layer.app().windows()[0];
        let node = window.nodes_with_class("icon")[0];
        let key = zgui_view_dom::id::to_document(node).unwrap();
        let handle = window.images.attached_handle_for_tests(key).unwrap();
        assert!(window.content.image_tile_resident(handle));
        assert_eq!(window.content.report().textures, 1);
        assert_eq!(window.content.resident_bytes(), 256 * 256 * 4);
        assert_eq!(
            window.memory_snapshot().atlas_logical.total_logical_bytes,
            262_144,
        );
        handle
    };

    // 3. Unmipped tile > 256px (300×300 <= 512px) grows the second shelf page to 512×512
    // cleanly alongside the 256px shelf page without dropping existing tiles or jumping to 1024×1024.
    let oversize = blobs
        .register_raw_rgba(300, 300, solid_rgba(300, 300, [0, 255, 0, 255]), true)
        .unwrap();
    {
        let window = &small_layer.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        let parent = dom.parent(window.nodes_with_class("icon")[0]).unwrap();
        let node = dom.create_element(ElementName::new("image"));
        dom.set_classes(node, &[ClassName::new("oversize")]);
        dom.set_attribute(node, AttrName::new("src"), Some(&oversize));
        dom.insert(parent, node, None);
        window.request_frame();
    }
    small_layer.settle(8);
    let oversize_handle = {
        let window = &small_layer.app().windows()[0];
        let node = window.nodes_with_class("oversize")[0];
        let key = zgui_view_dom::id::to_document(node).unwrap();
        let handle = window.images.attached_handle_for_tests(key).unwrap();
        assert!(window.content.image_tile_resident(icon_handle));
        assert!(window.content.image_tile_resident(handle));
        assert_eq!(window.content.report().textures, 2);
        let added_bytes = window.content.resident_bytes() - 256 * 256 * 4;
        assert_eq!(
            added_bytes,
            512 * 512 * 4,
            "second shelf page on a 256px-initial layer should grow to 512x512, got {added_bytes} bytes",
        );
        handle
    };

    // 4. Standalone mipped image > 512px (600×600) succeeds on a 256px-baseline layer.
    let mipped = blobs
        .register_raw_rgba(600, 600, solid_rgba(600, 600, [0, 0, 255, 255]), true)
        .unwrap();
    let bytes_before_mipped = small_layer.app().windows()[0].content.resident_bytes();
    {
        let window = &small_layer.app().windows()[0];
        let dom = DomHandle::from_rc(window.dom().clone());
        let parent = dom.parent(window.nodes_with_class("icon")[0]).unwrap();
        let node = dom.create_element(ElementName::new("image"));
        dom.set_classes(node, &[ClassName::new("mipped")]);
        dom.set_attribute(node, AttrName::new("src"), Some(&mipped));
        dom.insert(parent, node, None);
        window.request_frame();
    }
    small_layer.settle(8);
    {
        let window = &small_layer.app().windows()[0];
        let node = window.nodes_with_class("mipped")[0];
        let key = zgui_view_dom::id::to_document(node).unwrap();
        let mipped_handle = window.images.attached_handle_for_tests(key).unwrap();
        assert!(window.content.image_tile_resident(icon_handle));
        assert!(window.content.image_tile_resident(oversize_handle));
        assert!(window.content.image_tile_resident(mipped_handle));
        assert_eq!(window.content.report().textures, 3);
        assert_eq!(
            window.content.resident_bytes() - bytes_before_mipped,
            600 * 600 * 4,
        );
    }
    small_layer.shut_down();

    // 5. Overflowing a 256px shelf page grows subsequent pages (256 -> 512 -> 1024) so multiple
    //    140×140 tiles pack cleanly without burning one 256px page per tile.
    let overflow_blobs = crate::ImageBlobs::new(102);
    let tile_a = overflow_blobs
        .register_raw_rgba(140, 140, solid_rgba(140, 140, [255, 10, 10, 255]), true)
        .unwrap();
    let tile_b = overflow_blobs
        .register_raw_rgba(140, 140, solid_rgba(140, 140, [10, 255, 10, 255]), true)
        .unwrap();
    let tile_c = overflow_blobs
        .register_raw_rgba(140, 140, solid_rgba(140, 140, [10, 10, 255, 255]), true)
        .unwrap();
    let mut overflow_layer = open_atlas_test_window(
        640.0,
        36.0,
        layer_role(),
        "column { display:flex; flex-direction:row; } image { display:block; width:140px; height:140px; }",
        overflow_blobs,
        vec![("a", tile_a), ("b", tile_b), ("c", tile_c)],
    );
    overflow_layer.settle(8);
    {
        let window = &overflow_layer.app().windows()[0];
        assert_eq!(window.content.atlas().limits().texture_size, 1024);
        assert_eq!(window.content.atlas().initial_texture_size(), Some(256));
        assert_eq!(window.content.report().textures, 2);
        assert_eq!(
            window.content.resident_bytes(),
            (256 * 256 + 512 * 512) * 4,
            "tile A takes 256x256, while tiles B and C pack into the grown 512x512 page",
        );
        for class in ["a", "b", "c"] {
            let node = window.nodes_with_class(class)[0];
            let key = zgui_view_dom::id::to_document(node).unwrap();
            let handle = window.images.attached_handle_for_tests(key).unwrap();
            assert!(
                window.content.image_tile_resident(handle),
                "tile {class} must remain resident after adaptive shelf page growth",
            );
        }
    }
    overflow_layer.shut_down();

    // 6. Resizing a small layer larger clears the 256px initial override so new pools immediately
    //    allocate full 1024×1024 pages instead of remaining stuck at 256px.
    let resize_blobs = crate::ImageBlobs::new(104);
    let resize_icon = resize_blobs
        .register_raw_rgba(32, 32, solid_rgba(32, 32, [0, 200, 255, 255]), true)
        .unwrap();
    let mut resized_layer = open_atlas_test_window(
        640.0,
        36.0,
        layer_role(),
        "column { display:flex; } image { display:block; width:32px; height:32px; }",
        resize_blobs,
        Vec::new(),
    );
    resized_layer.settle(8);
    assert_eq!(
        resized_layer.app().windows()[0]
            .content
            .atlas()
            .initial_texture_size(),
        Some(256)
    );
    resized_layer.deliver_to_first(zgui_platform::SurfaceEvent::Resized(zgui_geom::Size::new(
        zgui_geom::DevicePx(1280.0),
        zgui_geom::DevicePx(720.0),
    )));
    resized_layer.settle(8);
    {
        let window = &resized_layer.app().windows()[0];
        assert_eq!(window.content.atlas().initial_texture_size(), None);
        let dom = DomHandle::from_rc(window.dom().clone());
        let parent = window.nodes_with_class("host")[0];
        let node = dom.create_element(ElementName::new("image"));
        dom.set_classes(node, &[ClassName::new("icon")]);
        dom.set_attribute(node, AttrName::new("src"), Some(&resize_icon));
        dom.insert(parent, node, None);
        window.request_frame();
    }
    resized_layer.settle(8);
    {
        let window = &resized_layer.app().windows()[0];
        assert_eq!(window.content.report().textures, 1);
        assert_eq!(window.content.resident_bytes(), 1024 * 1024 * 4);
    }
    resized_layer.shut_down();

    // 7. Toplevel window retains the 1024×1024 baseline even at strip dimensions.
    let toplevel_blobs = crate::ImageBlobs::new(103);
    let toplevel_icon = toplevel_blobs
        .register_raw_rgba(32, 32, solid_rgba(32, 32, [255, 255, 0, 255]), true)
        .unwrap();
    let mut toplevel = open_atlas_test_window(
        640.0,
        36.0,
        zgui_platform::SurfaceRole::Toplevel,
        "column { display:flex; } image { display:block; width:32px; height:32px; }",
        toplevel_blobs,
        vec![("icon", toplevel_icon)],
    );
    toplevel.settle(8);
    {
        let window = &toplevel.app().windows()[0];
        assert_eq!(window.content.atlas().limits().texture_size, 1024);
        assert_eq!(window.content.atlas().initial_texture_size(), None);
        assert_eq!(window.content.report().textures, 1);
        assert_eq!(window.content.resident_bytes(), 1024 * 1024 * 4);
    }
    toplevel.shut_down();
}
