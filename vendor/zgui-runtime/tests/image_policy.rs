//! Strict source authority and readiness through real native layout, codecs and attachment.
mod support;

use std::{sync::Arc, time::{Duration, Instant}};
use zgui_platform_headless::Harness;
use zgui_runtime::{
    App, ImageBlobs, ImagePolicy, ImageState, Runtime,
    budget::{BufferIdentity, DecodedBufferSnapshot},
};
use zgui_view::{AttrName, BuildCx, DomHandle, IntoView, View};

const RED: &[u8] = include_bytes!("fixtures/red2x2.png");
const CSS: &str = "root { display:block } image { display:block; width:64px; height:16px }";

fn window(src: &str, css: &str, assets: Vec<(String, Arc<[u8]>)>) -> Harness<Runtime> {
    window_with_policy(src, css, ImagePolicy::package_only(assets))
}

fn window_with_policy(src: &str, css: &str, policy: ImagePolicy) -> Harness<Runtime> {
    let src = src.to_owned();
    let handler = App::new().with_size(400.0, 300.0).with_stylesheet(css)
        .with_renderer(Box::new(support::capture))
        .with_image_policy(policy)
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(zgui_elements::image().class("picture").src(Some(src.clone())).into_view().build(cx))
        }).unwrap();
    Harness::new(handler)
}

fn set_src(app: &mut Harness<Runtime>, src: Option<&str>) {
    let window = &app.app().windows()[0];
    let node = window.nodes_with_class("picture")[0];
    DomHandle::from_rc(window.dom().clone()).set_attribute(node, AttrName::new("src"), src);
    // Direct fixture DOM writes are outside a native host turn: the fixture owns the redraw.
    window.request_frame();
}

/// Waiting touches only native worker channels. No app time, native frame or RAF can run here.
fn barrier(app: &mut Harness<Runtime>) {
    let now = app.now();
    let frames = app.frames_requested();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !app.app_mut().windows_mut()[0].poll_image_barrier() {
        assert!(Instant::now() < deadline, "native image workers stalled");
        std::thread::yield_now();
    }
    assert_eq!(app.now(), now);
    assert_eq!(app.frames_requested(), frames);
}

fn publish(app: &mut Harness<Runtime>) {
    for _ in 0..8 {
        barrier(app);
        app.settle(8);
        if app.app().windows()[0].image_resources().resources.iter().all(|resource| {
            !resource.visible || matches!(resource.state, ImageState::Ready | ImageState::Failed | ImageState::Canceled)
        }) { return; }
    }
    panic!("native resources never settled: {:?}", app.app().windows()[0].image_resources());
}

#[test]
fn verified_bytes_remain_pending_until_explicit_publication_and_real_attachment() {
    let mut app = window("assets/red.png", CSS, vec![("assets/red.png".into(), Arc::from(RED))]);
    app.settle(8);
    let first = app.app().windows()[0].image_resources();
    assert_eq!(first.resources.len(), 1);
    assert!(first.resources[0].visible);
    assert_eq!(first.resources[0].state, ImageState::Loading);
    assert_eq!(first.resources[0].attached_variant, None);
    // Worker arrival cannot publish, even if an unrelated native frame runs first.
    app.app_mut().windows_mut()[0].request_frame();
    app.settle(8);
    assert_eq!(app.app().windows()[0].image_resources().resources[0].state, ImageState::Loading);
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources();
    assert_eq!(ready.resources[0].state, ImageState::Ready);
    assert!(ready.resources[0].attached_variant >= ready.resources[0].requested_variant);
    assert!(app.app_mut().windows_mut()[0].budget_report().line(zgui_runtime::CacheId::DecodedImages).report.resident > 0);
    app.shut_down();
}

#[test]
fn corrupt_and_undeclared_sources_fail_instead_of_certifying_empty_resources() {
    for src in ["assets/bad.png", "/etc/passwd", "https://example.test/image.png", "zgui-bytes:1", "assets/../bad.png"] {
        let mut app = window(src, CSS, vec![("assets/bad.png".into(), Arc::from(&b"not a raster image"[..]))]);
        app.settle(8);
        publish(&mut app);
        let snapshot = app.app().windows()[0].image_resources();
        assert_eq!(snapshot.resources.len(), 1, "{src}");
        assert_eq!(snapshot.resources[0].state, ImageState::Failed, "{src}");
        assert_eq!(snapshot.resources[0].attached_variant, None);
        assert!(snapshot.resources[0].failure.is_some());
        app.shut_down();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn live_files_are_read_only_beneath_the_granted_directory() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let temp = std::env::temp_dir().join(format!("zgui-image-policy-{}", std::process::id()));
    fs::create_dir(&temp).unwrap();
    struct RemoveTemp(std::path::PathBuf);
    impl Drop for RemoveTemp {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    let _temp = RemoveTemp(temp.clone());
    let granted = temp.join("grant here");
    let sibling = temp.join("grant here-more");
    fs::create_dir(&granted).unwrap();
    fs::create_dir(&sibling).unwrap();
    fs::write(granted.join("red.png"), RED).unwrap();
    fs::write(sibling.join("red.png"), RED).unwrap();
    fs::write(granted.join("vector.svg"), GREEN_SVG).unwrap();
    symlink("red.png", granted.join("inside.png")).unwrap();
    symlink("../grant here-more/red.png", granted.join("escape.png")).unwrap();
    symlink(&sibling, granted.join("escape-dir")).unwrap();
    symlink(&sibling, temp.join("untrusted-root")).unwrap();
    let oversized = fs::File::create(granted.join("oversized.png")).unwrap();
    oversized.set_len(128 * 1024 * 1024).unwrap();
    let fifo = granted.join("fifo.png");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();

    let uri = |path: &std::path::Path| format!("file://{}", path.to_str().unwrap().replace(' ', "%20"));
    let prefix = granted.to_str().unwrap().to_owned();
    let src = uri(&granted.join("red.png"));
    let mut app = window_with_policy(&src, CSS, ImagePolicy::package_assets([]));
    assert!(await_terminal(&mut app, &src).failures.iter().any(|failure| failure.contains(&src)));
    app.app_mut().windows_mut()[0].replace_image_policy(
        ImagePolicy::package_assets([]).with_file_prefixes(&[
            prefix, temp.join("untrusted-root").to_str().unwrap().to_owned(),
        ]),
    );
    let known = uri(&granted);
    for (src, expected) in [
        (uri(&granted.join("inside.png")), ImageState::Ready),
        (uri(&granted.join("vector.svg")), ImageState::Ready),
        (uri(&sibling.join("red.png")), ImageState::Failed),
        (uri(&granted.join("escape.png")), ImageState::Failed),
        (uri(&granted.join("escape-dir/red.png")), ImageState::Failed),
        (uri(&temp.join("untrusted-root/red.png")), ImageState::Failed),
        (format!("{known}/../grant%20here-more/red.png"), ImageState::Failed),
        (format!("{known}/%2E%2E/grant%20here-more/red.png"), ImageState::Failed),
        (format!("{known}%2Finside.png"), ImageState::Failed),
        (format!("{known}//inside.png"), ImageState::Failed),
        (format!("{known}/inside.png?raw=1"), ImageState::Failed),
        (format!("{known}/inside.png#fragment"), ImageState::Failed),
        (uri(&granted.join("oversized.png")), ImageState::Failed),
        (uri(&granted.join("fifo.png")), ImageState::Failed),
        (uri(&granted.join("escape-dir")), ImageState::Failed),
    ] {
        set_src(&mut app, Some(&src));
        let terminal = await_terminal(&mut app, &src);
        assert_eq!(terminal.resources.last().unwrap().state, expected, "{src}: {terminal:?}");
    }
    app.shut_down();
}

#[cfg(target_os = "linux")]
fn await_terminal(app: &mut Harness<Runtime>, src: &str) -> zgui_runtime::ImageResources {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.settle(8);
        let resources = app.app().windows()[0].image_resources();
        if resources.resources.last().is_some_and(|image| {
            image.source == src && matches!(image.state, ImageState::Ready | ImageState::Failed)
        }) {
            return resources;
        }
        assert!(Instant::now() < deadline, "{src} never settled: {resources:?}");
        std::thread::yield_now();
    }
}

const GREEN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="16">
  <rect width="64" height="16" fill="green"/>
</svg>"#;

#[test]
fn package_svg_keeps_the_raster_only_decoder() {
    let mut app = window("assets/vector.svg", CSS, vec![("assets/vector.svg".into(), Arc::from(GREEN_SVG))]);
    app.settle(8);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    assert_eq!(snapshot.resources[0].state, ImageState::Failed, "{snapshot:?}");
    assert!(snapshot.resources[0].attached_variant.is_none());
    app.shut_down();
}

#[test]
fn fixture_files_require_both_exact_mapping_and_prefix_without_ambient_reads() {
    let src = "file:///fixture/granted/does-not-exist.svg";
    let sibling = "file:///fixture/granted-other/picture.svg";
    let alternate = "file:///fixture/granted/does-not-exist.png";
    let mut app = window_with_policy(src, CSS, ImagePolicy::package_only([]).with_fixture_files(
        &["/fixture/granted".into()],
        [(src.into(), Arc::from(GREEN_SVG)), (sibling.into(), Arc::from(GREEN_SVG))],
    ));
    app.settle(8);
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources();
    assert_eq!(ready.resources[0].state, ImageState::Ready, "{ready:?}");
    for denied in [sibling, alternate] {
        set_src(&mut app, Some(denied));
        app.settle(8);
        publish(&mut app);
        let snapshot = app.app().windows()[0].image_resources();
        assert_eq!(snapshot.resources.last().unwrap().state, ImageState::Failed, "{snapshot:?}");
        assert!(snapshot.failures.iter().any(|failure| failure.contains(denied)));
    }
    app.shut_down();
}

#[test]
fn svg_cannot_resolve_external_or_nested_images() {
    let sources = [
        "file:///fixture/granted/external.png",
        "relative.png",
        "https://example.test/external.png",
        "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='1'%20height='1'/%3E",
    ];
    let blobs = ImageBlobs::new(10);
    let image_uris: Vec<_> = sources.map(|source| {
        let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="16">
            <rect width="64" height="16" fill="green"/>
            <image width="64" height="16" href="{source}"/>
        </svg>"#);
        blobs.register(Arc::from(svg.into_bytes())).unwrap()
    }).into_iter().collect();
    let mut app = window_with_policy(&image_uris[0], CSS, ImagePolicy::package_only([]).with_blobs(blobs));
    for (src, external) in image_uris.iter().zip(sources) {
        set_src(&mut app, Some(src));
        app.settle(8);
        publish(&mut app);
        let snapshot = app.app().windows()[0].image_resources();
        let resource = snapshot.resources.last().unwrap();
        assert_eq!(resource.state, ImageState::Failed, "{external}: {snapshot:?}");
        assert!(resource.attached_variant.is_none(), "{external}: {snapshot:?}");
        assert!(resource.failure.as_deref().unwrap().contains("SVG image references"));
    }
    app.shut_down();
}

#[test]
fn svg_resolves_embedded_raster_data_uri() {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(RED.len().div_ceil(3) * 4);
    for chunk in RED.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        encoded.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        encoded.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        encoded.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3f) as usize] as char } else { '=' });
        encoded.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="64" height="16">
            <image width="64" height="16" xlink:href="data:image/png;base64,{encoded}"/>
        </svg>"#
    );
    let blobs = ImageBlobs::new(10);
    let src = blobs.register(Arc::from(svg.into_bytes())).unwrap();
    let mut app = window_with_policy(&src, CSS, ImagePolicy::package_only([]).with_blobs(blobs));
    app.settle(8);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    let resource = snapshot.resources.last().unwrap();
    assert_eq!(resource.state, ImageState::Ready, "{snapshot:?}");
    assert!(resource.attached_variant.is_some(), "{snapshot:?}");
    assert!(resource.failure.is_none(), "{snapshot:?}");
    app.shut_down();
}

