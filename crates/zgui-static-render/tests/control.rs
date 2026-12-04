use std::{
    fs,
    io::{self, Cursor, Read, Write},
    os::unix::{
        fs::symlink,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use host_services::unix_socket::{Event, RawSocketImage, Socket};

const RASTER_TOKEN: &str = "deadbeef";

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Client {
    child: Child,
    stream: UnixStream,
    dir: PathBuf,
    seq: u32,
}

impl Client {
    fn start(gpu: bool) -> Self {
        Self::start_with_raster(gpu, false)
    }

    fn start_with_raster(gpu: bool, raster: bool) -> Self {
        Self::launch(gpu, raster, |_, _| {})
    }

    fn launch(gpu: bool, raster: bool, configure: impl FnOnce(&mut Command, &Path)) -> Self {
        // Keep paths short enough for sockaddr_un and all scratch files inside the workspace.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "sr-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("control");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zgui-static-render"));
        cmd.arg("--control-socket").arg(&socket);
        if raster {
            let path = dir.join("raster");
            // Leave a stale socket inode for the renderer to replace.
            drop(UnixListener::bind(&path).unwrap());
            cmd.arg("--raster-socket").arg(path).args(["--raster-token", RASTER_TOKEN]);
        }
        if !gpu {
            cmd.env("ZGUI_BACKENDS", "none");
        }
        configure(&mut cmd, &dir);
        let mut child = cmd.spawn().unwrap();
        let start = Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "renderer exited before connecting"
                    );
                    assert!(
                        start.elapsed() < Duration::from_secs(5),
                        "renderer did not connect"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("accept renderer control connection: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            child,
            stream,
            dir,
            seq: 0,
        }
    }

    fn send(&mut self, mut value: Value) -> Value {
        self.seq += 1;
        let id = format!("request-{}", self.seq);
        value["requestId"] = json!(id);
        let bytes = serde_json::to_vec(&value).unwrap();
        self.stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .unwrap();
        self.stream.write_all(&bytes).unwrap();
        let mut length = [0; 4];
        self.stream.read_exact(&mut length).unwrap();
        let mut response = vec![0; u32::from_be_bytes(length) as usize];
        self.stream.read_exact(&mut response).unwrap();
        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["requestId"], id);
        response
    }

    fn ok(&mut self, value: Value) -> Value {
        let response = self.send(value);
        assert_eq!(response["ok"], true, "{response}");
        response["result"].clone()
    }

    fn error(&mut self, value: Value, code: &str) {
        let response = self.send(value);
        assert_eq!(response["ok"], false, "{response}");
        assert_eq!(response["error"]["code"], code, "{response}");
        assert!(response.get("result").is_none());
    }

    fn prepare(&mut self, root: Value, css: &[&str]) -> Value {
        self.ok(json!({"op":"prepare", "logicalKey":"scene", "viewport":{"width":144,"height":112}, "stylesheets":css,"root":root}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn prepare_hit_and_preview_without_a_gpu() {
    let mut c = Client::start(false);
    c.error(
        json!({"op":"hello","protocolVersion":2}),
        "ERR_PROTOCOL_VERSION",
    );
    c.error(
        json!({"op":"hit","layoutId":"never","x":3,"y":"unexpected"}),
        "ERR_INVALID_REQUEST",
    );
    let hello = c.ok(json!({"op":"hello","protocolVersion":1}));
    assert_eq!(
        hello["limits"],
        json!({"maxRawDimension":8192,"maxRasterBytes":67108864,"maxPreparedDocuments":128})
    );
    let font_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../preview/fonts/NotoSans-Regular.ttf")
        .canonicalize()
        .unwrap();
    let conf = c.ok(json!({"op":"configureResources","fontMode":"hermetic","fontDirs":[font_path.parent().unwrap()],
        "fontFiles":[{"path":font_path,"aliases":["Fixture Sans"]}]}));
    let families = c.ok(json!({"op":"listFonts","resourceSetId":conf["resourceSetId"]}));
    let families = families["families"].as_array().unwrap();
    assert!(families.iter().any(|f| f["name"] == "Fixture Sans"
        && f["faces"].as_array().is_some_and(|faces| {
            faces
                .iter()
                .any(|face| face["weight"] == 400.0 && face["style"] == "normal")
        })));
    assert!(
        families
            .iter()
            .all(|f| matches!(f["name"].as_str(), Some("Noto Sans" | "Fixture Sans"))),
        "{families:?}"
    );
    let prepared = c.prepare(json!({"key":"root","tag":"box","classes":["root"], "children":[
        {"key":"run","tag":"box","classes":["wide"],"children":[{"key":"label","tag":"text","text":"text that is too wide for its parent"}]},
        {"key":"clipText","tag":"box","classes":["clipText"],"text":"taller than the clip"},
        {"key":"hidden","tag":"box","style":[["display","none"],["position","absolute"]]},
        {"key":"pass","tag":"box","classes":["pass"]},
        {"key":"clip","tag":"box","classes":["clip"],"children":[{"key":"overflow","tag":"box","classes":["overflow"]}]},
        {"key":"low","tag":"box","classes":["low"],"children":[{"key":"highChild","tag":"box","classes":["highChild"]}]},
        {"key":"top","tag":"box","classes":["top"]},
        {"key":"inert","tag":"box","attrs":{"inert":""},"classes":["inert"]}
    ]}), &[
        ".root { position:relative; width:100px; height:85px; padding:4px 6px; border:2px solid black } .wide { width: 42px; white-space:nowrap; overflow:hidden; text-overflow:ellipsis; } .clipText {width:120px;height:8px;overflow:clip}",
        ".pass,.clip,.low,.highChild,.top,.inert,.overflow {position:absolute;background:cyan} .pass {inset:0; z-index: 30; pointer-events:none} .clip {left:0;top:50px;width:20px;height:20px;overflow:clip} .overflow {width:50px;height:20px} .low,.top,.inert {left:60px;top:40px;width:25px;height:25px} .low {z-index:1} .top {z-index:2} .inert {z-index:10} .highChild {inset:0;z-index:100}",
    ]);
    let id = &prepared["layoutId"];
    let nodes = &prepared["nodes"];
    assert_eq!(
        nodes["root"]["borderBox"],
        json!({"x":0.0,"y":0.0,"width":100.0,"height":85.0})
    );
    assert_eq!(
        nodes["root"]["contentBox"],
        json!({"x":8.0,"y":6.0,"width":84.0,"height":73.0})
    );
    assert_eq!(nodes["root"]["contentSize"]["width"], 120.0);
    assert_eq!(nodes["run"]["textTruncated"], true);
    assert_eq!(nodes["clipText"]["textTruncated"], true);
    assert_eq!(
        nodes["hidden"]["borderBox"],
        json!({"x":0.0,"y":0.0,"width":0.0,"height":0.0})
    );
    assert_eq!(nodes["hidden"]["display"], "none");
    assert_eq!(nodes["hidden"]["position"], "absolute");
    assert_eq!(nodes["hidden"]["visible"], false);
    let hit =
        |c: &mut Client, x, y| c.ok(json!({"op":"hit","layoutId":id,"x":x,"y":y,"inputSeq":7}));
    assert_eq!(hit(&mut c, 64, 45)["hitKey"], "top");
    assert_eq!(
        hit(&mut c, 7, 59)["chain"],
        json!(["root", "clip", "overflow"])
    );
    assert_eq!(hit(&mut c, 32, 59)["hitKey"], "root");
    assert_eq!(hit(&mut c, 7, 59)["inputSeq"], 7);
    let preview = || {
        json!({"op":"previewConstraints","baseLayoutId":id,"gestureId":"drag","seq":2,
        "viewport":{"width":128,"height":100},"rootStylePatch":[["width","50vw"]]})
    };
    assert_eq!(c.ok(preview())["nodes"]["root"]["borderBox"]["width"], 64.0);
    c.error(preview(), "ERR_INVALID_REQUEST");
    assert_eq!(
        c.ok(json!({"op":"endPreview","gestureId":"drag"}))["gestureId"],
        "drag"
    );
    assert_eq!(hit(&mut c, 64, 45)["hitKey"], "top");
    assert_eq!(
        c.ok(json!({"op":"release","layoutId":id}))["released"],
        true
    );
    assert_eq!(
        c.ok(json!({"op":"release","layoutId":id}))["released"],
        false
    );
    c.error(
        json!({"op":"hit","layoutId":id,"x":4,"y":5}),
        "ERR_LAYOUT_EVICTED",
    );
}

#[test]
fn static_fields_capture_policy_and_asset_authority() {
    let mut c = Client::start(false);
    let prepared = c.prepare(json!({"key":"root","tag":"column", "children":[
        {"key":"password","tag":"field","secure":true,"value":"a👩‍🚀b"},
        {"key":"masked-reference","tag":"field","value":"•••"},
        {"key":"empty","tag":"field","placeholder":"Placeholder"},
        {"key":"nonempty","tag":"field","value":"Placeholder"},
        {"key":"editor","tag":"editor","secure":true,"value":"some ordinary content"},
        {"key":"editor-reference","tag":"editor","value":"some ordinary content"},
        {"key":"read-only","tag":"editor","readOnly":true,"value":"some ordinary content"},
        {"key":"role","tag":"box","attrs":{"role":"passwordInput"},"style":[["height","10px"]]},
        {"key":"plain","tag":"box","style":[["position","absolute"],["top","0"],["left","125px"],["width","10px"],["height","10px"],["background","blue"]]},
        {"key":"under-password","tag":"box","style":[["position","absolute"],["top","0"],["left","0"],["width","100px"],["height","15px"],["z-index","-1"],["background","blue"]]}
    ]}), &["field,editor { width:max-content; font:12px/14px 'Noto Sans'; } field:empty::before { content:attr(placeholder); } editor:read-only { padding-right:9px; }"]);
    let nodes = &prepared["nodes"];
    let width = |key: &str| nodes[key]["borderBox"]["width"].as_f64().unwrap();
    assert_eq!(width("password"), width("masked-reference"));
    assert!(width("empty") > 15.0);
    assert_eq!(width("empty"), width("nonempty"));
    assert_eq!(width("editor"), width("editor-reference"));
    assert_eq!(width("read-only"), width("editor") + 9.0);
    assert_eq!(
        prepared["secureKeys"],
        json!(["editor", "password", "role"])
    );
    let id = &prepared["layoutId"];
    let raster = |key| json!({"op":"raster","layoutId":id,"targetKey":key,"scale":1,"opaque":false,"delivery":{"kind":"pngBytes"}});
    for key in ["root", "password", "role", "under-password"] {
        c.error(raster(key), "ERR_SECURE_CAPTURE_DENIED");
    }
    assert_eq!(
        c.ok(json!({"op":"hit","layoutId":id,"x":1,"y":7}))["hitKey"],
        "password"
    );
    c.error(raster("plain"), "ERR_GPU_UNAVAILABLE");

    let sampled = c.prepare(json!({"key":"root","tag":"box","children":[
        {"key":"secret","tag":"box","classes":["secret"],"secure":true},
        {"key":"glass","tag":"box","classes":["glass"]}
    ]}), &[".secret,.glass{position:absolute;top:12px;width:8px;height:8px} .secret{left:4px;background:red} .glass{left:17px;backdrop-filter:blur(4px);background:#ffffff40}"]);
    c.error(
        json!({"op":"raster","layoutId":sampled["layoutId"],"targetKey":"glass","scale":1,
        "opaque":false,"delivery":{"kind":"pngBytes"}}),
        "ERR_SECURE_CAPTURE_DENIED",
    );
    assert_eq!(
        c.ok(json!({"op":"hit","layoutId":sampled["layoutId"],"x":19,"y":14}))["hitKey"],
        "glass"
    );

    let allowed = c.dir.join("allowed");
    fs::create_dir(&allowed).unwrap();
    let allowed = allowed.canonicalize().unwrap();
    let source = allowed.join("icon.svg");
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="6" height="4"><rect width="6" height="4" fill="red"/></svg>"#;
    fs::write(&source, svg).unwrap();
    let outside = allowed.parent().unwrap().join("outside.svg");
    fs::write(&outside, svg).unwrap();
    symlink(&outside, allowed.join("escape.svg")).unwrap();
    c.ok(json!({"op":"configureResources","fontMode":"hermetic","allowedImagePrefixes":[allowed]}));
    let prepared = c.prepare(json!({"key":"root","tag":"column","children":[
        {"key":"allowed","tag":"image","src":format!("file://{}", source.display())},
        {"key":"escape","tag":"image","src":format!("file://{}/escape.svg", allowed.display())},
        {"key":"parent","tag":"image","src":format!("file://{}/../outside.svg", allowed.display())},
        {"key":"remote","tag":"image","src":"https://example.test/image.png"}
    ]}), &["image {align-self:start}"]);
    let measured = &prepared["nodes"]["allowed"]["borderBox"];
    assert_eq!(measured["width"], 6.0);
    assert_eq!(measured["height"], 4.0);
    assert_eq!(
        prepared["missingAssets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["escape", "parent", "remote"]
    );
    for svg in [
        "<!DOCTYPE svg><svg/>",
        "<html/>",
        "<svg><feImage href='file:///etc/passwd'/></svg>",
        "<svg><image href='file:///etc/passwd'/></svg>",
    ] {
        c.error(
            json!({"op":"prepare","logicalKey":"bad-vector","viewport":{"width":40,"height":40},
            "root":{"key":"vector","tag":"vector","svg":svg}}),
            "ERR_INVALID_REQUEST",
        );
    }
}

fn decode_png(result: &Value) -> (u32, u32, Vec<u8>) {
    assert_eq!(result["premultiplied"], false);
    let encoded = STANDARD
        .decode(result["pngBase64"].as_str().unwrap())
        .unwrap();
    let mut decoder = png::Decoder::new(Cursor::new(encoded)).read_info().unwrap();
    let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
    let info = decoder.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(result["pixelWidth"], info.width);
    assert_eq!(result["pixelHeight"], info.height);
    (info.width, info.height, pixels)
}

#[test]
fn startup_shaders_render_through_css_and_respect_capture_bounds() {
    let mut c = Client::launch(true, false, |cmd, dir| {
        fs::write(
            dir.join("ink.wgsl"),
            r#"
struct Params { alpha: f32 }
fn shade(in: ShaderInput, p: Params) -> vec4<f32> {
    return premultiplied(vec3<f32>(1.0, 0.0, 0.0), p.alpha);
}"#,
        )
        .unwrap();
        fs::write(
            dir.join("split.wgsl"),
            r#"
struct Params { split: f32 }
fn coverage(in: ShaderInput, p: Params) -> f32 {
    return select(0.0, 1.0, in.uv.x < p.split);
}"#,
        )
        .unwrap();
        fs::write(dir.join("shift.wgsl"), r#"
fn apply(in: ShaderInput, p: Params, tex: texture_2d<f32>, s: sampler, region: FilterSource) -> vec4<f32> {
    let c = source_at(tex, s, region, in.local - vec2<f32>(4.0 * in.scale, 0.0));
    let x = in.local.x / in.scale;
    return select(c, c.bgra, in.size.x == 32.0 * in.scale && x >= 10.0 && x < 14.0);
}"#).unwrap();
        let manifest = dir.join("effects.json");
        fs::write(
            &manifest,
            json!([
                {"name":"ink","mode":"paint","path":"ink.wgsl"},
                {"name":"split","mode":"coverage","path":"split.wgsl"},
                {"name":"shift","mode":"filter","path":"shift.wgsl","reach":4}
            ])
            .to_string(),
        )
        .unwrap();
        cmd.arg("--shader-manifest").arg(manifest);
    });
    let doc = c.prepare(json!({"key":"canvas","tag":"box","classes":["canvas"],"children":[
        {"key":"paint","tag":"box","classes":["paint"]},
        {"key":"mask","tag":"box","classes":["mask"]},
        {"key":"filtered","tag":"box","classes":["filtered"],"children":[
            {"key":"stripe","tag":"box","classes":["stripe"]}]}
    ]}), &[
        ".canvas{position:relative;width:64px;height:16px} .canvas>*{position:absolute;top:0;height:16px}",
        ".paint{width:16px;--zgui-shader:ink;--ink-alpha:0.5} .mask{left:16px;width:16px;background:lime;--zgui-shape:split;--split-split:0.5}",
        ".filtered{left:32px;width:32px;--zgui-filter:shift} .stripe{position:absolute;left:6px;width:4px;height:16px;background:red;--zgui-filter:none}",
    ]);
    let request = |crop: Value| json!({"op":"raster","layoutId":doc["layoutId"],"targetKey":"canvas","crop":crop,"scale":1,"opaque":false,"delivery":{"kind":"pngBytes"}});
    let (width, _, rgba) = decode_png(&c.ok(request(Value::Null)));
    let pixel = |x: usize| &rgba[(width as usize * 8 + x) * 4..][..4];
    assert_eq!(pixel(8), [255, 0, 0, 128], "paint receives CSS alpha");
    assert_eq!(pixel(19), [0, 255, 0, 255]);
    assert_eq!(pixel(29), [0, 0, 0, 0], "coverage masks the right half");
    assert_eq!(
        pixel(43),
        [0, 0, 255, 255],
        "filter shifts and recolors the stripe"
    );
    for scale in [1, 2] {
        let mut req = request(json!({"x":43,"y":8,"width":1,"height":1}));
        req["scale"] = json!(scale);
        let (_, _, crop) = decode_png(&c.ok(req));
        for cropped in crop.as_chunks::<4>().0 {
            assert_eq!(
                cropped,
                pixel(43),
                "crop changed filter coordinates or input at {scale}x"
            );
        }
    }

    let glass = c.prepare(json!({"key":"root","tag":"box","children":[
        {"key":"source","tag":"box","classes":["source"]},
        {"key":"lens","tag":"box","classes":["lens"]}]}), &[
        ".source,.lens{position:absolute;top:0;height:16px} .source{left:8px;width:4px;background:red} .lens{left:0;width:32px;--zgui-backdrop-filter:shift}",
    ]);
    let result = c.ok(json!({"op":"raster","layoutId":glass["layoutId"],"targetKey":"lens","crop":{"x":13,"y":4,"width":1,"height":1},"scale":1,"opaque":false,"delivery":{"kind":"pngBytes"}}));
    assert_eq!(
        decode_png(&result).2,
        [0, 0, 255, 255],
        "backdrop samples its sibling exactly once"
    );

    let secure = c.prepare(json!({"key":"root","tag":"box","children":[
        {"key":"private","tag":"box","secure":true,"classes":["private"]},
        {"key":"glass","tag":"box","classes":["glass"]}]}), &[
        ".private,.glass{position:absolute;top:8px;width:8px;height:8px} .private{left:0} .glass{left:10px;--zgui-backdrop-filter:shift}",
    ]);
    c.error(json!({"op":"raster","layoutId":secure["layoutId"],"targetKey":"glass","scale":1,"opaque":false,"delivery":{"kind":"pngBytes"}}), "ERR_SECURE_CAPTURE_DENIED");
}

#[test]
fn offscreen_regions_preserve_viewport_effects_and_alpha() {
    let mut c = Client::start(true);
    let prepared = c.prepare(json!({"key":"canvas","tag":"box", "classes":["canvas"], "children":[
        {"key":"caster","tag":"box","classes":["caster"]},
        {"key":"blue","tag":"box","classes":["blue"]},
        {"key":"orange","tag":"box","classes":["orange"]},
        {"key":"glass","tag":"box","classes":["glass"]},
        {"key":"vector","tag":"vector","d":"M0,0 L10,0 L10,10 L0,10 Z","viewBox":"0 0 10 10","classes":["vector"]}
    ]}), &[
        ".canvas {position: relative; width:128px; height:96px} .canvas > * { position:absolute }",
        ".caster {left:8px;top:16px;width:16px;height:24px;background:green;box-shadow:20px 0 8px 0 #80ff0080}",
        ".blue {left:34px;top:54px;width:36px;height:24px;background:blue} .orange {left:70px;top:54px;width:36px;height:24px;background:orange}",
        ".glass {left:50px;top:48px;width:44px;height:36px;backdrop-filter:blur(4px);background:#ffffff20}",
        ".vector {left:48px; top:24px; width:10vw;height:16px;color:#a040ff}",
    ]);
    let id = &prepared["layoutId"];
    let request = |crop: Value, opaque: bool, scale: f64| json!({"op":"raster","layoutId":id,"targetKey":"canvas","scale":scale,"crop":crop,"opaque":opaque,"delivery":{"kind":"pngBytes"}});
    let scale = 1.25;
    let (width, height, full) = decode_png(&c.ok(request(Value::Null, false, scale)));
    assert_eq!((width, height), (160, 120));
    let pixel =
        |x: usize, y: usize| &full[(y * width as usize + x) * 4..(y * width as usize + x + 1) * 4];
    assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
    let shadow_alpha = pixel(43, 33)[3];
    assert!(
        (1..=128).contains(&shadow_alpha),
        "outer shadow did not extend beyond its caster: {shadow_alpha}"
    );
    let blend = pixel(87, 78);
    assert!(
        blend[0] > 35 && blend[2] > 35,
        "backdrop did not mix the two sides: {blend:?}"
    );
    let vector = pixel(66, 42);
    assert!(
        vector[2] > 160 && vector[3] > 240,
        "vector path was not rasterized: {vector:?}"
    );
    for (x, y, w, h) in [(28, 16, 32, 28), (60, 52, 24, 24)] {
        let (cw, ch, crop) = decode_png(&c.ok(request(
            json!({"x":x,"y":y,"width":w,"height":h}),
            false,
            scale,
        )));
        let (dx, dy) = (x * 5 / 4, y * 5 / 4);
        assert_eq!((cw, ch), (w * 5 / 4, h * 5 / 4));
        for row in 0..ch as usize {
            let first = ((dy as usize + row) * width as usize + dx as usize) * 4;
            assert_eq!(
                &crop[row * cw as usize * 4..(row + 1) * cw as usize * 4],
                &full[first..first + cw as usize * 4],
                "crop origin ({x}, {y}), row {row}"
            );
        }
    }
    let (_, _, opaque) = decode_png(&c.ok(request(
        json!({"x":0,"y":0,"width":4,"height":4}),
        true,
        0.25,
    )));
    assert_eq!(opaque, [0, 0, 0, 255]);
    let (w, h, _) = decode_png(&c.ok(request(
        json!({"x":0,"y":0,"width":1,"height":1}),
        false,
        17.0,
    )));
    assert_eq!((w, h), (17, 17));
    let hit = c.ok(json!({"op":"hit","layoutId":id,"x":13,"y":20}));
    assert_eq!(hit["hitKey"], "caster");
    let resized = c.ok(json!({"op":"previewConstraints","baseLayoutId":id,"gestureId":"g","seq":1,
        "viewport":{"width":160,"height":112},"rootStylePatch":[["width","100vw"]],
        "raster":{"targetKey":"canvas","scale":0.25,"opaque":false,"delivery":{"kind":"rawRgbaBase64"}}}));
    assert_eq!(resized["nodes"]["canvas"]["borderBox"]["width"], 160.0);
    let pixels = &resized["raster"];
    assert_eq!(pixels["premultiplied"], true);
    assert_eq!(
        STANDARD
            .decode(pixels["rawRgbaBase64"].as_str().unwrap())
            .unwrap()
            .len(),
        40 * 24 * 4
    );
    c.ok(json!({"op":"endPreview","gestureId":"g"}));

    let directory = c.dir.canonicalize().unwrap();
    let image = directory.join("color.svg");
    fs::write(&image, r##"<svg xmlns="http://www.w3.org/2000/svg" width="6" height="4"><rect width="6" height="4" fill="#efc200"/></svg>"##).unwrap();
    let live = c.ok(json!({"op":"configureResources","fontMode":"live","fontDirs":[Path::new(env!("CARGO_MANIFEST_DIR")).join("../../preview/fonts")],
        "allowedImagePrefixes":[directory]}));
    let fonts = c.ok(json!({"op":"listFonts","resourceSetId":live["resourceSetId"]}));
    assert!(
        fonts["families"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "Noto Sans CJK SC")
    );
    let art = c.ok(json!({"op":"prepare","logicalKey":"text-and-image","resourceSetId":live["resourceSetId"],
        "viewport":{"width":144,"height":112},"colorScheme":"dark",
        "stylesheets":[".badge{width:110px;height:56px} .run{font:20px/24px 'Noto Sans';color:red} .run::before{content:'M';color:blue} .run::after{content:'M';color:lime} image{display:block;align-self:start} @media(prefers-color-scheme:dark){.badge{padding-left:5px}} @keyframes at-start{from{width:31px}to{width:80px}} .animated{height:4px;width:80px;animation:at-start 3s linear}"],
        "root":{"key":"canvas","tag":"column","classes":["badge"],"children":[
            {"key":"line","tag":"box","children":[{"key":"text","tag":"text","classes":["run"],"text":"M"}]},
            {"key":"image","tag":"image","src":format!("file://{}",image.display())},
            {"key":"animated","tag":"box","classes":["animated"]}
        ]}}));
    assert_eq!(art["nodes"]["canvas"]["contentBox"]["x"], 5.0);
    assert_eq!(art["nodes"]["animated"]["borderBox"]["width"], 31.0);
    assert_eq!(art["missingAssets"], json!([]));
    let mut paint = request(Value::Null, false, 1.0);
    paint["layoutId"] = art["layoutId"].clone();
    let (_, _, pixels) = decode_png(&c.ok(paint.clone()));
    for color in [[0, 0, 255], [255, 0, 0], [0, 255, 0]] {
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[..3] == color && pixel[3] > 160),
            "missing glyph paint {color:?}"
        );
    }
    paint["targetKey"] = json!("image");
    let (w, h, pixels) = decode_png(&c.ok(paint));
    assert_eq!((w, h), (6, 4));
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|rgba| *rgba == [239, 194, 0, 255])
    );

    let big = c.ok(json!({"op":"prepare","logicalKey":"big","viewport":{"width":23000,"height":64000},
        "stylesheets":[".canvas{position:relative;width:100vw;height:100vh;background:#1325ab} .glass{position:absolute;inset:0;backdrop-filter:blur(4px)}"],
        "root":{"key":"canvas","tag":"box","classes":["canvas"],"children":[{"key":"glass","tag":"box","classes":["glass"]}]}}));
    assert_eq!(big["nodes"]["canvas"]["borderBox"]["height"], 64000.0);
    let mut req = request(Value::Null, false, 1.0);
    req["layoutId"] = big["layoutId"].clone();
    c.error(req.clone(), "ERR_LIMIT_EXCEEDED");
    req["crop"] = json!({"x":22990,"y":63990,"width":10,"height":10});
    let (w, h, pixels) = decode_png(&c.ok(req));
    assert_eq!((w, h), (10, 10));
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|rgba| *rgba == [19, 37, 171, 255])
    );
}

#[test]
fn authenticated_raster_socket_delivers_sealed_pixels_and_never_sends_secure_rasters() {
    use std::{os::unix::fs::PermissionsExt, sync::{Arc, mpsc}};

    fn connect(path: &Path) -> (Socket, mpsc::Receiver<()>) {
        let (wake, inbox) = mpsc::channel();
        let socket = Socket::connect_raw_images(path.into(), Arc::new(move || {
            let _ = wake.send(());
        })).unwrap();
        socket.send(&json!({"op":"auth","version":1,"token":RASTER_TOKEN}).to_string()).unwrap();
        (socket, inbox)
    }

    fn next_event(socket: &Socket, inbox: &mpsc::Receiver<()>) -> Event {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = socket.try_recv() {
                return event;
            }
            inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        }
    }

    fn expect_raster(result: &Value, event: Event, ticket: &str, rgba: [u8; 4]) {
        assert_eq!(result["ticket"], ticket);
        assert_eq!(result["rasterKey"], "stage/artboard");
        assert_eq!(result["pixelWidth"], 5);
        assert_eq!(result["pixelHeight"], 3);
        assert_eq!(result["premultiplied"], true);
        assert!(result.get("rawRgbaBase64").is_none() && result.get("pngBase64").is_none());
        let Event::RawImage(RawSocketImage {
            ticket: wire_ticket, raster_key, width, height, premultiplied, pixels,
        }) = event else {
            panic!("renderer must send a sealed raw raster");
        };
        assert_eq!((wire_ticket.as_str(), raster_key.as_str()), (ticket, "stage/artboard"));
        assert_eq!((width, height, premultiplied), (5, 3, true));
        assert_eq!(&*pixels, &rgba.repeat(15));
    }

    let mut c = Client::start_with_raster(true, true);
    let path = c.dir.canonicalize().unwrap().join("raster");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let plain = c.prepare(json!({"key":"root","tag":"box","style":[
        ["width","20px"],["height","16px"],["background","#406080"]
    ]}), &[]);
    let protected = c.prepare(json!({"key":"root","tag":"box","children":[
        {"key":"secret","tag":"box","classes":["secret"],"secure":true},
        {"key":"glass","tag":"box","classes":["glass"]}
    ]}), &[".secret,.glass{position:absolute;top:12px;width:8px;height:8px} .secret{left:4px;background:red} .glass{left:17px;backdrop-filter:blur(4px);background:#ffffff40}"]);
    let layout = &plain["layoutId"];
    let raster = |ticket| json!({"targetKey":"root","scale":1,"opaque":false,
        "crop":{"x":2,"y":1,"width":5,"height":3},
        "delivery":{"kind":"rasterSocket","ticket":ticket,"rasterKey":"stage/artboard"}});
    let request = |ticket| {
        let mut value = raster(ticket);
        value["op"] = json!("raster");
        value["layoutId"] = layout.clone();
        value
    };

    let mut intruder = UnixStream::connect(&path).unwrap();
    intruder.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let bad_auth = br#"{"op":"auth","version":1,"token":"bad"}"#;
    intruder.write_all(&((bad_auth.len() as u32) + 1).to_be_bytes()).unwrap();
    intruder.write_all(&[0]).unwrap();
    intruder.write_all(bad_auth).unwrap();
    assert_eq!(intruder.read(&mut [0; 1]).unwrap(), 0, "wrong token must close without a response");
    let unavailable = c.send(request("no-peer"));
    assert_eq!(unavailable["error"], json!({"code":"ERR_RESOURCE_DENIED",
        "message":"no authenticated raster socket client connected"}));

    let (socket, inbox) = connect(&path);
    // The auth frame has no acknowledgement and is scheduled independently of control.
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        let response = c.send(request("first"));
        if response["ok"] == true {
            break response["result"].clone();
        }
        assert_eq!(response["error"]["code"], "ERR_RESOURCE_DENIED", "{response}");
        assert!(Instant::now() < deadline, "renderer did not accept Studio auth");
        thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(result["layoutId"], *layout);
    assert_eq!(result["logicalRect"], json!({"x":2.0,"y":1.0,"width":5.0,"height":3.0}));
    expect_raster(&result, next_event(&socket, &inbox), "first", [0x40, 0x60, 0x80, 0xff]);

    let mut denied = request("secure");
    denied["layoutId"] = protected["layoutId"].clone();
    denied["targetKey"] = json!("glass");
    denied["crop"] = Value::Null;
    c.error(denied, "ERR_SECURE_CAPTURE_DENIED");
    let preview = c.ok(json!({"op":"previewConstraints","baseLayoutId":layout,"gestureId":"resize",
        "seq":1,"viewport":{"width":144,"height":112},"raster":raster("preview"),
        "rootStylePatch":[["background","#003344"]]}));
    expect_raster(&preview["raster"], next_event(&socket, &inbox), "preview", [0, 0x33, 0x44, 0xff]);

    let (latest, latest_inbox) = connect(&path);
    assert_eq!(next_event(&socket, &inbox), Event::Close(None), "new authenticated peer replaces the old one");
    let result = c.ok(request("latest"));
    expect_raster(&result, next_event(&latest, &latest_inbox), "latest", [0x40, 0x60, 0x80, 0xff]);
    latest.close().unwrap();
    c.error(request("disconnected"), "ERR_RESOURCE_DENIED");
    assert_eq!(c.ok(json!({"op":"hit","layoutId":layout,"x":3,"y":3}))["hitKey"], "root");
}

#[test]
fn fit_content_document_reports_laid_out_extent_hits_and_renders_below_viewport() {
    let mut c = Client::start(true);
    let prepared = c.ok(json!({
        "op": "prepare",
        "logicalKey": "fit-content-board",
        "viewport": { "width": 200, "height": 64 },
        "root": {
            "key": "surface",
            "tag": "column",
            "style": [
                ["width", "200px"],
                ["min-height", "64px"],
                ["height", "auto"],
                ["display", "flex"],
                ["flex-direction", "column"]
            ],
            "children": [
                {
                    "key": "header",
                    "tag": "box",
                    "style": [["height", "60px"], ["background", "#102030"]]
                },
                {
                    "key": "lower",
                    "tag": "box",
                    "style": [["height", "160px"], ["background", "#2080c0"]]
                }
            ]
        }
    }));
    assert_eq!(prepared["logicalWidth"], 200.0);
    assert_eq!(prepared["logicalHeight"], 220.0);
    let id = &prepared["layoutId"];

    let hit = c.ok(json!({"op":"hit","layoutId":id,"x":100,"y":180,"inputSeq":9}));
    assert_eq!(hit["hitKey"], "lower");
    assert_eq!(hit["chain"], json!(["surface", "lower"]));
    assert_eq!(hit["inputSeq"], 9);

    let (w, h, pixels) = decode_png(&c.ok(json!({
        "op": "raster",
        "layoutId": id,
        "targetKey": "surface",
        "scale": 2.0,
        "crop": { "x": 20, "y": 120, "width": 40, "height": 40 },
        "opaque": true,
        "delivery": { "kind": "pngBytes" }
    })));
    assert_eq!((w, h), (80, 80));
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|rgba| *rgba == [0x20, 0x80, 0xc0, 0xff]),
        "cropped raster below initial viewport height must paint the lower child"
    );

    let preview = c.ok(json!({
        "op": "previewConstraints",
        "baseLayoutId": id,
        "gestureId": "fit-resize",
        "seq": 1,
        "viewport": { "width": 160, "height": 64 },
        "rootStylePatch": [["width", "160px"], ["min-height", "64px"]]
    }));
    assert_eq!(preview["logicalWidth"], 160.0);
    assert_eq!(preview["logicalHeight"], 220.0);
    c.ok(json!({"op":"endPreview","gestureId":"fit-resize"}));
}

#[test]
fn standalone_normal_dependencies_exclude_interactive_crates() {
    let output = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "zgui-static-render",
            "-e",
            "normal",
            "--prefix",
            "none",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = std::str::from_utf8(&output.stdout).unwrap();
    let forbidden = [
        "zgui",
        "zgui-runtime",
        "zgui-reactive",
        "zgui-input",
        "zgui-a11y",
        "zgui-scroll",
        "zgui-anim",
        "zgui-view",
        "zgui-view-dom",
        "zgui-elements",
        "v8",
        "rquickjs",
        "rquickjs-core",
        "rquickjs-sys",
        "ui-bridge",
        "host-services",
        "js-runtime",
        "zgui-platform-wayland",
    ];
    for package in tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        assert!(
            !forbidden.contains(&package),
            "normal dependency {package} must not be linked"
        );
    }
}
