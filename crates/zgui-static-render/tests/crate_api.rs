use zgui_static_render::{
    Extent, FrameTime, PrepareOptions, PreparedLayout, RasterBackground, RasterFormat,
    RasterOptions, RasterPixels, RasterSocket, Rasterizer, ResourceConfig, ResourceSet, StaticNode,
    Tag,
};

fn sample_tree() -> StaticNode {
    let mut root = StaticNode::new("root", Tag::Column);
    root.style.push(("width".into(), "200px".into()));
    root.style.push(("padding".into(), "8px".into()));

    let mut label = StaticNode::new("label", Tag::Text);
    label.style.push(("font-size".into(), "16px".into()));
    label.text = Some("Hello static crate API world".into());
    root.children.push(label);
    root
}

#[test]
fn preview_constraints_reflows_without_mutating_base_and_enumerates_all_metrics() {
    let resources = ResourceSet::load(ResourceConfig::default()).expect("hermetic resources");
    let options = PrepareOptions::new(Extent {
        width: 200.0,
        height: 120.0,
    });
    let base = PreparedLayout::prepare(sample_tree(), options, &resources).expect("prepare base");
    let base_metrics = base.all_metrics();
    assert!(base_metrics.contains_key("root"));
    assert!(base_metrics.contains_key("label"));
    assert_eq!(base_metrics["root"].border_box.width, 200.0);

    let preview = base
        .preview_constraints(
            Extent {
                width: 90.0,
                height: 120.0,
            },
            &[("width".into(), "90px".into())],
        )
        .expect("preview constraints");
    let preview_metrics = preview.all_metrics();
    assert_eq!(preview_metrics["root"].border_box.width, 90.0);
    assert!(
        preview_metrics["label"].border_box.height > base_metrics["label"].border_box.height,
        "narrowing container should wrap text onto more lines"
    );
    // Base layout remains completely untouched.
    assert_eq!(
        base.metrics("root").expect("base root").border_box.width,
        200.0
    );
}

#[test]
fn rasterize_to_socket_checks_secure_ink_and_peer_before_gpu() {
    let resources = ResourceSet::load(ResourceConfig::default()).expect("hermetic resources");
    let socket_path = std::env::temp_dir().join(format!(
        "zgui-static-crate-api-test-{}.sock",
        std::process::id()
    ));
    let socket = RasterSocket::bind(&socket_path, Some("deadbeef".into())).expect("bind socket");
    let mut rasterizer = Rasterizer::new();

    // 1. Secure subtree must fail closed with ERR_SECURE_CAPTURE_DENIED even with no peer connected.
    let mut secure_root = StaticNode::new("root", Tag::Column);
    secure_root.style.push(("width".into(), "120px".into()));
    secure_root.style.push(("height".into(), "40px".into()));
    let mut pw = StaticNode::new("pw", Tag::Field);
    pw.secure = Some(true);
    pw.value = Some("secret".into());
    secure_root.children.push(pw);
    let mut secure_layout = PreparedLayout::prepare(
        secure_root,
        PrepareOptions::new(Extent {
            width: 120.0,
            height: 40.0,
        }),
        &resources,
    )
    .expect("prepare secure");
    let err = rasterizer
        .rasterize_to_socket(
            &socket,
            &mut secure_layout,
            "root",
            1.0,
            RasterOptions::default(),
            "t1",
            "k1",
        )
        .expect_err("secure capture must fail closed");
    assert_eq!(err.code, "ERR_SECURE_CAPTURE_DENIED");

    // 2. Non-secure layout without a connected peer returns ERR_RESOURCE_DENIED before GPU init.
    let mut plain_layout = PreparedLayout::prepare(
        sample_tree(),
        PrepareOptions::new(Extent {
            width: 200.0,
            height: 120.0,
        }),
        &resources,
    )
    .expect("prepare plain");
    let err = rasterizer
        .rasterize_to_socket(
            &socket,
            &mut plain_layout,
            "root",
            2.0,
            RasterOptions::default(),
            "t2",
            "k2",
        )
        .expect_err("missing peer must return ERR_RESOURCE_DENIED");
    assert_eq!(err.code, "ERR_RESOURCE_DENIED");

    let err = rasterizer
        .rasterize_to_socket(
            &socket,
            &mut plain_layout,
            "root",
            1.0,
            RasterOptions {
                format: RasterFormat::StraightRgba,
                ..Default::default()
            },
            "t3",
            "k3",
        )
        .unwrap_err();
    assert_eq!(err.code, "ERR_INVALID_REQUEST");
    drop(socket);
    assert!(
        !socket_path.exists(),
        "dropping RasterSocket unlinks its socket"
    );
}

