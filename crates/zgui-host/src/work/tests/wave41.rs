use super::{DEADLINE, EMPTY_APP, Session, eval, work_assets};
use crate::{
    assets::{
        AssetSource,
        fixture::{FixtureDefinition, FixtureRuntime},
    },
    environment::Environment,
    package::Capabilities,
    runtime_capabilities::ResolvedCapabilities,
    test_package::{Fixture, channel_waker},
    work::WorkSession,
};
use js_runtime::{PendingException, v8};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    process::{Command, Stdio},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use zgui::platform::VirtualClock;

fn deliver_external(session: &mut Session) -> bool {
    let Some(event) = session.work.next_external() else {
        return false;
    };
    session
        .engine
        .with_context(|s| session.work.settle_external(s, event))
        .unwrap();
    session.jobs();
    true
}

fn receive_handoff(peer: &UnixStream) -> Vec<u8> {
    // Stable std has no ancillary receive API. The test peer borrows a duplicate
    // of the connected socket as stdin and inspects the received rights there.
    let socket = OwnedFd::from(peer.try_clone().unwrap());
    let output = Command::new("python3")
        .args([
            "-I",
            "-S",
            "-c",
            r#"
import array, fcntl, os, socket, stat, sys

with socket.socket(fileno=0) as peer:
    peer.settimeout(float(sys.argv[1]))
    rights = array.array('i')
    first, ancillary, flags, _ = peer.recvmsg(
        1, socket.CMSG_SPACE(2 * rights.itemsize), socket.MSG_CMSG_CLOEXEC
    )
    assert len(first) == 1 and not flags & socket.MSG_CTRUNC
    [(level, kind, data)] = ancillary
    assert (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
    rights.frombytes(data)
    file, directory = rights
    assert stat.S_ISDIR(os.fstat(directory).st_mode)
    os.close(directory)
    assert stat.S_ISREG(os.fstat(file).st_mode)
    assert fcntl.fcntl(file, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY
    with os.fdopen(file, 'rb') as payload:
        assert payload.read(8) == b'content'
    with peer.makefile('rb') as wire:
        sys.stdout.buffer.write(first + wire.read(16))
"#,
        ])
        .arg(DEADLINE.as_secs().to_string())
        .stdin(Stdio::from(socket))
        .output()
        .expect("descriptor handoff test requires python3");
    assert!(
        output.status.success(),
        "Unix socket peer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn live_socket_carries_read_only_fds_and_child_inputs_have_independent_offsets() {
    let temp = work_assets();
    let root = temp.dir().canonicalize().unwrap();
    let peer_path = root.join("peer.sock");
    let listener = UnixListener::bind(&peer_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write(root.join("payload"), b"content").unwrap();
    let caps: Capabilities = serde_json::from_value(json!({
        "unixSockets": [peer_path], "commands": ["/bin/sh"],
        "descriptorHandoff": { "unixSockets": [peer_path], "commands": ["/bin/sh"] },
        "systemFiles": { "read": true, "write": true, "directories": [{ "path": root, "mode": "readwrite" }] }
    })).unwrap();
    caps.validate().unwrap();
    let resolved = ResolvedCapabilities::live(&caps, &Default::default(), |_| None).unwrap();
    let mut session = Session::from_work(WorkSession {
        package: None,
        capabilities: Arc::new(caps),
        generation: 8,
        assets: AssetSource::Live(host_services::Executor::new(1, 8).unwrap()),
        fonts: zgui::app::Fonts::shipped_only(),
        offscreen_capture_supported: false,
        resolved,
        launch: Default::default(),
    });
    session.work.mounted();
    session.script(&format!(r#"
        const s = __zguiServices;
        const done = Object.create(null);
        const dir = s.openSystemDirectory({});
        const source = {{ dir, relativePath: 'payload' }};
        const socket = s.connectUnixSocket({}, {{ framing: 'length', onMessage() {{}} }});
        socket.sendDescriptorHandoff('{{"id":1}}', [{{ role: 'regular-input', source }}, {{ role: 'archive-destination', source: {{ dir }} }}]);
        s.spawnCommand('/bin/sh', ['-c', 'cat <&3; cat <&4'], {{ fds: [source, source] }}).promise.then(v => done.command = v);
        dir.close();
        'sent';
    "#, json!(root), json!(peer_path)));
    let deadline = Instant::now() + DEADLINE;
    let peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(e) => panic!("could not accept Unix socket: {e}"),
        }
    };
    assert_eq!(
        receive_handoff(&peer),
        b"\0\0\0\x0d\x03\x01\x02\x01\x02{\"id\":1}"
    );

    while session.script("'command' in done") == "false" {
        assert!(Instant::now() < deadline, "command did not settle");
        if !deliver_external(&mut session) {
            session
                .wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
    }
    let result: Value =
        serde_json::from_str(&session.script("JSON.stringify(done.command)")).unwrap();
    assert_eq!(
        (result["status"].as_i64(), result["stdout"].as_str()),
        (Some(0), Some("contentcontent"))
    );
    session.script("socket.close(); 'closed'");
}

#[test]
fn http_cancellation_uses_canonical_code_and_cleanup_handles_stay_idempotent_after_drop() {
    let caps: Capabilities = serde_json::from_value(json!({
        "clipboard": { "read": true },
        "files": { "allowBookmarks": true },
        "systemFiles": { "read": true, "write": true, "directories": [{ "path": "/data", "mode": "readwrite" }] },
        "sqlite": { "databases": ["app"] },
        "network": { "origins": ["https://api.example.com", "wss://api.example.com"] },
        "namedSockets": ["peer"],
        "commands": ["slow-cmd", "stream-cmd"],
        "controlChannel": true
    })).unwrap();
    caps.validate().unwrap();
    let package = Fixture::new(EMPTY_APP, "")
        .with_capabilities(caps)
        .package();
    let definition: FixtureDefinition = serde_json::from_value(json!({
        "schemaVersion": 1, "id": "canonical-cancel-and-post-drop",
        "runtimeEnvironment": { "namedSockets": { "peer": "/run/peer" } }, "events": [],
        "services": {
            "assets": { "provider": "mock-text-assets-v1", "latencyMs": 100, "initialState": { "assets": { "test.txt": {} } } },
            "systemFiles": { "files": { "/data/a": "alpha" }, "dirs": ["/data/sub"] },
            "network": {
                "http": [
                    { "method": "GET", "url": "https://api.example.com/head-cancel", "atMs": 500, "status": 200, "responseBody": "never" },
                    { "method": "GET", "url": "https://api.example.com/chunk-cancel", "atMs": 0, "status": 200, "chunks": [{ "atMs": 500, "text": "slow" }] },
                    { "method": "GET", "url": "https://api.example.com/drain-cancel", "atMs": 0, "status": 200, "chunks": [{ "atMs": 500, "text": "slow" }] },
                    { "method": "GET", "url": "https://api.example.com/post-drop", "atMs": 500, "status": 200, "responseBody": "never" }
                ],
                "sse": [{ "url": "https://api.example.com/sse", "atMs": 500, "status": 200, "events": [] }],
                "websockets": [{ "url": "wss://api.example.com/ws", "atMs": 500, "events": [] }]
            },
            "sockets": [{ "path": "/run/peer", "framing": "line", "send": [], "events": [] }],
            "control": {},
            "commands": [
                { "program": "slow-cmd", "args": [], "mode": "buffered", "events": [{ "kind": "output", "atMs": 500, "status": 0, "stdout": "", "stderr": "" }] },
                { "program": "stream-cmd", "args": [], "mode": "streaming", "events": [{ "kind": "exit", "atMs": 500, "status": 0 }] }
            ]
        }
    })).unwrap();
    let runtime = FixtureRuntime::new(
        definition,
        Environment::new(Arc::new(VirtualClock::new()), Some(0), 0),
    );
    let resolved = runtime
        .resolve_capabilities(&package.manifest.capabilities)
        .unwrap();
    let (waker, _wakes) = channel_waker();
    let mut engine = js_runtime::JsRuntime::new(js_runtime::RuntimeLimits::default()).unwrap();
    let work = crate::work::Work::new(
        WorkSession {
            capabilities: Arc::new(package.manifest.capabilities.clone()),
            package: Some(package),
            generation: 7,
            assets: AssetSource::Fixture(runtime.clone()),
            fonts: zgui::app::Fonts::shipped_only(),
            offscreen_capture_supported: false,
            resolved,
            launch: Default::default(),
        },
        zgui::view::HostHandle::from_rc(Rc::new(zgui::view::stub::StubHost::default())),
        zgui::platform::SurfaceId::new(7),
        waker,
    );
    engine.with_context(|s| work.install(s)).unwrap();
    work.mounted();

    engine.with_context(|s| eval(s, r#"{
        const s = __zguiServices; globalThis.codes = {};
        const h1 = s.httpRequest({ url: 'https://api.example.com/head-cancel', method: 'GET' });
        h1.headPromise.then(() => codes.head = 'resolved', e => codes.head = e.code); h1.cancel();
        globalThis.h2 = s.httpRequest({ url: 'https://api.example.com/chunk-cancel', method: 'GET' });
        globalThis.h3 = s.httpRequest({ url: 'https://api.example.com/drain-cancel', method: 'GET' });
    }"#).map(|_| ())).unwrap();
    runtime.release_due().unwrap();
    while work.has_phase_work(crate::work::WorkPhase::Network) {
        engine
            .with_context(|s| work.step_phase(crate::work::WorkPhase::Network, s))
            .unwrap();
    }
    assert!(engine.pump_jobs().diagnostics.is_empty());
    engine.with_context(|s| eval(s, r#"
        h2.readChunk().then(() => codes.chunk = 'resolved', e => codes.chunk = e.code); h2.cancel();
        h3.drainBody('text').then(() => codes.drain = 'resolved', e => codes.drain = e.code); h3.cancel();
    "#).map(|_| ())).unwrap();
    assert!(engine.pump_jobs().diagnostics.is_empty());
    let codes = engine.evaluate_script("JSON.stringify(codes)").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&codes).unwrap(),
        json!({ "head": "Cancelled", "chunk": "Cancelled", "drain": "Cancelled" })
    );

    // Admit handles across every service family, retire + drop Rc<Work>, then verify cleanup handles stay idempotent.
    engine.with_context(|s| eval(s, r#"{
        const s = __zguiServices;
        const asset = s.readTextAsset('test.txt');
        const img = s.registerImagePixels(new Uint8Array([1, 2, 3, 255]), 1, 1);
        const clip = s.readClipboardText();
        const fonts = s.listFontFamilies();
        const http = s.httpRequest({ url: 'https://api.example.com/post-drop', method: 'GET' });
        const sse = s.openEventStream({ url: 'https://api.example.com/sse' }, { onMessage() {} });
        const ws = s.connectWebSocket({ url: 'wss://api.example.com/ws' }, { onMessage() {} });
        const sock = s.connectUnixSocket(s.getAuthorizedEndpoint('peer'), { framing: 'line', onMessage() {} });
        const cmdBuf = s.spawnCommand('slow-cmd', []);
        const cmdStream = s.spawnCommand('stream-cmd', [], { stream: true });
        const unsubCtl = s.onControlMessage(() => 'ok');
        const db = s.openDatabase('app');
        const sql = db.query('SELECT 1');
        const filesReq = s.listBookmarks();
        const dir = s.openSystemDirectory('/data');
        const sysReq = s.readSystemFileText({ dir, relativePath: 'a' });
        globalThis.cleanups = [
            () => asset.cancel(), () => img.release(), () => clip.cancel(), () => fonts.cancel(),
            () => http.cancel(), () => sse.close(), () => ws.close(1000, 'bye'), () => sock.close(),
            () => cmdBuf.cancel(), () => cmdStream.cancel(), () => cmdStream.kill(), () => unsubCtl(),
            () => sql.cancel(), () => db.close(), () => filesReq.cancel(), () => sysReq.cancel(), () => dir.close(),
        ];
    }"#).map(|_| ())).unwrap();
    work.finish_stop();
    drop(work);

    let (invoked, has_exc) = engine.with_context(|s| {
        v8::tc_scope!(let tc, s);
        let count = eval(tc, "let ran = 0; for (let p = 0; p < 2; p++) for (const fn of cleanups) { fn(); ran++; } ran")?;
        let count = count.int32_value(tc).ok_or(PendingException)?;
        Ok((count, tc.has_caught()))
    }).unwrap();
    assert_eq!((invoked, has_exc), (34, false));
}