#[test]
fn a_queued_blob_completion_cannot_attach_after_release() {
    let blobs = ImageBlobs::new(9);
    let src = blobs.register(Arc::from(RED)).unwrap();
    let mut app = window_with_policy(
        &src,
        CSS,
        ImagePolicy::package_only([]).with_blobs(blobs.clone()),
    );
    app.settle(8);
    assert_eq!(app.app().windows()[0].image_resources().resources[0].state, ImageState::Loading);
    barrier(&mut app);
    assert!(blobs.release(&src));
    app.app().windows()[0].request_frame();
    app.settle(8);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    let resource = &snapshot.resources[0];
    assert_eq!(resource.state, ImageState::Failed, "{snapshot:?}");
    assert_eq!(resource.attached_variant, None);
    assert!(!resource.uploaded);
    app.shut_down();
}

#[test]
fn a_blob_released_after_a_same_turn_clear_or_overwrite_does_not_fail_policy() {
    const RASTER: &str = "assets/red.png";
    let blobs = ImageBlobs::new(9);
    let mut app = window_with_policy(
        RASTER,
        CSS,
        ImagePolicy::package_only([(RASTER.into(), Arc::from(RED))]).with_blobs(blobs.clone()),
    );
    app.settle(8);
    publish(&mut app);
    for next in [None, Some(RASTER)] {
        let src = blobs.register(Arc::from(RED)).unwrap();
        set_src(&mut app, Some(&src));
        set_src(&mut app, next);
        assert!(blobs.release(&src));
        app.settle(8);
        publish(&mut app);
        let snapshot = app.app().windows()[0].image_resources();
        assert!(snapshot.failures.is_empty(), "{snapshot:?}");
        assert_eq!(
            snapshot.resources.iter().find(|image| image.state == ImageState::Ready).map(|image| image.source.as_str()),
            next,
        );
    }
    app.shut_down();
}

#[test]
fn releasing_a_blob_and_replacing_a_policy_cannot_reuse_old_authority() {
    let old = ImageBlobs::new(4);
    let old_src = old.register(Arc::from(RED)).unwrap();
    let abandoned = old.register(Arc::from(RED)).unwrap();
    let new = ImageBlobs::new(5);
    let new_src = new.register(Arc::from(GREEN_SVG)).unwrap();
    assert_ne!(old_src, new_src);
    let mut app = window_with_policy(&old_src, CSS, ImagePolicy::package_only([]).with_blobs(old.clone()));
    app.settle(8);
    publish(&mut app);
    assert_eq!(app.app().windows()[0].image_resources().resources[0].state, ImageState::Ready);

    assert!(old.release(&old_src));
    assert!(!old.release(&old_src));
    assert_eq!(old.len(), 1);
    app.app().windows()[0].request_frame();
    app.settle(8);
    let released = app.app().windows()[0].image_resources();
    assert_eq!(released.resources[0].state, ImageState::Failed);
    assert_eq!(released.resources[0].attached_variant, None);
    assert!(!released.resources[0].uploaded);
    set_src(&mut app, None);
    app.settle(8);
    set_src(&mut app, Some(&old_src));
    app.settle(8);
    publish(&mut app);
    assert_eq!(app.app().windows()[0].image_resources().resources.last().unwrap().state, ImageState::Failed);

    app.app_mut().windows_mut()[0].replace_image_policy(ImagePolicy::package_only([]).with_blobs(new.clone()));
    assert!(old.is_empty());
    old.release(&new_src);
    new.release(&abandoned);
    assert_eq!(new.len(), 1);
    set_src(&mut app, Some(&abandoned));
    app.settle(8);
    publish(&mut app);
    assert_eq!(app.app().windows()[0].image_resources().resources.last().unwrap().state, ImageState::Failed);
    set_src(&mut app, Some(&new_src));
    app.settle(8);
    publish(&mut app);
    assert_eq!(app.app().windows()[0].image_resources().resources.last().unwrap().state, ImageState::Ready);
    app.shut_down();
}

