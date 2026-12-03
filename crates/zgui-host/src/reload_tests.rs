use super::*;
use crate::{
    package::Capabilities,
    session::{ResourceCounts, Session},
    test_package::Fixture,
};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Instant};
use zgui::runtime::ImageState;
use zgui_platform_headless::Headless;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[test]
fn changing_only_named_image_prefixes_alongside_css_requires_a_new_session() {
    let original = Fixture::new("", ":root { color: red; }").package();
    let css_only = Fixture::new("", ":root { color: blue; }").package();
    let new_authority = Fixture::new("", ":root { color: blue; }")
        .with_capabilities(Capabilities {
            named_image_prefixes: vec!["wallpapers".into()],
            ..Default::default()
        })
        .package();
    assert!(original.is_css_only_successor(&css_only));
    assert!(!original.is_css_only_successor(&new_authority));
}

#[test]
fn reload_resolves_the_replacement_manifest_with_the_same_launch_bindings() -> TestResult {
    const SOURCE: &str = r#"
        export const hostApiVersion = 1;
        const resolutions = __zguiServices.getResolvedCapabilities();
        const [name] = Object.keys(resolutions.namedSockets);
        const endpoint = __zguiServices.getAuthorizedEndpoint(name);
        const [imageName] = Object.keys(resolutions.namedImagePrefixes);
        const imagePrefix = __zguiServices.getAuthorizedImagePrefix(imageName);
        if (Object.getPrototypeOf(resolutions.namedImagePrefixes) !== null ||
            __zguiServices.getAuthorizedImagePrefix('optional') !== null) {
            throw Error('invalid named image prefix snapshot');
        }
        for (const name of ['hidden', 'x'.repeat(8192), '\uD800']) {
            try {
                __zguiServices.getAuthorizedImagePrefix(name);
                throw Error('undeclared image prefix must not be queried');
            } catch (error) {
                if (!(error instanceof Error) || error.code !== 'E_CAPABILITY') throw error;
            }
        }
        export function mount(root) {
            const result = JSON.stringify({ resolutions, endpoint, imagePrefix });
            __zgui.insertNode(root, __zgui.createTextNode(result), null);
            for (const dir of [imagePrefix, resolutions.imagePrefixes[0], `${imagePrefix}-outside`]) {
                const image = __zgui.createElement('image');
                __zgui.setProperty(image, 'style', 'display:block;width:24px;height:24px');
                __zgui.setProperty(image, 'src', `file://${dir}/sample.svg`);
                __zgui.insertNode(root, image, null);
            }
            return () => __zgui.clearRoot(root);
        }
    "#;
    let paths = Fixture::new("", "");
    let directory = &paths.package().directory;
    let [old_named, new_named, old_unix, new_unix, old_images, new_images] =
        ["before.sock", "after.sock", "old.sock", "new.sock", "old-media", "new-media"]
            .map(|name| directory.join(name).into_os_string().into_string().expect("UTF-8 fixture path"));
    let named_dir = |name| directory.join(name).into_os_string().into_string().expect("UTF-8 fixture path");
    let before_dir = named_dir("before-media");
    let after_dir = named_dir("after-media");
    let before_outside = format!("{before_dir}-outside");
    let after_outside = format!("{after_dir}-outside");
    for dir in [&before_dir, &after_dir, &old_images, &new_images, &before_outside, &after_outside] {
        fs::create_dir(dir)?;
        fs::write(
            Path::new(dir).join("sample.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><rect width="24" height="24" fill="green"/></svg>"#,
        )?;
    }
    let first = Fixture::new(SOURCE, "").with_capabilities(Capabilities {
        named_sockets: vec!["before".into()],
        unix_sockets: vec![old_unix.clone()],
        image_prefixes: vec![old_images.clone()],
        named_image_prefixes: vec!["before".into(), "optional".into()],
        ..Default::default()
    });
    let second = Fixture::new(SOURCE, "").with_capabilities(Capabilities {
        named_sockets: vec!["after".into()],
        unix_sockets: vec![new_unix.clone()],
        image_prefixes: vec![new_images.clone()],
        named_image_prefixes: vec!["after".into(), "optional".into()],
        ..Default::default()
    });
    let bindings = RuntimeBindings {
        sockets: [("before".into(), old_named.clone()), ("after".into(), new_named.clone())].into(),
        image_prefixes: [
            ("before".into(), before_dir.clone()),
            ("after".into(), after_dir.clone()),
            ("hidden".into(), before_outside.clone()),
        ].into(),
    };
    let pending = Rc::new(RefCell::new(Vec::new()));
    let roots = pending.clone();
    let native = zgui::app().with_renderer(Box::new(|_, target| {
        let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
        zgui::render::Renderer::configure(&mut renderer, target);
        Ok(Box::new(renderer))
    })).into_handler(move || Root(roots.clone()))?.into_runtime();
    let mut application = Application::new(native, pending, Some(first.package()), bindings)?;
    let cx = Headless::new();
    application.surfaces_available(&cx);

    let snapshot = |session: &Session| -> TestResult<Value> {
        let region = session.primary_region();
        Ok(serde_json::from_str(&region.dom.text_content(region.root))?)
    };
    let check_images = |application: &mut Application, allowed: [&str; 2], denied: &str| {
        let deadline = Instant::now() + Duration::from_secs(3);
        let allowed = allowed.map(|dir| format!("file://{dir}/sample.svg"));
        let denied = format!("file://{denied}/sample.svg");
        loop {
            let surface = application.native.windows()[0].surface().id();
            application.surface_event(&cx, surface, SurfaceEvent::RedrawRequested);
            let images = application.native.windows()[0].image_resources();
            if allowed.iter().all(|uri| images.resources.iter().any(|image| {
                image.source == *uri && image.state == ImageState::Ready
            })) && images.failures.iter().any(|message| {
                message.contains("not an authorized file URI") && message.contains(&denied)
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "unexpected live image results: {images:?}");
            std::thread::yield_now();
        }
    };
    let result = (|| -> TestResult {
        let first_session = application.host.sessions().next().ok_or("initial session did not mount")?.clone();
        assert_eq!(snapshot(&first_session)?, json!({
            "resolutions": {
                "namedSockets": {"before": old_named}, "unixSockets": [old_unix], "imagePrefixes": [old_images],
                "namedImagePrefixes": {"before": before_dir, "optional": null}
            },
            "endpoint": old_named, "imagePrefix": before_dir
        }), "initial generation sees only its manifest grants");
        check_images(&mut application, [&before_dir, &old_images], &before_outside);

        let document = first_session.primary_region().document;
        let outcome = application.replace_session(&cx, SessionModule::package(second.package())).ok_or("no mount region to reload")?;
        assert!(matches!(outcome, ReloadOutcome::Mounted { generation, .. } if generation == first_session.generation + 1), "{outcome:?}");
        let second_session = application.host.session(document).ok_or("replacement session did not mount")?;
        assert_eq!(snapshot(second_session)?, json!({
            "resolutions": {
                "namedSockets": {"after": new_named}, "unixSockets": [new_unix], "imagePrefixes": [new_images],
                "namedImagePrefixes": {"after": after_dir, "optional": null}
            },
            "endpoint": new_named, "imagePrefix": after_dir
        }), "replacement sees its new grants and none of the old grants");
        check_images(&mut application, [&after_dir, &new_images], &after_outside);
        assert_eq!(first_session.counts(), ResourceCounts::default(), "the predecessor retires cleanly");
        Ok(())
    })();
    application.shutting_down(&cx);
    let failure = application.failure.clone();
    drop(application);
    zgui::reactive::shutdown();
    result?;
    if let Some(error) = failure.borrow_mut().take() { return Err(error.into()); }
    Ok(())
}