fn options(size: u32) -> PrepareOptions {
    PrepareOptions::new(Extent {
        width: size.into(),
        height: size.into(),
    })
}

fn quad(size: u32) -> StaticNode {
    let mut root = StaticNode::new("root", Tag::Box);
    root.classes.push("sample".into());
    root.style.push(("width".into(), format!("{size}px")));
    root.style.push(("height".into(), format!("{size}px")));
    root
}

#[test]
fn seek_is_absolute_including_delays_and_finished_animations() {
    let resources = ResourceSet::load(ResourceConfig::default()).unwrap();
    let mut gpu = Rasterizer::new();
    let mut sample = |seconds, timing: &str| {
        let mut opts = options(16);
        opts.frame_time = FrameTime {
            seconds,
            delta: 0.125,
        };
        opts.stylesheets.push(format!(
            "@keyframes fade {{ from {{opacity:0}} to {{opacity:1}} }}
             .sample {{background:red;opacity:0.25;animation:fade 1s linear {timing}}}"
        ));
        let mut layout = PreparedLayout::prepare(quad(16), opts, &resources).unwrap();
        let mut bytes = Vec::new();
        gpu.rasterize_into(&mut layout, "root", RasterOptions::default(), &mut bytes)
            .unwrap();
        bytes
    };
    assert_eq!(sample(0.0, "forwards")[..4], [0, 0, 0, 0]);
    let mid = sample(0.5, "forwards");
    assert_eq!(mid[..4], [128, 0, 0, 128]);
    assert_eq!(sample(1.0, "forwards")[..4], [255, 0, 0, 255]);
    assert_eq!(sample(0.5, "forwards"), mid);
    assert_eq!(sample(0.25, "0.5s forwards")[3], 64);
    assert_eq!(sample(1.0, "0.5s forwards"), mid);
    assert_eq!(sample(2.0, "0.5s forwards")[3], 255);
    assert_eq!(sample(2.0, "0.5s none")[3], 64);
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        for (seconds, delta) in [(bad, 0.0), (0.0, bad)] {
            let mut opts = options(16);
            opts.frame_time = FrameTime { seconds, delta };
            assert_eq!(
                PreparedLayout::prepare(quad(16), opts, &resources)
                    .unwrap_err()
                    .code,
                "ERR_INVALID_REQUEST"
            );
        }
    }
}

#[test]
fn captures_reuse_storage_and_preserve_straight_alpha() {
    let resources = ResourceSet::load(ResourceConfig::default()).unwrap();
    let mut root = quad(16);
    root.style
        .push(("background".into(), "rgba(255,0,128,0.5)".into()));
    let mut layout = PreparedLayout::prepare(root, options(16), &resources).unwrap();
    let mut gpu = Rasterizer::new();
    let mut bytes = Vec::with_capacity(4096);
    let ptr = bytes.as_ptr();
    for format in [
        RasterFormat::PremultipliedRgba,
        RasterFormat::StraightRgba,
        RasterFormat::Png,
    ] {
        let opts = RasterOptions {
            format,
            ..Default::default()
        };
        let image = gpu.rasterize(&mut layout, "root", opts).unwrap();
        let receipt = gpu
            .rasterize_into(&mut layout, "root", opts, &mut bytes)
            .unwrap();
        assert_eq!(bytes.as_ptr(), ptr);
        assert_eq!((receipt.pixel_width, receipt.pixel_height), (16, 16));
        let expected = match image.pixels {
            RasterPixels::PremultipliedRgba(p) => {
                assert_eq!(&p[..4], &[128, 0, 64, 128]);
                p
            }
            RasterPixels::StraightRgba(p) => {
                assert_eq!(&p[..4], &[255, 0, 128, 128]);
                p
            }
            RasterPixels::Png(p) => p,
        };
        assert_eq!(bytes, expected);
    }
}