#[test]
fn replaced_and_cleared_sources_retire_ids_and_cannot_attach_stale_work() {
    let assets = vec![("first.png".into(), Arc::from(RED)), ("second.png".into(), Arc::from(RED))];
    let mut app = window("first.png", CSS, assets);
    app.settle(8);
    let first_id = app.app().windows()[0].image_resources().resources[0].id.clone();
    set_src(&mut app, Some("second.png"));
    app.settle(8);
    set_src(&mut app, Some("first.png"));
    app.settle(8);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    let active = snapshot.resources.iter().find(|resource| resource.state == ImageState::Ready).unwrap();
    assert_eq!(active.source, "first.png");
    assert_ne!(active.id, first_id);
    assert_eq!(snapshot.resources.iter().filter(|resource| resource.state == ImageState::Canceled).count(), 2);
    set_src(&mut app, None);
    app.settle(8);
    assert!(app.app().windows()[0].image_resources().resources.iter().all(|resource| resource.state == ImageState::Canceled && resource.attached_variant.is_none()));
    app.shut_down();
}

fn wide_png() -> Arc<[u8]> { raster(512) }

fn raster(width: u32) -> Arc<[u8]> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 255].repeat(width as usize)).unwrap();
    }
    bytes.into()
}

#[test]
fn dpr_growth_does_not_allow_an_attached_thumbnail_to_certify_new_demand() {
    let mut app = window("wide.png", CSS, vec![("wide.png".into(), wide_png())]);
    app.settle(8);
    publish(&mut app);
    let previous = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(previous.state, ImageState::Ready);
    app.deliver_to_first(zgui_platform::SurfaceEvent::ScaleFactorChanged {
        scale_factor: 2.0,
        size: zgui_geom::Size::new(zgui_geom::DevicePx(800.0), zgui_geom::DevicePx(600.0)),
    });
    app.settle(8);
    let pending = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(pending.id, previous.id);
    assert_eq!(pending.state, ImageState::Loading);
    assert!(pending.requested_variant > previous.requested_variant);
    assert!(pending.attached_variant < pending.requested_variant);
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(ready.state, ImageState::Ready);
    assert!(ready.attached_variant >= ready.requested_variant);
    app.shut_down();
}

#[test]
fn package_and_inline_css_resource_references_fail_closed_including_escapes() {
    for css in [
        r#"image { background: url(https://example.test/a.png) }"#,
        r#"image { background: u\72l('ambient.png') }"#,
        r#"@\69mport 'https://example.test/style.css';"#,
        r#"image { background: image-set('ambient.png' 1x) }"#,
    ] {
        let mut app = window("red.png", css, vec![("red.png".into(), Arc::from(RED))]);
        app.settle(8);
        assert!(!app.app().windows()[0].image_resources().failures.is_empty(), "{css}");
        app.shut_down();
    }
    let mut app = window("red.png", CSS, vec![("red.png".into(), Arc::from(RED))]);
    app.settle(8);
    let window = &app.app().windows()[0];
    let node = window.nodes_with_class("picture")[0];
    DomHandle::from_rc(window.dom().clone()).set_style_text(node, Some(r#"background: url('ambient.png')"#));
    window.request_frame();
    app.settle(8);
    assert!(!app.app().windows()[0].image_resources().failures.is_empty());
    app.shut_down();
}

#[test]
fn incremental_inline_audit_catches_late_in_place_property_writes() {
    // Incremental inline-style auditing must still catch in-place property writes on an
    // already-styled node after unrelated DOM mutations have settled.
    let mut app = window("red.png", CSS, vec![("red.png".into(), Arc::from(RED))]);
    app.settle(8);
    let win = &app.app().windows()[0];
    let node = win.nodes_with_class("picture")[0];
    let dom = DomHandle::from_rc(win.dom().clone());
    dom.set_style_property(node, "opacity", Some("0.9"));
    win.request_frame();
    app.settle(8);
    assert!(app.app().windows()[0].image_resources().failures.is_empty());

    // Unrelated class mutation should not mask a subsequent inline-style violation.
    dom.set_classes(node, &["picture".into(), "active".into()]);
    app.app().windows()[0].request_frame();
    app.settle(8);
    assert!(app.app().windows()[0].image_resources().failures.is_empty());

    dom.set_style_property(node, "background-image", Some("url('late.png')"));
    app.app().windows()[0].request_frame();
    app.settle(8);
    assert!(
        !app.app().windows()[0].image_resources().failures.is_empty(),
        "incremental inline audit must reject late in-place url() property writes"
    );
    app.shut_down();
}

#[test]
fn many_standalone_images_exceeding_legacy_16_texture_pool_all_upload_ready() {
    // Regression: multi-artboard overview canvases routinely show dozens of >512px standalone
    // images simultaneously; every visible image must upload rather than blanking past 16 slots.
    let count = 48usize;
    let bytes = raster(1024);
    let assets = (0..count).map(|index| (format!("image-{index}.png"), Arc::clone(&bytes)));
    let css = format!(
        "column {{ display:flex; flex-direction:column; width:1024px; height:{count}px }} image {{ display:block; width:1024px; height:1px; flex-shrink:0 }}"
    );
    let handler = App::new().with_size(1100.0, 100.0)
        .with_stylesheet(&css)
        .with_renderer(Box::new(support::capture))
        .with_image_policy(ImagePolicy::package_only(assets))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let mut pictures = zgui_elements::column();
            for index in 0..count {
                pictures = pictures.child(zgui_elements::image().src(Some(format!("image-{index}.png"))));
            }
            Box::new(pictures.into_view().build(cx))
        }).unwrap();
    let mut app = Harness::new(handler);
    app.settle(8);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    assert_eq!(snapshot.resources.len(), count);
    assert!(snapshot.graphics_failure.is_none());
    assert!(
        snapshot.resources.iter().all(|image| image.visible && image.state == ImageState::Ready && image.uploaded && image.failure.is_none()),
        "all 48 standalone images must upload ready: {snapshot:?}"
    );
    app.shut_down();
}

#[test]
fn real_atlas_allocation_refusal_cannot_certify_decoded_images_as_ready() {
    // Every image is on-screen and decoded through the real loader. Mips require standalone
    // textures, deliberately exhausting the window's per-pool texture ceiling.
    let count = zgui_runtime::window::ATLAS_MAX_TEXTURES_PER_POOL as usize + 1;
    let bytes = raster(1024);
    let assets = (0..count).map(|index| (format!("image-{index}.png"), Arc::clone(&bytes)));
    let css = format!(
        "column {{ display:flex; flex-direction:column; width:1024px; height:{count}px }} image {{ display:block; width:1024px; height:1px; flex-shrink:0 }}"
    );
    let handler = App::new().with_size(1100.0, (count + 32) as f32)
        .with_stylesheet(&css)
        .with_renderer(Box::new(support::capture))
        .with_image_policy(ImagePolicy::package_only(assets))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let mut pictures = zgui_elements::column();
            for index in 0..count {
                pictures = pictures.child(zgui_elements::image().src(Some(format!("image-{index}.png"))));
            }
            Box::new(pictures.into_view().build(cx))
        }).unwrap();
    let mut app = Harness::new(handler);
    app.settle(8);
    let loading = app.app().windows()[0].image_resources();
    assert_eq!(loading.resources.len(), count);
    assert!(loading.resources.iter().all(|image| image.state == ImageState::Loading && image.failure.is_none()));
    let refused_before = zgui_profile::counter::get(zgui_profile::Counter::ImageInsertFailed);
    publish(&mut app);
    let snapshot = app.app().windows()[0].image_resources();
    assert!(zgui_profile::counter::get(zgui_profile::Counter::ImageInsertFailed) > refused_before,
        "the native atlas must actually refuse an allocation, not a fabricated status");
    assert!(snapshot.graphics_failure.is_none(), "capacity refusal is an asset failure, not a device error");
    assert!(snapshot.resources.iter().any(|image| image.state == ImageState::Ready && image.uploaded));
    assert!(snapshot.resources.iter().any(|image| {
        image.visible && image.state == ImageState::Failed && !image.uploaded
            && image.failure.as_deref().is_some_and(|message| message.contains("atlas"))
    }), "an omitted image must never be certified ready: {snapshot:?}");
    app.shut_down();
}

