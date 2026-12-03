use zgui_static_render::{
    Extent, PrepareOptions, PreparedLayout, RasterOptions, RasterSocket, Rasterizer,
    ResourceConfig, ResourceSet, StaticNode, Tag,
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
