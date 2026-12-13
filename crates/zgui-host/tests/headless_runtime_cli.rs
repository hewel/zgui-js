use std::{
    fs::{self, DirBuilder},
    io::{BufRead, BufReader, Write},
    os::unix::{fs::DirBuilderExt, net::UnixListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HOST: &str = env!("CARGO_BIN_EXE_zgui-host");
const NOTO_SANS_REGULAR: &[u8] = include_bytes!("../../../preview/fonts/NotoSans-Regular.ttf");

/// Serialize headless `wgpu` (`llvmpipe`) processes so CPU rasterizer contention cannot skew
/// timing or startup bounds during multi-threaded `cargo test` runs.
static HEADLESS_GPU_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "zgui-hl-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn write_bundle(
        &self,
        name: &str,
        app_js: &str,
        css: &str,
        capabilities: Value,
        window: Option<Value>,
        with_font: bool,
    ) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir(&dir).unwrap();
        let style = json!({
            "name": "lightningcss",
            "profile": "lightningcss-v1",
            "configDigest": sha256_prefixed(b"headless-test")
        });
        let build_info = serde_json::to_vec(&json!({ "styleSystem": style })).unwrap();

        let mut raw_files: Vec<(&str, &[u8])> = vec![
            ("app.mjs", app_js.as_bytes()),
            (
                "app.mjs.map",
                br#"{"version":3,"sources":[],"names":[],"mappings":""}"#,
            ),
            ("build-info.json", &build_info),
        ];
        let mut styles = Vec::new();
        if !css.is_empty() {
            raw_files.push(("app.css", css.as_bytes()));
            styles.push("app.css");
        }
        let mut fonts = Vec::new();
        let mut assets = Vec::new();
        if with_font {
            raw_files.push(("NotoSans-Regular.ttf", NOTO_SANS_REGULAR));
            assets.push("NotoSans-Regular.ttf");
            fonts.push(json!({
                "family": "HeadlessTestSans",
                "path": "NotoSans-Regular.ttf"
            }));
        }

        let artifacts: serde_json::Map<String, Value> = raw_files
            .into_iter()
            .map(|(rel, bytes)| {
                fs::write(dir.join(rel), bytes).unwrap();
                (rel.to_owned(), json!(sha256_prefixed(bytes)))
            })
            .collect();

        let mut manifest = json!({
            "schemaVersion": 2,
            "id": "dev.zgui.headless-test",
            "hostApiVersion": 1,
            "entry": "app.mjs",
            "sourceMap": "app.mjs.map",
            "styles": styles,
            "assets": assets,
            "fonts": fonts,
            "styleSystem": style,
            "artifactDigests": artifacts,
            "capabilities": capabilities,
        });
        if let Some(win) = window {
            manifest["window"] = win;
        }
        manifest["buildId"] = json!(sha256_prefixed(&serde_json::to_vec(&manifest).unwrap()));
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        dir
    }

    fn headless_command(&self, bundle: &Path) -> Command {
        let mut cmd = Command::new(HOST);
        cmd.arg("--headless")
            .arg("--bundle")
            .arg(bundle)
            .current_dir(&self.0)
            .env("XDG_RUNTIME_DIR", &self.0)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("ZGUI_PLATFORM")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
        cmd
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "hex string must have even length");
    (0..hex.len())
        .step_by(2)
        .map(|idx| u8::from_str_radix(&hex[idx..idx + 2], 16).expect("valid hex byte"))
        .collect()
}

fn decode_png_rgba(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    assert!(
        bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "missing PNG signature"
    );
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("PNG buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode PNG frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let offset = ((y * width + x) * 4) as usize;
    [
        rgba[offset],
        rgba[offset + 1],
        rgba[offset + 2],
        rgba[offset + 3],
    ]
}

fn read_process_cpu_ticks(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("read /proc/<pid>/stat");
    let after_comm = stat
        .rsplit_once(") ")
        .map(|(_, rest)| rest)
        .expect("parse comm in /proc/<pid>/stat");
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // After `) `, field 0 is state, field 11 is utime (14th 1-based), field 12 is stime (15th 1-based).
    let utime: u64 = fields[11].parse().expect("parse utime");
    let stime: u64 = fields[12].parse().expect("parse stime");
    utime + stime
}

fn accept_with_child(
    listener: &UnixListener,
    child: &mut Child,
    timeout: Duration,
) -> std::os::unix::net::UnixStream {
    listener.set_nonblocking(true).expect("set nonblocking");
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream
                    .set_nonblocking(false)
                    .expect("set accepted stream blocking");
                return stream;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().expect("poll child") {
                    let mut stderr_text = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut stderr, &mut stderr_text);
                    }
                    panic!("zgui-host exited early ({status}) before connecting: {stderr_text}");
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("timed out waiting for zgui-host socket connection");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("accept failed: {err}"),
        }
    }
}