#[test]
fn hidden_sources_do_not_block_visible_readiness_and_upload_when_shown() {
    for (css, property, value) in [
        ("image { display:block; width:64px; height:16px; margin-top:600px }", "margin-top", "0px"),
        ("root { display:block; width:32px; height:16px; overflow:hidden } image { display:block; width:64px; height:16px; margin-left:64px }", "margin-left", "0px"),
        ("image { display:block; width:64px; height:16px; opacity:0 }", "opacity", "1"),
    ] {
        let assets = vec![("first.png".into(), Arc::from(RED)), ("second.png".into(), Arc::from(RED))];
        let mut app = window("first.png", css, assets);
        app.settle(8);
        publish(&mut app);
        // Replacing an already-laid-out, hidden image exercises incremental viewport damage;
        // an initial full-damage frame can otherwise allocate content outside the surface.
        set_src(&mut app, Some("second.png"));
        app.settle(8);
        publish(&mut app);
        let hidden = app.app().windows()[0].image_resources();
        let current = hidden.resources.iter().find(|image| image.source == "second.png").unwrap();
        assert!(!current.visible, "{css}: {hidden:?}");
        assert!(current.failure.is_none());
        let id = current.id.clone();
        let window = &app.app().windows()[0];
        let node = window.nodes_with_class("picture")[0];
        DomHandle::from_rc(window.dom().clone()).set_style_property(node, property, Some(value));
        window.request_frame();
        app.settle(8);
        publish(&mut app);
        let shown = app.app().windows()[0].image_resources();
        let current = shown.resources.iter().find(|image| image.id == id).unwrap();
        assert!(current.visible, "{css}: {shown:?}");
        assert!(current.uploaded, "visible readiness still requires native texture upload");
        assert_eq!(current.state, ImageState::Ready);
        assert!(current.failure.is_none());
        app.shut_down();
    }
}

