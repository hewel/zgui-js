use std::path::PathBuf;

use zgui_static_render::{
    ColorScheme, Extent, Fault, FontFamily, FontFile, FontMode, LayoutMetrics, LogicalPoint,
    MAX_DOCUMENTS, MAX_RASTER_BYTES, MAX_RAW_DIMENSION, OwnedMissingAsset, PrepareOptions,
    PreparedLayout, RasterOptions, RasterReceipt, RasterSocket, Rasterizer, Rect, ResourceConfig,
    ResourceSet, StaticNode, Tag, TextAa, engine_fingerprint,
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
    assert_eq!(base.metrics("root").expect("base root").border_box.width, 200.0);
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

    drop(socket);
    assert!(!socket_path.exists(), "dropping RasterSocket unlinks its socket");
}

#[test]
fn public_dtos_and_engine_metadata_roundtrip_json() {
    assert_eq!(MAX_RAW_DIMENSION, 8192);
    assert_eq!(MAX_RASTER_BYTES, 64 * 1024 * 1024);
    assert_eq!(MAX_DOCUMENTS, 128);
    let fp = engine_fingerprint();
    assert_eq!(fp.len(), 64);
    assert_eq!(fp, engine_fingerprint());

    let cfg = ResourceConfig {
        font_mode: FontMode::Hermetic,
        font_dirs: vec![PathBuf::from("/tmp/fonts")],
        font_files: vec![FontFile {
            path: PathBuf::from("/tmp/a.ttf"),
            aliases: vec!["Alias".into()],
        }],
        allowed_image_prefixes: vec!["/tmp/assets".into()],
    };
    let roundtrip_cfg: ResourceConfig =
        serde_json::from_str(&serde_json::to_string(&cfg).expect("ser cfg")).expect("de cfg");
    assert_eq!(roundtrip_cfg, cfg);

    let node = sample_tree();
    let roundtrip_node: StaticNode =
        serde_json::from_str(&serde_json::to_string(&node).expect("ser node")).expect("de node");
    assert_eq!(roundtrip_node, node);

    let resources = ResourceSet::load(ResourceConfig::default()).expect("load resources");
    let families = resources.font_families();
    assert!(!families.is_empty());
    let roundtrip_families: Vec<FontFamily> =
        serde_json::from_str(&serde_json::to_string(families).expect("ser fonts"))
            .expect("de fonts");
    assert_eq!(roundtrip_families, families);

    let layout = PreparedLayout::prepare(
        node,
        PrepareOptions {
            viewport: Extent {
                width: 200.0,
                height: 120.0,
            },
            scale: 1.0,
            color_scheme: ColorScheme::Dark,
            text_aa: TextAa::Grayscale,
            stylesheets: Vec::new(),
        },
        &resources,
    )
    .expect("prepare");
    let metrics = layout.metrics("root").expect("root metrics");
    let roundtrip_metrics: LayoutMetrics =
        serde_json::from_str(&serde_json::to_string(&metrics).expect("ser metrics"))
            .expect("de metrics");
    assert_eq!(roundtrip_metrics, metrics);

    let point = LogicalPoint { x: 12.5, y: 34.25 };
    let roundtrip_point: LogicalPoint =
        serde_json::from_str(&serde_json::to_string(&point).expect("ser point"))
            .expect("de point");
    assert_eq!(roundtrip_point, point);

    let fault = layout
        .hit_test(LogicalPoint {
            x: f64::NAN,
            y: 0.0,
        })
        .expect_err("NaN fault");
    let roundtrip_fault: Fault =
        serde_json::from_str(&serde_json::to_string(&fault).expect("ser fault"))
            .expect("de fault");
    assert_eq!(roundtrip_fault, fault);

    let missing = OwnedMissingAsset {
        key: "img".into(),
        src: "file:///missing.png".into(),
        reason: "not found".into(),
    };
    let roundtrip_missing: OwnedMissingAsset =
        serde_json::from_str(&serde_json::to_string(&missing).expect("ser missing"))
            .expect("de missing");
    assert_eq!(roundtrip_missing, missing);

    let receipt = serde_json::from_value::<RasterReceipt>(serde_json::json!({
        "pixelX": 0,
        "pixelY": 0,
        "pixelWidth": 100,
        "pixelHeight": 50,
        "logicalRect": Rect { x: 0.0, y: 0.0, width: 50.0, height: 25.0 },
        "scale": 2.0
    }))
    .expect("de receipt");
    assert_eq!(receipt.pixel_width, 100);
}