fn read_json_line(
    reader: &mut BufReader<std::os::unix::net::UnixStream>,
    child: &mut Child,
    label: &str,
) -> Value {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {
            let _ = child.wait();
            let mut stderr_text = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut stderr, &mut stderr_text);
            }
            panic!("socket EOF while reading {label}; host stderr: {stderr_text}");
        }
        Ok(_) => serde_json::from_str(line.trim()).unwrap_or_else(|err| {
            panic!("invalid JSON for {label} ({line:?}): {err}")
        }),
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let mut stderr_text = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut stderr, &mut stderr_text);
            }
            panic!("read_line error for {label}: {err}; host stderr:\n{stderr_text}");
        }
    }
}

fn wait_for_exit(mut child: Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("zgui-host did not exit within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn invalid_headless_and_scale_cli_flags_fail_cleanly() {
    for (args, expected) in [
        (&["--scale", "2"][..], "--scale requires --headless"),
        (
            &["--headless", "--scale", "0"][..],
            "--scale must be a positive finite number",
        ),
        (
            &["--headless", "--scale", "-1.5"][..],
            "--scale must be a positive finite number",
        ),
        (
            &["--headless", "--scale", "NaN"][..],
            "--scale must be a positive finite number",
        ),
        (
            &["--headless", "--scale", "inf"][..],
            "--scale must be a positive finite number",
        ),
        (
            &["--headless", "--layer-config", "/tmp/unused-layer.json"][..],
            "--headless cannot be combined with --layer-config",
        ),
    ] {
        let out = Command::new(HOST)
            .args(args)
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .expect("run zgui-host");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains(expected),
            "expected failure containing {expected:?} for {args:?}, got status={} stderr={stderr}",
            out.status
        );
    }
}

#[test]
fn headless_primary_window_parks_without_cpu_spin_and_services_capture_metrics_fonts_and_socket_wake() {
    let _gpu_guard = HEADLESS_GPU_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = TempWorkspace::new("primary");
    let sock_path = ws.0.join("ctl.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind ctl socket");

    let css = r#"
.root {
    display: flex;
    flex-direction: column;
    width: 320px;
    height: 240px;
    background-color: rgb(255, 255, 255);
    padding: 10px;
    gap: 8px;
}
.red-box {
    display: block;
    width: 40px;
    height: 30px;
    background-color: rgb(255, 0, 0);
}
.clip-card {
    display: flex;
    position: relative;
    width: 80px;
    height: 40px;
    padding: 4px;
    border-width: 2px;
    border-style: solid;
    border-color: rgb(0, 0, 0);
    overflow: hidden;
}
.clip-child {
    display: block;
    width: 100px;
    height: 90px;
    flex-shrink: 0;
}
.trunc-text {
    display: block;
    width: 48px;
    font-family: "HeadlessTestSans";
    font-size: 16px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}
.collapsed {
    display: flex;
    width: 60px;
    height: 0px;
}
.secure-wrap {
    display: flex;
    width: 120px;
    height: 28px;
}
.secure-field {
    display: block;
    width: 100px;
    height: 24px;
}
"#;

    let app_js = r#"
export const hostApiVersion = 1;

function toHex(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i += 1) {
        out += bytes[i].toString(16).padStart(2, "0");
    }
    return out;
}