#[test]
fn failed_image_state_drives_fallback_and_resets_with_its_source() {
    const FALLBACK_CSS: &str = "root { display:block } image { display:block; width:64px; height:16px } .picture:state(zgui-image-broken) { display:none }";
    let broken_name = zgui_interned::Ident::new("zgui-image-broken");
    let mut app = window("assets/bad.png", FALLBACK_CSS, vec![
        ("assets/bad.png".into(), Arc::from(&b"not a raster image"[..])),
        ("assets/good.png".into(), Arc::from(RED)),
    ]);
    app.settle(8);
    let (node, document) = {
        let window = &app.app().windows()[0];
        (window.nodes_with_class("picture")[0], window.document().clone())
    };
    let index = {
        let document = document.borrow();
        (0..document.store().slot_count())
            .map(|slot| zgui_dom::NodeIndex::new(slot as u32))
            .find(|&index| document.store().classes_of(index).iter().any(|class| &**class == "picture"))
            .unwrap()
    };
    document.borrow().edit(&zgui_dom::EverythingMatters, |edit| {
        edit.set_state(index, zgui_vocab::UiState::HOVER, true);
    }).unwrap();
    app.app_mut().windows_mut()[0].request_frame();

    let ui_state = |app: &Harness<Runtime>| {
        app.app().windows()[0].dom().ui_state(node)
    };
    let broken_state = |app: &Harness<Runtime>| {
        app.app().windows()[0].dom().has_custom_state(node, broken_name)
    };

    let loading = app.app().windows()[0].image_resources();
    assert_eq!(loading.resources.len(), 1);
    assert!(loading.resources[0].visible);
    assert_eq!(loading.resources[0].state, ImageState::Loading);
    assert!(!ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(!broken_state(&app));

    publish(&mut app);
    let failed = app.app().windows()[0].image_resources();
    let bad = failed.resources.iter().rev().find(|image| image.source == "assets/bad.png").unwrap();
    assert_eq!(bad.state, ImageState::Failed);
    assert!(!bad.visible, "the :state rule hides the failed picture: {failed:?}");
    assert!(ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(broken_state(&app));
    assert!(ui_state(&app).contains(zgui_vocab::UiState::HOVER));

    set_src(&mut app, Some("assets/good.png"));
    app.settle(8);
    assert!(!ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(!broken_state(&app));
    assert!(ui_state(&app).contains(zgui_vocab::UiState::HOVER));
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources();
    let good = ready.resources.iter().rev().find(|image| image.source == "assets/good.png").unwrap();
    assert_eq!(good.state, ImageState::Ready);
    assert!(good.visible);

    set_src(&mut app, Some("assets/bad.png"));
    publish(&mut app);
    let failed = app.app().windows()[0].image_resources();
    let bad = failed.resources.iter().rev().find(|image| image.source == "assets/bad.png").unwrap();
    assert_eq!(bad.state, ImageState::Failed);
    assert!(!bad.visible);
    assert!(ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(broken_state(&app));

    set_src(&mut app, None);
    app.settle(8);
    assert!(!ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(!broken_state(&app));

    set_src(&mut app, Some("assets/bad.png"));
    app.settle(8);
    let pending = app.app().windows()[0].image_resources();
    let bad = pending.resources.iter().rev().find(|image| image.source == "assets/bad.png").unwrap();
    assert_eq!(bad.state, ImageState::Loading);
    set_src(&mut app, Some("assets/good.png"));
    app.settle(8);
    publish(&mut app);
    let ready = app.app().windows()[0].image_resources();
    let good = ready.resources.iter().rev().find(|image| image.source == "assets/good.png").unwrap();
    assert_eq!(good.state, ImageState::Ready);
    assert!(good.visible);
    assert!(!ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(!broken_state(&app));
    assert_eq!(app.app().windows()[0].nodes_with_class("picture")[0], node);

    set_src(&mut app, Some("assets/bad.png"));
    app.settle(8);
    publish(&mut app);
    assert!(ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(broken_state(&app));
    app.app_mut().windows_mut()[0].replace_image_policy(ImagePolicy::package_only([]));
    app.settle(8);
    assert!(!ui_state(&app).contains(zgui_vocab::UiState::BROKEN));
    assert!(!broken_state(&app));
    assert!(ui_state(&app).contains(zgui_vocab::UiState::HOVER));
    assert!(app.app().windows()[0].image_resources().resources.iter().all(|image| image.state == ImageState::Canceled));
    app.shut_down();
}

#[test]
fn svg_blob_supersamples_on_hidpi_and_prunes_superseded_variants() {
    let blobs = ImageBlobs::new(4);
    let src = blobs.register(Arc::from(GREEN_SVG)).unwrap();
    let mut app = window_with_policy(
        &src,
        CSS,
        ImagePolicy::package_only([]).with_blobs(blobs),
    );
    app.settle(8);
    publish(&mut app);
    let at_1x = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(at_1x.state, ImageState::Ready);
    assert_eq!(at_1x.requested_variant, Some(64));
    assert_eq!(at_1x.attached_variant, Some(64));

    app.deliver_to_first(zgui_platform::SurfaceEvent::ScaleFactorChanged {
        scale_factor: 2.0,
        size: zgui_geom::Size::new(zgui_geom::DevicePx(800.0), zgui_geom::DevicePx(600.0)),
    });
    app.settle(8);
    let pending = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(pending.state, ImageState::Loading);
    assert_eq!(pending.requested_variant, Some(128));
    publish(&mut app);
    let at_2x = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(at_2x.state, ImageState::Ready);
    assert_eq!(at_2x.attached_variant, Some(128));

    let window_node = app.app().windows()[0].nodes_with_class("picture")[0];
    let dom = DomHandle::from_rc(app.app().windows()[0].dom().clone());
    for css_width in ["100px", "140px", "180px"] {
        dom.set_style_property(window_node, "width", Some(css_width));
        app.app().windows()[0].request_frame();
        app.settle(8);
        publish(&mut app);
    }
    let resized = app.app().windows()[0].image_resources().resources[0].clone();
    assert_eq!(resized.state, ImageState::Ready);
    assert_eq!(resized.attached_variant, Some(360));
    let decoded_report = app.app_mut().windows_mut()[0]
        .budget_report()
        .line(zgui_runtime::CacheId::DecodedImages)
        .report;
    assert_eq!(
        decoded_report.resident, decoded_report.pinned,
        "superseded scalable SVG variants must be pruned on attach rather than leaking in memory: {decoded_report:?}"
    );
    app.shut_down();
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Arc<[u8]> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgba.repeat((width * height) as usize))
            .unwrap();
    }
    bytes.into()
}

type RecordedSprites = Arc<std::sync::Mutex<Vec<Vec<zgui_scene::SpriteTile>>>>;

fn recorded_window(src: &str, css: &str, policy: ImagePolicy) -> (Harness<Runtime>, RecordedSprites) {
    let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites_for_renderer = Arc::clone(&sprites);
    let src = src.to_owned();
    let handler = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(move |_, target| {
            Ok(Box::new(
                support::FrameRecorder::new(target, Arc::clone(&frames))
                    .with_color_sprites(Arc::clone(&sprites_for_renderer)),
            ))
        }))
        .with_image_policy(policy)
        .into_handler(move |cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::image()
                    .class("picture")
                    .src(Some(src.clone()))
                    .into_view()
                    .build(cx),
            )
        })
        .unwrap();
    (Harness::new(handler), sprites)
}

#[test]
fn async_blob_swap_with_same_turn_release_retains_previous_image_without_blank_frames() {
    let blobs = ImageBlobs::new(11);
    let first = blobs.register(solid_png(4, 4, [255, 0, 0, 255])).unwrap();
    let (mut app, sprites) = recorded_window(
        &first,
        CSS,
        ImagePolicy::package_only([]).with_blobs(blobs.clone()),
    );
    app.settle(8);
    publish(&mut app);

    let before_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(before_swap.images.decoded.resident_bytes, 64);
    assert_eq!(before_swap.images.decoded.pinned_bytes, 64);
    assert_eq!(before_swap.images.decoded_buffers.len(), 1);
    let tile_a_buffer = before_swap.images.decoded_buffers[0].identity;

    let tile_a = {
        let log = sprites.lock().unwrap();
        let last = log.last().expect("initial ready frame must draw");
        assert_eq!(last.len(), 1, "initial blob must paint one color sprite");
        last[0]
    };
    sprites.lock().unwrap().clear();

    // Mirror useDaemonMedia: register replacement, swap src, and immediately release the old handle.
    let second = blobs.register(solid_png(4, 4, [0, 0, 255, 255])).unwrap();
    set_src(&mut app, Some(&second));
    assert!(blobs.release(&first));
    app.settle(8);

    // Even though ImageLoader drained the released blob's Ready variant, ContentCache still holds
    // and draws the <= 64 KiB swap placeholder texels; memory_snapshot must keep reporting them.
    let during_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(during_swap.images.ready_variants, 0);
    assert_eq!(during_swap.images.decoded.resident_bytes, 64);
    assert_eq!(during_swap.images.decoded.pinned_bytes, 64);
    assert_eq!(during_swap.images.decoded.evictable_bytes, 0);
    assert_eq!(
        during_swap.images.decoded_buffers,
        vec![DecodedBufferSnapshot {
            identity: tile_a_buffer,
            pinned: true,
        }],
        "retained ContentCache placeholder must remain inventoried while replacement decodes"
    );

    // While the replacement is still probing/decoding, readiness must report Loading (never Ready),
    // yet every intermediate drawn frame must keep painting the previous tile with zero blank gap.
    let pending = app.app().windows()[0].image_resources();
    let active = pending
        .resources
        .iter()
        .find(|image| image.source == second)
        .expect("replacement request must exist");
    assert_eq!(active.state, ImageState::Loading, "{pending:?}");
    assert_eq!(active.attached_variant, None, "{pending:?}");
    assert!(!active.uploaded, "{pending:?}");
    {
        let log = sprites.lock().unwrap();
        assert!(!log.is_empty(), "swap turn must draw an intermediate frame");
        for (idx, frame_sprites) in log.iter().enumerate() {
            assert_eq!(
                frame_sprites.as_slice(),
                &[tile_a],
                "intermediate frame #{idx} flashed blank instead of retaining previous tile: {log:?}"
            );
        }
    }

    publish(&mut app);
    let settled = app.app().windows()[0].image_resources();
    let active = settled
        .resources
        .iter()
        .find(|image| image.source == second)
        .expect("replacement request must settle");
    assert_eq!(active.state, ImageState::Ready, "{settled:?}");
    assert!(active.uploaded, "{settled:?}");
    assert!(settled.failures.is_empty(), "{settled:?}");

    let after_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(after_swap.images.decoded.resident_bytes, 64);
    assert_eq!(after_swap.images.decoded.pinned_bytes, 64);
    assert_eq!(after_swap.images.decoded_buffers.len(), 1);
    assert_ne!(
        after_swap.images.decoded_buffers[0].identity, tile_a_buffer,
        "after replacement publishes, the old placeholder buffer must be released"
    );

    {
        let log = sprites.lock().unwrap();
        for (idx, frame_sprites) in log.iter().enumerate() {
            assert_eq!(
                frame_sprites.len(),
                1,
                "frame #{idx} during swap emitted a blank frame: {log:?}"
            );
        }
        let tile_b = log.last().expect("settled frame must draw")[0];
        assert_ne!(tile_b, tile_a, "settled frame must advance to replacement tile");
    }
    app.shut_down();
}

#[test]
fn raw_rgba_blob_swap_with_same_turn_release_tracks_placeholder_residency() {
    let blobs = ImageBlobs::new(111);
    // 128x128 RGBA8 == 65,536 B == RETAIN_SMALL_BYTES so ContentCache keeps Content::Decoded.
    let raw_pixels = Arc::new([128u8, 0, 0, 128].repeat(128 * 128));
    let raw_id = BufferIdentity::of_slice(raw_pixels.as_slice());
    let first = blobs
        .register_raw_rgba(128, 128, Arc::clone(&raw_pixels), true)
        .expect("register raw RGBA blob");
    let (mut app, sprites) = recorded_window(
        &first,
        CSS,
        ImagePolicy::package_only([]).with_blobs(blobs.clone()),
    );
    app.settle(8);
    publish(&mut app);

    let before_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(before_swap.images.decoded.resident_bytes, 65_536);
    assert_eq!(before_swap.images.decoded.pinned_bytes, 65_536);
    assert_eq!(
        before_swap.images.decoded_buffers,
        vec![DecodedBufferSnapshot {
            identity: raw_id,
            pinned: true,
        }]
    );
    assert!(
        before_swap
            .images
            .encoded_sources
            .iter()
            .any(|s| s.identity == raw_id),
        "live RawRgbaBlob appears in encoded_sources before release"
    );
    sprites.lock().unwrap().clear();

    // Swap src to an async PNG and release the RawRgbaBlob handle in the same turn.
    let second = blobs.register(solid_png(4, 4, [0, 0, 255, 255])).unwrap();
    set_src(&mut app, Some(&second));
    assert!(blobs.release(&first));
    app.settle(8);

    // ContentCache is now the sole CPU owner of `raw_pixels` until `second` publishes.
    let during_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(during_swap.images.ready_variants, 0);
    assert!(
        during_swap
            .images
            .encoded_sources
            .iter()
            .all(|s| s.identity != raw_id),
        "released RawRgbaBlob left ImageBlobs"
    );
    assert_eq!(during_swap.images.decoded.resident_bytes, 65_536);
    assert_eq!(during_swap.images.decoded.pinned_bytes, 65_536);
    assert_eq!(during_swap.images.decoded.evictable_bytes, 0);
    assert_eq!(
        during_swap.images.decoded_buffers,
        vec![DecodedBufferSnapshot {
            identity: raw_id,
            pinned: true,
        }],
        "retained ContentCache placeholder must remain tracked in decoded_buffers"
    );

    // Publish the async replacement; ContentCache drops its Arc to `raw_pixels`.
    publish(&mut app);
    let after_swap = app.app().windows()[0].memory_snapshot();
    assert_eq!(after_swap.images.decoded.resident_bytes, 64);
    assert_eq!(after_swap.images.decoded.pinned_bytes, 64);
    assert!(
        after_swap
            .images
            .decoded_buffers
            .iter()
            .all(|b| b.identity != raw_id),
        "released RawRgbaBlob placeholder must disappear after replacement attaches"
    );
    assert_eq!(
        Arc::strong_count(&raw_pixels),
        1,
        "window must not retain any Arc clone of the replaced RawRgbaBlob"
    );
    app.shut_down();
}

#[test]
fn unrestricted_window_reports_matching_legacy_and_raw_rgba_buffer_identities() {
    let legacy = zgui_image::ImageBytes::new(vec![0x80; 4 * 4 * 4]);
    let shared = zgui_image::bytes_for_url(&legacy.url()).expect("legacy bytes present");
    let shared_id = BufferIdentity::of_slice(shared.as_slice());

    let blobs = ImageBlobs::new(112);
    let raw_src = blobs
        .register_raw_rgba(4, 4, Arc::clone(&shared), true)
        .expect("register raw RGBA blob sharing ImageBytes buffer");

    // Unrestricted embedder policy (`assets: None`) sees both `zgui-bytes:` and `ImageBlobs`.
    let (mut app, _) = recorded_window(&raw_src, CSS, ImagePolicy::default().with_blobs(blobs));
    app.settle(8);
    publish(&mut app);

    let snap = app.app().windows()[0].memory_snapshot();
    assert!(snap.images.legacy_registered_bytes >= 64);
    assert!(
        snap.images.legacy_registered_buffers.contains(&shared_id),
        "unrestricted window must expose legacy buffer identity for physical deduplication"
    );
    assert!(
        snap.images
            .encoded_sources
            .iter()
            .any(|s| s.identity == shared_id),
        "RawRgbaBlob must share the exact BufferIdentity of the legacy ImageBytes buffer"
    );
    assert!(
        snap.images
            .decoded_buffers
            .iter()
            .any(|b| b.identity == shared_id && b.pinned),
        "premultiplied RawRgbaBlob decoded buffer must alias the same BufferIdentity"
    );

    app.shut_down();
    drop(shared);
    drop(legacy);
}

#[test]
fn rapid_async_file_swaps_retain_last_attached_tile_and_clear_on_failure_clear_or_revoke() {
    let f1 = "file:///fixture/tray/a.png";
    let f2 = "file:///fixture/tray/b.png";
    let f3 = "file:///fixture/tray/c.png";
    let bad = "file:///fixture/tray/corrupt.png";
    let denied = "file:///fixture/other/denied.png";
    let blobs = ImageBlobs::new(12);
    let policy = ImagePolicy::package_only([])
        .with_fixture_files(
            &["/fixture/tray".into()],
            [
                (f1.into(), solid_png(4, 4, [255, 0, 0, 255])),
                (f2.into(), solid_png(4, 4, [0, 255, 0, 255])),
                (f3.into(), solid_png(4, 4, [0, 0, 255, 255])),
                (bad.into(), Arc::from(&b"not a png"[..])),
            ],
        )
        .with_blobs(blobs.clone());
    let (mut app, sprites) = recorded_window(f1, CSS, policy);
    app.settle(8);
    publish(&mut app);
    let tile_1 = sprites.lock().unwrap().last().unwrap()[0];
    sprites.lock().unwrap().clear();

    // Rapid A -> B -> C while B never finishes decoding: A must remain visible throughout.
    set_src(&mut app, Some(f2));
    app.settle(8);
    set_src(&mut app, Some(f3));
    app.settle(8);
    {
        let log = sprites.lock().unwrap();
        assert!(!log.is_empty());
        for frame_sprites in log.iter() {
            assert_eq!(
                frame_sprites.as_slice(),
                &[tile_1],
                "rapid A -> B -> C swap must keep A visible until C lands: {log:?}"
            );
        }
    }
    publish(&mut app);
    let tile_3 = {
        let log = sprites.lock().unwrap();
        assert!(log.iter().all(|frame| frame.len() == 1), "{log:?}");
        log.last().unwrap()[0]
    };
    assert_ne!(tile_3, tile_1);
    sprites.lock().unwrap().clear();

    // Swapping to a corrupt image clears the retained tile once the probe fails.
    set_src(&mut app, Some(bad));
    app.settle(8);
    assert_eq!(
        sprites.lock().unwrap().last().unwrap().as_slice(),
        &[tile_3],
        "while bad probe is in flight, previous image remains visible"
    );
    publish(&mut app);
    let failed = app.app().windows()[0].image_resources();
    assert_eq!(
        failed.resources.iter().rev().find(|r| r.source == bad).unwrap().state,
        ImageState::Failed
    );
    assert!(
        sprites.lock().unwrap().last().unwrap().is_empty(),
        "stale placeholder must clear when replacement fails"
    );

    // Recover to a valid blob, then verify immediate policy failure clears immediately.
    let b1 = blobs.register(solid_png(4, 4, [255, 255, 0, 255])).unwrap();
    set_src(&mut app, Some(&b1));
    app.settle(8);
    publish(&mut app);
    assert_eq!(sprites.lock().unwrap().last().unwrap().len(), 1);
    set_src(&mut app, Some(denied));
    app.settle(8);
    assert!(
        sprites.lock().unwrap().last().unwrap().is_empty(),
        "immediate policy rejection must clear previous image immediately"
    );

    // Explicit clear (src = None) must clear immediately.
    set_src(&mut app, Some(&b1));
    app.settle(8);
    publish(&mut app);
    assert_eq!(sprites.lock().unwrap().last().unwrap().len(), 1);
    set_src(&mut app, None);
    app.settle(8);
    assert!(
        sprites.lock().unwrap().last().unwrap().is_empty(),
        "clearing src must remove image immediately"
    );

    // Releasing an active blob WITHOUT replacing src must still revoke and clear immediately.
    set_src(&mut app, Some(&b1));
    app.settle(8);
    publish(&mut app);
    assert_eq!(sprites.lock().unwrap().last().unwrap().len(), 1);
    assert!(blobs.release(&b1));
    app.app().windows()[0].request_frame();
    app.settle(8);
    assert!(
        sprites.lock().unwrap().last().unwrap().is_empty(),
        "revoking an unreplaced active blob must clear its pixels immediately"
    );
    app.shut_down();
}

#[test]
fn offscreen_mounted_images_defer_decode_and_pan_back_reuses_uploaded_tile() {
    // 160x160 RGBA8 == 102,400 B (> RETAIN_SMALL_BYTES) so uploaded tiles release their CPU copy.
    let big_png = solid_png(160, 160, [20, 140, 240, 255]);
    let shared_png = solid_png(160, 160, [240, 140, 20, 255]);
    let offscreen_count = 16usize;

    let mut assets: Vec<(String, Arc<[u8]>)> = vec![
        ("visible.png".into(), Arc::clone(&big_png)),
        ("shared_cutout.png".into(), Arc::clone(&shared_png)),
    ];
    for idx in 0..offscreen_count {
        assets.push((format!("offscreen-{idx}.png"), Arc::clone(&big_png)));
    }

    let css = "\
        .viewport { display:block; width:400px; height:300px; overflow:hidden; position:relative }\n\
        .stage { display:block; width:4000px; height:2000px; position:relative }\n\
        .vis { display:block; position:absolute; left:0px; top:0px; width:160px; height:160px }\n\
        .strip-vis { display:block; position:absolute; left:180px; top:0px; width:160px; height:160px }\n\
        .strip-off { display:block; position:absolute; left:1800px; top:0px; width:160px; height:160px }\n\
        .off { display:block; position:absolute; top:0px }\n";

    let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites_for_renderer = Arc::clone(&sprites);
    let handler = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(move |_, target| {
            Ok(Box::new(
                support::FrameRecorder::new(target, Arc::clone(&frames))
                    .with_color_sprites(Arc::clone(&sprites_for_renderer)),
            ))
        }))
        .with_image_policy(ImagePolicy::package_only(assets))
        .into_handler(move |cx: &mut BuildCx<'_>| {
            let mut stage = zgui_elements::r#box()
                .class("stage")
                .child(
                    zgui_elements::image()
                        .class("vis")
                        .src(Some("visible.png".to_owned())),
                )
                // 4-strip cutout sharing one source: 1 visible strip + 3 off-screen strips.
                .child(
                    zgui_elements::image()
                        .class("strip-vis")
                        .src(Some("shared_cutout.png".to_owned())),
                )
                .child(
                    zgui_elements::image()
                        .class("strip-off")
                        .src(Some("shared_cutout.png".to_owned())),
                )
                .child(
                    zgui_elements::image()
                        .class("strip-off")
                        .src(Some("shared_cutout.png".to_owned())),
                )
                .child(
                    zgui_elements::image()
                        .class("strip-off")
                        .src(Some("shared_cutout.png".to_owned())),
                );
            for idx in 0..offscreen_count {
                // Auto-sized (no explicit width/height) to prove header probes still run off-screen.
                stage = stage.child(
                    zgui_elements::image()
                        .class("off")
                        .class(Box::leak(format!("off-{idx}").into_boxed_str()) as &'static str)
                        .style_text(format!("left: {}px", 1000 + idx * 200))
                        .src(Some(format!("offscreen-{idx}.png"))),
                );
            }
            Box::new(
                zgui_elements::r#box()
                    .class("viewport")
                    .child(stage)
                    .into_view()
                    .build(cx),
            )
        })
        .unwrap();

    let mut app = Harness::new(handler);
    app.settle(8);
    publish(&mut app);

    let snap = app.app().windows()[0].memory_snapshot();
    assert_eq!(
        snap.images.decoded.resident_bytes, 0,
        "off-screen mounted images must not allocate decoded CPU buffers and visible >64KiB tiles must release after upload: {snap:?}"
    );
    assert_eq!(snap.images.ready_variants, 0);
    assert_eq!(
        snap.images.uploaded_variants, 2,
        "only the 2 visible sources (visible.png + shared_cutout.png) should have decoded and uploaded"
    );

    // Verify off-screen auto-sized image still ran its header probe and received its 160x160 intrinsic layout box.
    {
        let window = &app.app().windows()[0];
        let layout = window.layout().borrow();
        let off0_size = layout
            .keys()
            .into_iter()
            .filter_map(|box_key| layout.fragments_of_box(box_key).first().copied())
            .filter_map(|frag_key| layout.fragment(frag_key))
            .find(|frag| (frag.border_box.origin.x.0 - 1000.0).abs() < 1.0)
            .map(|frag| (frag.border_box.size.width.0, frag.border_box.size.height.0));
        assert_eq!(
            off0_size,
            Some((160.0, 160.0)),
            "off-screen images must still probe headers for accurate intrinsic layout"
        );
    }

    let resources = app.app().windows()[0].image_resources();
    assert!(
        resources
            .resources
            .iter()
            .filter(|r| r.source.starts_with("offscreen-"))
            .all(|r| !r.visible && r.requested_variant.is_none() && r.attached_variant.is_none()),
        "off-screen sources must defer variant decode until visible: {resources:?}"
    );

    // Pan the stage with set_transform_override to bring `offscreen-0.png` (at left:1000px) into the viewport.
    let stage_node = app.app().windows()[0].nodes_with_class("stage")[0];
    let dom = DomHandle::from_rc(app.app().windows()[0].dom().clone());
    dom.set_transform_override(stage_node, zgui_vocab::TransformOverride::new(-1000.0, 0.0, 1.0));
    app.app().windows()[0].request_frame();
    app.settle(8);
    publish(&mut app);

    let after_pan = app.app().windows()[0].image_resources();
    let off0_res = after_pan
        .resources
        .iter()
        .find(|r| r.source == "offscreen-0.png")
        .unwrap();
    assert!(off0_res.visible);
    assert!(off0_res.uploaded);
    assert_eq!(off0_res.state, ImageState::Ready);
    assert!(
        !sprites.lock().unwrap().last().unwrap().is_empty(),
        "panned-in image must emit a sprite once decoded and uploaded"
    );
    let snap_after_pan = app.app().windows()[0].memory_snapshot();
    assert_eq!(
        snap_after_pan.images.decoded.resident_bytes, 0,
        "panned-in >64KiB image must release CPU texels after GPU atlas upload"
    );

    // Pan away and pan back: GPU atlas tile is still resident, so pan-back renders immediately
    // with zero re-decode and no barrier wait needed.
    dom.set_transform_override(stage_node, zgui_vocab::TransformOverride::new(0.0, 0.0, 1.0));
    app.app().windows()[0].request_frame();
    app.settle(8);

    sprites.lock().unwrap().clear();
    dom.set_transform_override(stage_node, zgui_vocab::TransformOverride::new(-1000.0, 0.0, 1.0));
    app.app().windows()[0].request_frame();
    app.settle(8);
    let back_res = app.app().windows()[0].image_resources();
    let off0_back = back_res
        .resources
        .iter()
        .find(|r| r.source == "offscreen-0.png")
        .unwrap();
    assert!(off0_back.visible);
    assert!(off0_back.uploaded);
    assert_eq!(
        off0_back.state,
        ImageState::Ready,
        "pan-back must reuse the resident GPU atlas tile immediately without waiting on decode"
    );
    assert!(
        !sprites.lock().unwrap().last().unwrap().is_empty(),
        "pan-back must draw immediately from the resident GPU tile"
    );
    app.shut_down();
}

#[test]
fn offscreen_inflight_and_transparent_decoded_buffers_evict_under_budget_and_idle_trim_without_thrash()
{
    use zgui_runtime::{MAINTENANCE_DELAY, budget::CacheLimits};

    // 160x160 RGBA8 == 102,400 B (> RETAIN_SMALL_BYTES).
    let png_a = solid_png(160, 160, [220, 40, 40, 255]);
    let png_b = solid_png(160, 160, [40, 220, 40, 255]);
    let png_c = solid_png(160, 160, [40, 40, 220, 255]);
    let png_d = solid_png(160, 160, [220, 220, 40, 255]);
    let single_bytes = 160 * 160 * 4u64;

    // Part 1: Fast-scroll / in-flight decode lands after moving off-screen -> becomes evictable
    // (NOT re-pinned by ContentCache) -> trimmed by 2s idle maintenance without redraw -> re-decodes on return.
    {
        let css = "root { display:block; width:400px; height:300px; overflow:hidden }\n\
                   .picture { display:block; width:160px; height:160px }\n";
        let (mut app, sprites) = recorded_window(
            "inflight.png",
            css,
            ImagePolicy::package_only([("inflight.png".into(), Arc::clone(&png_a))]),
        );
        app.settle(8);
        // Probe + decode are now in flight while visible. Move off-screen BEFORE barrier publishes!
        let node = app.app().windows()[0].nodes_with_class("picture")[0];
        let dom = DomHandle::from_rc(app.app().windows()[0].dom().clone());
        dom.set_style_property(node, "margin-top", Some("600px"));
        app.app().windows()[0].request_frame();
        app.settle(8);
        barrier(&mut app);
        app.settle(8);

        let stranded = app.app().windows()[0].memory_snapshot();
        assert_eq!(stranded.images.decoded.resident_bytes, single_bytes);
        assert_eq!(
            stranded.images.decoded.evictable_bytes, single_bytes,
            "in-flight decode that landed off-screen must be evictable, not pinned by ContentCache: {stranded:?}"
        );
        assert_eq!(stranded.images.decoded.pinned_bytes, 0);

        // Idle maintenance after 2s must release the stranded off-screen CPU buffer without redrawing.
        app.reset_counts();
        app.advance(MAINTENANCE_DELAY);
        assert_eq!(app.frames_requested(), 0, "idle trim requests no frame");
        let trimmed = app.app().windows()[0].memory_snapshot();
        assert_eq!(
            trimmed.images.decoded.resident_bytes, 0,
            "2s idle maintenance must drop unuploaded off-screen CPU buffers: {trimmed:?}"
        );

        // Move back on-screen: must seamlessly re-decode, upload, and paint.
        sprites.lock().unwrap().clear();
        dom.set_style_property(node, "margin-top", Some("0px"));
        app.app().windows()[0].request_frame();
        app.settle(8);
        publish(&mut app);
        let restored = &app.app().windows()[0].image_resources().resources[0];
        assert!(restored.visible && restored.uploaded && restored.state == ImageState::Ready);
        assert!(!sprites.lock().unwrap().last().unwrap().is_empty());
        assert_eq!(
            app.app().windows()[0].memory_snapshot().images.decoded.resident_bytes,
            0
        );
        app.shut_down();
    }

    // Part 2: In-viewport `opacity: 0` images exceeding `decoded_image_bytes` evict under budget
    // without decode-evict thrashing, then re-decode cleanly when faded to `opacity: 1`.
    {
        let css = "root { display:block; width:400px; height:300px }\n\
                   image { display:block; position:absolute; left:0px; top:0px; width:160px; height:160px; opacity:0 }\n";
        let assets = vec![
            ("t0.png".into(), Arc::clone(&png_a)),
            ("t1.png".into(), Arc::clone(&png_b)),
            ("t2.png".into(), Arc::clone(&png_c)),
            ("t3.png".into(), Arc::clone(&png_d)),
        ];
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sprites = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sprites_for_renderer = Arc::clone(&sprites);
        let handler = App::new()
            .with_size(400.0, 300.0)
            .with_stylesheet(css)
            .with_renderer(Box::new(move |_, target| {
                Ok(Box::new(
                    support::FrameRecorder::new(target, Arc::clone(&frames))
                        .with_color_sprites(Arc::clone(&sprites_for_renderer)),
                ))
            }))
            .with_image_policy(ImagePolicy::package_only(assets))
            .into_handler(|cx: &mut BuildCx<'_>| {
                Box::new(
                    zgui_elements::r#box()
                        .class("root")
                        .child(
                            zgui_elements::image()
                                .class("t0")
                                .src(Some("t0.png".to_owned())),
                        )
                        .child(
                            zgui_elements::image()
                                .class("t1")
                                .src(Some("t1.png".to_owned())),
                        )
                        .child(
                            zgui_elements::image()
                                .class("t2")
                                .src(Some("t2.png".to_owned())),
                        )
                        .child(
                            zgui_elements::image()
                                .class("t3")
                                .src(Some("t3.png".to_owned())),
                        )
                        .into_view()
                        .build(cx),
                )
            })
            .unwrap();
        let mut app = Harness::new(handler);
        app.app_mut().windows_mut()[0].set_cache_limits(CacheLimits {
            decoded_image_bytes: single_bytes + 16_384,
            ..CacheLimits::default()
        });
        app.settle(8);
        barrier(&mut app);
        app.settle(8);

        let bounded = app.app().windows()[0].memory_snapshot();
        assert!(
            bounded.images.decoded.resident_bytes <= single_bytes + 16_384,
            "budget must evict excess opacity:0 decoded buffers below soft limit: {bounded:?}"
        );
        assert_eq!(bounded.images.decoded.pinned_bytes, 0);

        // Pump several frames: evicted opacity:0 entries must NOT re-kick (zero thrash).
        for _ in 0..6 {
            app.app().windows()[0].request_frame();
            app.settle(8);
            let snap = app.app().windows()[0].memory_snapshot();
            assert_eq!(
                snap.images.in_flight_pending_decodes, 0,
                "evicted opacity:0 entries must not thrash by re-decoding while hidden"
            );
            assert!(snap.images.decoded.resident_bytes <= single_bytes + 16_384);
        }

        // Fade an evicted image to `opacity: 1`: must re-decode, upload, and paint cleanly.
        let evicted_class = ["t0", "t1", "t2", "t3"]
            .into_iter()
            .find(|cls| {
                let src = format!("{cls}.png");
                app.app().windows()[0]
                    .image_resources()
                    .resources
                    .iter()
                    .find(|r| r.source == src)
                    .is_some_and(|r| r.attached_variant.is_none())
            })
            .expect("at least one opacity:0 image should have been evicted");
        let node = app.app().windows()[0].nodes_with_class(evicted_class)[0];
        let dom = DomHandle::from_rc(app.app().windows()[0].dom().clone());
        sprites.lock().unwrap().clear();
        dom.set_style_property(node, "opacity", Some("1"));
        app.app().windows()[0].request_frame();
        app.settle(8);
        publish(&mut app);

        let revealed = app.app().windows()[0].image_resources();
        let target_src = format!("{evicted_class}.png");
        let entry = revealed
            .resources
            .iter()
            .find(|r| r.source == target_src)
            .unwrap();
        assert!(entry.visible && entry.uploaded && entry.state == ImageState::Ready);
        assert!(!sprites.lock().unwrap().last().unwrap().is_empty());
        app.shut_down();
    }
}