fn svg(color: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8" viewBox="0 0 8 8"><rect width="8" height="8" fill="{color}"/></svg>"#
    )
}

#[test]
fn persistent_targets_isolate_document_images_revisions_and_vectors() {
    use std::fs;
    let dir = std::env::temp_dir().join(format!("zgui-frame-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let resources = ResourceSet::load(ResourceConfig {
        allowed_image_prefixes: vec![dir.display().to_string()],
        ..Default::default()
    })
    .unwrap();
    let prepare = |name: &str, size| {
        let mut root = quad(size);
        let mut image = StaticNode::new("image", Tag::Image);
        image.src = Some(format!("file://{}/{name}", dir.display()));
        image.style = vec![
            ("display".into(), "block".into()),
            ("width".into(), "8px".into()),
            ("height".into(), "8px".into()),
        ];
        root.children.push(image);
        PreparedLayout::prepare(root, options(size), &resources).unwrap()
    };
    let mut gpu = Rasterizer::new();
    let mut check = |layout: &mut PreparedLayout, background, expected: [u8; 4]| {
        let opts = RasterOptions {
            background,
            ..Default::default()
        };
        let warm = gpu.rasterize(layout, "root", opts).unwrap();
        assert_eq!(
            warm,
            Rasterizer::new().rasterize(layout, "root", opts).unwrap()
        );
        let RasterPixels::PremultipliedRgba(bytes) = warm.pixels else {
            panic!("expected raw pixels")
        };
        let center = (4 * warm.pixel_width as usize + 4) * 4;
        assert_eq!(bytes[center..center + 4], expected);
        assert_eq!(
            bytes.last().copied(),
            Some(if background == Opaque { 255 } else { 0 })
        );
    };
    use RasterBackground::{Opaque, Transparent};
    fs::write(dir.join("a.svg"), svg("red")).unwrap();
    fs::write(dir.join("b.svg"), svg("blue")).unwrap();
    let mut red = prepare("a.svg", 16);
    assert!(
        red.missing_assets().is_empty(),
        "{:?}",
        red.missing_assets()
    );
    check(&mut red, Opaque, [255, 0, 0, 255]);
    check(&mut prepare("b.svg", 24), Transparent, [0, 0, 255, 255]);
    check(&mut prepare("b.svg", 24), Opaque, [0, 0, 255, 255]);
    fs::rename(dir.join("a.svg"), dir.join("b.svg")).unwrap();
    check(&mut prepare("b.svg", 24), Transparent, [255, 0, 0, 255]);
    fs::remove_dir_all(&dir).unwrap();
    check(&mut prepare("b.svg", 24), Transparent, [0; 4]);
    check(&mut red, Transparent, [255, 0, 0, 255]);
    for (color, pixel) in [("blue", [0, 0, 255, 255]), ("red", [255, 0, 0, 255])] {
        let mut root = quad(16);
        let mut vector = StaticNode::new("drawing", Tag::Vector);
        vector.svg = Some(svg(color));
        vector.style = vec![
            ("display".into(), "block".into()),
            ("width".into(), "8px".into()),
            ("height".into(), "8px".into()),
        ];
        root.children.push(vector);
        let mut layout = PreparedLayout::prepare(root, options(16), &resources).unwrap();
        check(&mut layout, Transparent, pixel);
    }
}