export function mount(root) {
    const ui = globalThis.__zgui;
    const services = globalThis.__zguiServices;

    const container = ui.createElement("column");
    ui.setProperty(container, "class", "root");

    const redBox = ui.createElement("box");
    ui.setProperty(redBox, "class", "red-box");
    ui.setProperty(redBox, "testId", "red-target");

    const card = ui.createElement("box");
    ui.setProperty(card, "class", "clip-card");
    ui.setProperty(card, "testId", "clip-card");
    const cardChild = ui.createElement("box");
    ui.setProperty(cardChild, "class", "clip-child");
    ui.insertNode(card, cardChild, null);

    const truncText = ui.createElement("text");
    ui.setProperty(truncText, "class", "trunc-text");
    ui.insertNode(truncText, ui.createTextNode("Overflowing headline text for truncation check"), null);

    const collapsed = ui.createElement("box");
    ui.setProperty(collapsed, "class", "collapsed");

    const secureWrap = ui.createElement("box");
    ui.setProperty(secureWrap, "class", "secure-wrap");
    const secureField = ui.createElement("field");
    ui.setProperty(secureField, "class", "secure-field");
    ui.setProperty(secureField, "secure", true);
    ui.insertNode(secureWrap, secureField, null);

    const detached = ui.createElement("box");

    ui.insertNode(container, redBox, null);
    ui.insertNode(container, card, null);
    ui.insertNode(container, truncText, null);
    ui.insertNode(container, collapsed, null);
    ui.insertNode(container, secureWrap, null);
    ui.insertNode(root, container, null);

    const endpoint = services.getAuthorizedEndpoint("ctl");
    const sock = services.connectUnixSocket(endpoint, {
        framing: "line",
        onMessage(line) {
            if (line === "inspect") {
                (async () => {
                    const secureCodes = [];
                    for (const node of [secureField, secureWrap]) {
                        try {
                            services.captureNodePng(node);
                            secureCodes.push("ALLOW");
                        } catch (err) {
                            secureCodes.push(err && err.code ? err.code : String(err));
                        }
                    }

                    const cancelledReq = services.captureNodePng(redBox);
                    const cancelPromise = cancelledReq.promise.then(
                        () => "resolved",
                        err => (err && err.code ? err.code : String(err)),
                    );
                    cancelledReq.cancel();
                    const cancelCode = await cancelPromise;

                    const detachedCode = await services.captureNodePng(detached).promise.then(
                        () => "resolved",
                        err => (err && err.code ? err.code : String(err)),
                    );

                    const png2x = await services.captureNodePng(redBox).promise;
                    const png1x = await services.captureNodePng(redBox, { scale: 1 }).promise;
                    const rectAfterScaleOverride = ui.getWindowRect(redBox);

                    const fonts = await services.listFontFamilies().promise;
                    let sortedFonts = true;
                    for (let i = 1; i < fonts.length; i += 1) {
                        if (fonts[i - 1].family > fonts[i].family) {
                            sortedFonts = false;
                            break;
                        }
                    }
                    const headlessFont = fonts.find(entry => entry.family === "HeadlessTestSans") ?? null;

                    sock.send(JSON.stringify({
                        event: "report",
                        cardMetrics: ui.getLayoutMetrics(card),
                        truncMetrics: ui.getLayoutMetrics(truncText),
                        collapsedMetrics: ui.getLayoutMetrics(collapsed),
                        secureCodes,
                        cancelCode,
                        detachedCode,
                        png2xHex: toHex(png2x),
                        png1xHex: toHex(png1x),
                        rectAfterScaleOverride,
                        fontCount: fonts.length,
                        sortedFonts,
                        headlessFont,
                    }));
                })().catch(err => {
                    sock.send(JSON.stringify({
                        event: "error",
                        code: err && err.code ? err.code : null,
                        message: String(err && (err.stack || err.message || err)),
                    }));
                });
            } else if (line === "close") {
                ui.closeWindow(true);
            }
        },
    });

    globalThis.requestAnimationFrame(() => {
        sock.send(JSON.stringify({ event: "ready" }));
    });

    return () => {
        sock.close();
        ui.clearRoot(root);
    };
}
"#;

    let bundle = ws.write_bundle(
        "bundle",
        app_js,
        css,
        json!({
            "offscreenCapture": true,
            "namedSockets": ["ctl"]
        }),
        Some(json!({
            "title": "Headless Primary",
            "width": 320,
            "height": 240
        })),
        true,
    );

    let mut cmd = ws.headless_command(&bundle);
    cmd.args(["--scale", "2"])
        .arg("--bind-socket")
        .arg(format!("ctl={}", sock_path.display()))
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn headless zgui-host");
    let pid = child.id();

    let mut stream = accept_with_child(&listener, &mut child, Duration::from_secs(10));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().expect("clone unix stream"));

    let ready = read_json_line(&mut reader, &mut child, "primary ready");
    assert_eq!(ready["event"], "ready");

    // Wait until initial frame/shader compilation finishes (software Lavapipe on CI can exceed
    // 80ms after the RAF ready signal), then verify a full 350ms idle window stays parked.
    let settle_deadline = Instant::now() + Duration::from_secs(4);
    let mut prev_ticks = read_process_cpu_ticks(pid);
    loop {
        thread::sleep(Duration::from_millis(80));
        let now_ticks = read_process_cpu_ticks(pid);
        if now_ticks.saturating_sub(prev_ticks) <= 1 || Instant::now() >= settle_deadline {
            break;
        }
        prev_ticks = now_ticks;
    }
    let ticks_before = read_process_cpu_ticks(pid);
    thread::sleep(Duration::from_millis(350));
    let ticks_after = read_process_cpu_ticks(pid);
    let delta_ticks = ticks_after.saturating_sub(ticks_before);
    assert!(
        delta_ticks <= 5,
        "headless runtime busy-spun while idle: consumed {delta_ticks} CPU ticks across 350ms"
    );

    // Wake the parked headless loop via the bound Unix socket!
    stream.write_all(b"inspect\n").expect("send inspect command");
    stream.flush().unwrap();

    let report = read_json_line(&mut reader, &mut child, "primary report");
    assert_eq!(report["event"], "report", "unexpected primary reply: {report}");

    // 1. Verify getLayoutMetrics on clipped card, truncated text, and collapsed flex box.
    let card = &report["cardMetrics"];
    assert_eq!(card["kind"], "element");
    assert_eq!(card["testId"], "clip-card");
    assert_eq!(card["display"], "flex");
    assert_eq!(card["position"], "relative");
    assert_eq!(card["visible"], true);
    assert_eq!(card["borderBox"]["width"], 80.0);
    assert_eq!(card["borderBox"]["height"], 40.0);
    assert_eq!(card["contentBox"]["width"], 68.0);
    assert_eq!(card["contentBox"]["height"], 28.0);
    assert_eq!(card["contentSize"]["width"], 100.0);
    assert_eq!(card["contentSize"]["height"], 90.0);

    assert_eq!(report["truncMetrics"]["textTruncated"], true);
    assert_eq!(report["collapsedMetrics"]["borderBox"]["height"], 0.0);
    assert_eq!(report["collapsedMetrics"]["visible"], false);
    assert_eq!(report["collapsedMetrics"]["display"], "flex");

    // 2. Verify security gates, cancellation, and detached error code.
    assert_eq!(report["secureCodes"], json!(["E_CAPABILITY", "E_CAPABILITY"]));
    assert_eq!(report["cancelCode"], "Cancelled");
    assert_eq!(report["detachedCode"], "E_LAYOUT");

    // 3. Verify PNG dimensions and pixels at surface scale 2.0 (80x60) and explicit scale 1.0 (40x30).
    let png2x_bytes = decode_hex(report["png2xHex"].as_str().expect("png2xHex"));
    let (w2, h2, rgba2) = decode_png_rgba(&png2x_bytes);
    assert_eq!((w2, h2), (80, 60));
    assert_eq!(pixel_at(&rgba2, w2, 40, 30), [255, 0, 0, 255]);

    let png1x_bytes = decode_hex(report["png1xHex"].as_str().expect("png1xHex"));
    let (w1, h1, rgba1) = decode_png_rgba(&png1x_bytes);
    assert_eq!((w1, h1), (40, 30));
    assert_eq!(pixel_at(&rgba1, w1, 20, 15), [255, 0, 0, 255]);

    assert_eq!(report["rectAfterScaleOverride"]["width"], 40.0);
    assert_eq!(report["rectAfterScaleOverride"]["height"], 30.0);

    // 4. Verify listFontFamilies sorting and packaged font metadata.
    assert_eq!(report["sortedFonts"], true);
    assert!(report["fontCount"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(report["headlessFont"]["family"], "HeadlessTestSans");
    let faces = report["headlessFont"]["faces"]
        .as_array()
        .expect("headlessFont faces");
    assert!(faces.iter().any(|face| {
        face["weight"] == 400 && face["style"] == "normal" && face["stretch"] == 1.0
    }));

    // 5. Close primary window and verify clean process exit with status 0.
    stream.write_all(b"close\n").expect("send close command");
    stream.flush().unwrap();

    let stderr_handle = child.stderr.take().unwrap();
    let status = wait_for_exit(child, Duration::from_secs(5));
    let mut stderr_text = String::new();
    std::io::Read::read_to_string(&mut BufReader::new(stderr_handle), &mut stderr_text).unwrap();
    assert!(
        status.success(),
        "headless primary exited non-zero ({status}): {stderr_text}"
    );
}

#[test]
fn headless_pure_shell_captures_transparent_and_opaque_window_nodes_without_wayland() {
    let _gpu_guard = HEADLESS_GPU_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = TempWorkspace::new("shell");
    let sock_path = ws.0.join("shell-ctl.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind shell ctl socket");

    let css = r#"
.shell-root {
    display: flex;
    width: 120px;
    height: 90px;
    background-color: rgba(0, 0, 0, 0);
}
.clear-box {
    display: block;
    width: 40px;
    height: 30px;
    background-color: rgba(0, 0, 0, 0);
}
"#;

    let app_js = r#"
export const hostApiVersion = 1;

function toHex(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i += 1) {
        out += bytes[i].toString(16).padStart(2, "0");
    }
    return out;
}

export function mount() {
    const shell = globalThis.__zguiShell;
    const services = globalThis.__zguiServices;

    let clearBox = null;
    let winId = null;

    const endpoint = services.getAuthorizedEndpoint("ctl");
    const sock = services.connectUnixSocket(endpoint, {
        framing: "line",
        onMessage(line) {
            if (line === "capture") {
                (async () => {
                    const transparentPng = await services.captureNodePng(clearBox, { opaque: false }).promise;
                    const opaquePng = await services.captureNodePng(clearBox, { opaque: true }).promise;
                    shell.closeWindow(winId);
                    sock.send(JSON.stringify({
                        event: "captured",
                        transparentHex: toHex(transparentPng),
                        opaqueHex: toHex(opaquePng),
                    }));
                })().catch(err => {
                    sock.send(JSON.stringify({
                        event: "error",
                        code: err && err.code ? err.code : null,
                        message: String(err && (err.stack || err.message || err)),
                    }));
                });
            } else if (line === "ping-after-close") {
                sock.send(JSON.stringify({ event: "alive-without-windows" }));
            }
        },
    });

    winId = shell.openWindow(
        "float",
        {
            title: "Floating Shell Window",
            width: 120,
            height: 90,
            resizable: false,
            decorations: "none",
            transparent: true,
        },
        (root, bridge) => {
            const wrap = bridge.createElement("box");
            bridge.setProperty(wrap, "class", "shell-root");
            clearBox = bridge.createElement("box");
            bridge.setProperty(clearBox, "class", "clear-box");
            bridge.insertNode(wrap, clearBox, null);
            bridge.insertNode(root, wrap, null);
            globalThis.requestAnimationFrame(() => {
                sock.send(JSON.stringify({ event: "ready" }));
            });
            return () => bridge.clearRoot(root);
        },
        () => {},
    );

    return () => {
        sock.close();
    };
}
"#;

    let bundle = ws.write_bundle(
        "shell-bundle",
        app_js,
        css,
        json!({
            "shellSurfaces": true,
            "offscreenCapture": true,
            "namedSockets": ["ctl"]
        }),
        None,
        false,
    );

    let mut cmd = ws.headless_command(&bundle);
    cmd.arg("--pure-shell")
        .args(["--exit-after-ms", "1500"])
        .arg("--bind-socket")
        .arg(format!("ctl={}", sock_path.display()))
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn headless pure-shell zgui-host");

    let mut stream = accept_with_child(&listener, &mut child, Duration::from_secs(10));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().expect("clone shell stream"));

    let ready = read_json_line(&mut reader, &mut child, "shell ready");
    assert_eq!(ready["event"], "ready");

    stream.write_all(b"capture\n").unwrap();
    stream.flush().unwrap();

    let captured = read_json_line(&mut reader, &mut child, "shell captured");
    assert_eq!(captured["event"], "captured", "unexpected shell reply: {captured}");

    let (_, _, rgba_transparent) =
        decode_png_rgba(&decode_hex(captured["transparentHex"].as_str().unwrap()));
    assert_eq!(pixel_at(&rgba_transparent, 40, 20, 15), [0, 0, 0, 0]);

    let (_, _, rgba_opaque) = decode_png_rgba(&decode_hex(captured["opaqueHex"].as_str().unwrap()));
    assert_eq!(pixel_at(&rgba_opaque, 40, 20, 15), [255, 255, 255, 255]);

    // Even after closing all windows, --pure-shell stays alive until explicit exit / --exit-after-ms.
    stream.write_all(b"ping-after-close\n").unwrap();
    stream.flush().unwrap();
    let pong = read_json_line(&mut reader, &mut child, "shell pong");
    assert_eq!(pong["event"], "alive-without-windows");

    let stderr_handle = child.stderr.take().unwrap();
    let status = wait_for_exit(child, Duration::from_secs(5));
    let mut stderr_text = String::new();
    std::io::Read::read_to_string(&mut BufReader::new(stderr_handle), &mut stderr_text).unwrap();
    assert!(
        status.success(),
        "headless pure-shell exited non-zero ({status}): {stderr_text}"
    );
}