#[test]
fn swap_placeholder_survives_offscreen_sibling_budget_eviction() {
    use zgui_runtime::budget::CacheLimits;

    // 128x128 RGBA8 == 65,536 B == RETAIN_SMALL_BYTES so ContentCache keeps Content::Decoded.
    let first_png = solid_png(128, 128, [255, 0, 0, 255]);
    let second_png = solid_png(128, 128, [0, 0, 255, 255]);
    let css = "root { display:block; width:400px; height:300px; overflow:hidden }\n\
               .vis { display:block; width:128px; height:128px }\n\
               .off { display:block; width:128px; height:128px; margin-top:600px }\n";

    let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sprites_for_renderer = Arc::clone(&sprites);
    let handler = App::new()
        .with_size(400.0, 300.0)
        .with_stylesheet(css)
        .with_renderer(Box::new(move |_, target| {
            Ok(Box::new(
                support::FrameRecorder::new(target, Arc::clone(&frames))
                    .with_color_sprites(Arc::clone(&sprites_for_renderer)),
            ))
        }))
        .with_image_policy(ImagePolicy::package_only([
            ("first.png".into(), Arc::clone(&first_png)),
            ("second.png".into(), Arc::clone(&second_png)),
        ]))
        .into_handler(|cx: &mut BuildCx<'_>| {
            Box::new(
                zgui_elements::r#box()
                    .class("root")
                    .child(
                        zgui_elements::image()
                            .class("vis")
                            .src(Some("first.png".to_owned())),
                    )
                    .child(
                        zgui_elements::image()
                            .class("off")
                            .src(Some("first.png".to_owned())),
                    )
                    .into_view()
                    .build(cx),
            )
        })
        .unwrap();

    let mut app = Harness::new(handler);
    app.settle(8);
    publish(&mut app);
    let initial_tile = sprites.lock().unwrap().last().unwrap()[0];

    // Swap the visible node to `second.png` (still pending behind strict barrier), leaving only
    // the off-screen sibling pointing at `first.png`, under a 0-byte budget limit!
    app.app_mut().windows_mut()[0].set_cache_limits(CacheLimits {
        decoded_image_bytes: 0,
        ..CacheLimits::default()
    });
    let vis_node = app.app().windows()[0].nodes_with_class("vis")[0];
    let dom = DomHandle::from_rc(app.app().windows()[0].dom().clone());
    sprites.lock().unwrap().clear();
    dom.set_attribute(vis_node, AttrName::new("src"), Some("second.png"));
    app.app().windows()[0].request_frame();
    app.settle(8);

    // Even with a 0-byte decoded budget and `first.png` only on the off-screen sibling, `vis`
    // must keep rendering `initial_tile` as its swap placeholder without a blank frame.
    let drawn = sprites.lock().unwrap();
    assert!(!drawn.is_empty());
    assert!(
        drawn.iter().all(|frame| frame.as_slice() == [initial_tile]),
        "swap placeholder tile must not be evicted while visible node awaits replacement: {drawn:?}"
    );
    drop(drawn);

    publish(&mut app);
    let after = app.app().windows()[0].image_resources();
    let vis_res = after
        .resources
        .iter()
        .find(|r| r.source == "second.png")
        .unwrap();
    assert!(vis_res.visible && vis_res.uploaded && vis_res.state == ImageState::Ready);
    app.shut_down();
}