#[test]
fn headless_capture_node_png_rejects_overlapping_portal_and_backdrop_halo_secure_ink() {
    let _gpu_guard = HEADLESS_GPU_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = TempWorkspace::new("secure-ink");
    let sock_path = ws.0.join("ctl.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind unix listener");
    listener.set_nonblocking(true).expect("nonblocking");

    let css = r#"
:root { display: block; width: 100%; height: 100%; background: #ffffff; }
.stage { position: relative; width: 320px; height: 240px; }
.clean { position: absolute; left: 10px; top: 10px; width: 40px; height: 40px; background: #10b981; }
.under-sibling { position: absolute; left: 80px; top: 10px; width: 50px; height: 30px; background: #3b82f6; }
.sibling-secret { position: absolute; left: 90px; top: 15px; width: 40px; height: 20px; }
.under-portal { position: absolute; left: 160px; top: 10px; width: 50px; height: 30px; background: #f59e0b; }
.portal-secret { position: fixed; left: 165px; top: 15px; width: 40px; height: 20px; }
.halo-secret { position: absolute; left: 10px; top: 120px; width: 40px; height: 30px; }
.backdrop-neighbor { position: absolute; left: 54px; top: 120px; width: 40px; height: 30px; backdrop-filter: blur(20px); background: rgba(255, 255, 255, 0.25); }
"#;

    let app_js = r#"
export const hostApiVersion = 1;

export function mount(root) {
    const ui = globalThis.__zgui;
    const svc = globalThis.__zguiServices;

    const stage = ui.createElement("box");
    ui.setProperty(stage, "class", "stage");

    const clean = ui.createElement("box");
    ui.setProperty(clean, "class", "clean");
    ui.insertNode(stage, clean, null);

    const underSibling = ui.createElement("box");
    ui.setProperty(underSibling, "class", "under-sibling");
    ui.insertNode(stage, underSibling, null);

    const siblingSecret = ui.createElement("field");
    ui.setProperty(siblingSecret, "class", "sibling-secret");
    ui.setProperty(siblingSecret, "secure", true);
    ui.setProperty(siblingSecret, "value", "sib-secret");
    ui.insertNode(stage, siblingSecret, null);

    const underPortal = ui.createElement("box");
    ui.setProperty(underPortal, "class", "under-portal");
    ui.insertNode(stage, underPortal, null);

    const portal = ui.createPortal("popover");
    const portalSecret = ui.createElement("field");
    ui.setProperty(portalSecret, "class", "portal-secret");
    ui.setProperty(portalSecret, "secure", true);
    ui.setProperty(portalSecret, "value", "portal-secret");
    ui.insertNode(portal, portalSecret, null);
    ui.insertNode(stage, portal, null);

    const haloSecret = ui.createElement("field");
    ui.setProperty(haloSecret, "class", "halo-secret");
    ui.setProperty(haloSecret, "secure", true);
    ui.setProperty(haloSecret, "value", "halo-secret");
    ui.insertNode(stage, haloSecret, null);

    const backdropNeighbor = ui.createElement("box");
    ui.setProperty(backdropNeighbor, "class", "backdrop-neighbor");
    ui.insertNode(stage, backdropNeighbor, null);

    ui.insertNode(root, stage, null);

    const endpoint = svc.getAuthorizedEndpoint("ctl");
    const tryCapture = async (node) => {
        try {
            const bytes = await svc.captureNodePng(node).promise;
            return { ok: true, len: bytes.length };
        } catch (err) {
            return { ok: false, code: err && err.code ? err.code : String(err) };
        }
    };

    const sock = svc.connectUnixSocket(endpoint, {
        framing: "line",
        onMessage(line) {
            if (line.trim() !== "audit") return;
            Promise.all([
                tryCapture(clean),
                tryCapture(underSibling),
                tryCapture(underPortal),
                tryCapture(backdropNeighbor),
            ]).then(([cleanRes, siblingRes, portalRes, haloRes]) => {
                sock.send(JSON.stringify({
                    event: "audit",
                    cleanRes,
                    siblingRes,
                    portalRes,
                    haloRes,
                }));
                ui.closeWindow(true);
            });
        },
    });

    globalThis.requestAnimationFrame(() => {
        sock.send(JSON.stringify({ event: "ready" }));
    });

    return () => {
        sock.close();
        ui.clearRoot(root);
    };
}
"#;

    let bundle = ws.write_bundle(
        "bundle",
        app_js,
        css,
        json!({
            "offscreenCapture": true,
            "namedSockets": ["ctl"]
        }),
        Some(json!({
            "title": "Secure Ink Guard",
            "width": 320,
            "height": 240
        })),
        true,
    );

    let mut cmd = ws.headless_command(&bundle);
    cmd.args(["--exit-after-ms", "5000"])
        .arg("--bind-socket")
        .arg(format!("ctl={}", sock_path.display()))
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn headless secure-ink zgui-host");

    let mut stream = accept_with_child(&listener, &mut child, Duration::from_secs(10));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let ready = read_json_line(&mut reader, &mut child, "secure-ink ready");
    assert_eq!(ready["event"], "ready");

    stream.write_all(b"audit\n").unwrap();
    stream.flush().unwrap();

    let audit = read_json_line(&mut reader, &mut child, "secure-ink audit");
    assert_eq!(audit["event"], "audit", "unexpected reply: {audit}");
    assert_eq!(audit["cleanRes"]["ok"], true, "distant clean node should capture: {audit}");
    assert_eq!(audit["siblingRes"]["ok"], false, "overlapping sibling secure ink must fail: {audit}");
    assert_eq!(audit["siblingRes"]["code"], "E_CAPABILITY");
    assert_eq!(audit["portalRes"]["ok"], false, "overlay_root portal secure ink must fail: {audit}");
    assert_eq!(audit["portalRes"]["code"], "E_CAPABILITY");
    assert_eq!(audit["haloRes"]["ok"], false, "backdrop-filter halo intersecting secure ink must fail: {audit}");
    assert_eq!(audit["haloRes"]["code"], "E_CAPABILITY");

    let stderr_handle = child.stderr.take().unwrap();
    let status = wait_for_exit(child, Duration::from_secs(5));
    let mut stderr_text = String::new();
    std::io::Read::read_to_string(&mut BufReader::new(stderr_handle), &mut stderr_text).unwrap();
    assert!(
        status.success(),
        "headless secure-ink exited non-zero ({status}): {stderr_text}"
    );
}

#[test]
fn headless_multi_raf_callbacks_pace_to_refresh_without_busy_spin() {
    let _gpu_guard = HEADLESS_GPU_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = TempWorkspace::new("multi-raf");
    let sock_path = ws.0.join("ctl.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind ctl socket");

    let css = ".root { display: flex; width: 160px; height: 80px; background-color: rgb(24, 24, 24); }";
    let app_js = r#"
export const hostApiVersion = 1;
export function mount(root) {
    const ui = globalThis.__zgui;
    const svc = globalThis.__zguiServices;
    const box = ui.createElement("box");
    ui.setProperty(box, "class", "root");
    ui.insertNode(root, box, null);

    let countA = 0;
    let countB = 0;
    let sameStamps = true;
    let strictlyAdvancing = true;
    let lastA = -1;
    let lastB = -1;
    let idA = 0;
    let idB = 0;
    let stopped = false;

    let startMs = 0;
    let stopTimer = 0;
    let hardTimer = 0;
    let minWindowElapsed = false;
    const finish = () => {
        if (stopped) return;
        stopped = true;
        clearTimeout(stopTimer);
        clearTimeout(hardTimer);
        globalThis.cancelAnimationFrame(idA);
        globalThis.cancelAnimationFrame(idB);
        sock.send(JSON.stringify({
            event: "report",
            elapsedMs: Date.now() - startMs,
            countA,
            countB,
            sameStamps,
            strictlyAdvancing,
        }));
        ui.closeWindow(true);
    };

    const tickA = ts => {
        if (stopped) return;
        countA += 1;
        if (lastA >= 0 && !(ts > lastA)) strictlyAdvancing = false;
        lastA = ts;
        idA = globalThis.requestAnimationFrame(tickA);
    };
    const tickB = ts => {
        if (stopped) return;
        countB += 1;
        if (lastB >= 0 && !(ts > lastB)) strictlyAdvancing = false;
        if (ts !== lastA) sameStamps = false;
        lastB = ts;
        if (minWindowElapsed && countA >= 2 && countB >= 2) {
            finish();
            return;
        }
        idB = ui.requestAnimationFrame(tickB);
    };

    const endpoint = svc.getAuthorizedEndpoint("ctl");
    const sock = svc.connectUnixSocket(endpoint, {
        framing: "line",
        onMessage() {},
    });

    // Wait two warmup frames before arming the measurement window: Frame 0's rAF runs
    // before paint_and_draw (where Lavapipe lazily compiles pipelines), so Frame 1's rAF
    // is the first callback guaranteed to run after cold shader compilation settles.
    let warmup2Id = 0;
    const warmupId = globalThis.requestAnimationFrame(() => {
        if (stopped) return;
        warmup2Id = globalThis.requestAnimationFrame(() => {
            if (stopped) return;
            startMs = Date.now();
            idA = globalThis.requestAnimationFrame(tickA);
            idB = ui.requestAnimationFrame(tickB);
            stopTimer = setTimeout(() => {
                minWindowElapsed = true;
                if (countA >= 2 && countB >= 2) finish();
            }, 180);
            hardTimer = setTimeout(finish, 2000);
        });
    });

    return () => {
        stopped = true;
        globalThis.cancelAnimationFrame(warmupId);
        globalThis.cancelAnimationFrame(warmup2Id);
        clearTimeout(stopTimer);
        clearTimeout(hardTimer);
        globalThis.cancelAnimationFrame(idA);
        globalThis.cancelAnimationFrame(idB);
        sock.close();
        ui.clearRoot(root);
    };
}
"#;

    let bundle = ws.write_bundle(
        "bundle",
        app_js,
        css,
        json!({ "namedSockets": ["ctl"] }),
        Some(json!({
            "title": "Multi rAF Pace",
            "width": 160,
            "height": 80
        })),
        true,
    );

    let mut cmd = ws.headless_command(&bundle);
    cmd.args(["--exit-after-ms", "5000"])
        .arg("--bind-socket")
        .arg(format!("ctl={}", sock_path.display()))
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn headless multi-raf zgui-host");

    let stream = accept_with_child(&listener, &mut child, Duration::from_secs(10));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let report = read_json_line(&mut reader, &mut child, "multi-raf report");
    assert_eq!(report["event"], "report", "unexpected report: {report}");

    let count_a = report["countA"].as_u64().expect("countA");
    let count_b = report["countB"].as_u64().expect("countB");
    let elapsed_ms = report["elapsedMs"].as_u64().expect("elapsedMs").max(1);
    // Refresh-paced 60 Hz over ~180 ms yields ~10-12 ticks; allow generous headroom for CI jitter
    // while still failing decisively on a dt~0.1 ms busy-spin (which produces 200+ ticks).
    let max_expected = (elapsed_ms / 16).saturating_mul(2).max(20);
    assert!(
        count_a >= 2 && count_b >= 2,
        "expected rAF progress over {elapsed_ms}ms, got {report}"
    );
    assert!(
        count_a <= max_expected && count_b <= max_expected,
        "multi-rAF busy-spun over {elapsed_ms}ms (cap {max_expected}): {report}"
    );
    assert_eq!(report["sameStamps"], true, "siblings must share frame timestamps: {report}");
    assert_eq!(report["strictlyAdvancing"], true, "successive batches must advance in time: {report}");

    let stderr_handle = child.stderr.take().unwrap();
    let status = wait_for_exit(child, Duration::from_secs(5));
    let mut stderr_text = String::new();
    std::io::Read::read_to_string(&mut BufReader::new(stderr_handle), &mut stderr_text).unwrap();
    assert!(
        status.success(),
        "headless multi-raf exited non-zero ({status}): {stderr_text}"
    );
}
