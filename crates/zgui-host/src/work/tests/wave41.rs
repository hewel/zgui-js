use super::{DEADLINE, EMPTY_APP, Session, work_assets};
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
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::{UnixListener, UnixStream},
    },
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use zgui::platform::VirtualClock;

fn deliver_external(session: &mut Session) -> bool {
    let Some(event) = session.work.next_external() else { return false; };
    session.engine.with_context(|ctx| session.work.settle_external(&ctx, event)).unwrap();
    session.jobs();
    true
}

fn receive_two_descriptors(peer: &UnixStream, first: &mut u8) -> [File; 2] {
    // SAFETY: initialized aligned control buffer and byte outlive recvmsg; ancillary pointers are checked.
    unsafe {
        let mut control = [0_usize; 8];
        let mut data = libc::iovec { iov_base: std::ptr::from_mut(first).cast(), iov_len: 1 };
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control);
        assert_eq!(libc::recvmsg(peer.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC), 1);
        let header = libc::CMSG_FIRSTHDR(&message);
        assert!(!header.is_null());
        assert_eq!(((*header).cmsg_level, (*header).cmsg_type), (libc::SOL_SOCKET, libc::SCM_RIGHTS));
        assert_eq!((*header).cmsg_len, libc::CMSG_LEN(size_of::<[libc::c_int; 2]>() as u32) as usize);
        let [file, dir] = libc::CMSG_DATA(header).cast::<[libc::c_int; 2]>().read_unaligned();
        [File::from_raw_fd(file), File::from_raw_fd(dir)]
    }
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
        package: None, capabilities: Arc::new(caps), generation: 8,
        assets: AssetSource::Live(host_services::Executor::new(1, 8).unwrap()),
        fonts: zgui::app::Fonts::shipped_only(), offscreen_capture_supported: false,
        resolved, launch: Default::default(),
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
    let mut peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("could not accept Unix socket: {e}"),
        }
    };
    peer.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut wire = [0; 17];
    let [mut file, directory] = receive_two_descriptors(&peer, &mut wire[0]);
    peer.read_exact(&mut wire[1..]).unwrap();
    assert_eq!(&wire, b"\0\0\0\x0d\x03\x01\x02\x01\x02{\"id\":1}");
    assert!(directory.metadata().unwrap().is_dir());
    // SAFETY: file owns this open descriptor; F_GETFL takes no third argument.
    assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE, libc::O_RDONLY);
    let mut bytes = String::new();
    file.read_to_string(&mut bytes).unwrap();
    assert_eq!(bytes, "content");

    while session.script("'command' in done") == "false" {
        assert!(Instant::now() < deadline, "command did not settle");
        if !deliver_external(&mut session) {
            session.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        }
    }
    let result: Value = serde_json::from_str(&session.script("JSON.stringify(done.command)")).unwrap();
    assert_eq!((result["status"].as_i64(), result["stdout"].as_str()), (Some(0), Some("contentcontent")));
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
    let package = Fixture::new(EMPTY_APP, "").with_capabilities(caps).package();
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
    let runtime = FixtureRuntime::new(definition, Environment::new(Arc::new(VirtualClock::new()), Some(0), 0));
    let resolved = runtime.resolve_capabilities(&package.manifest.capabilities).unwrap();
    let (waker, _wakes) = channel_waker();
    let mut engine = js_runtime::JsRuntime::new(js_runtime::RuntimeLimits::default()).unwrap();
    let work = crate::work::Work::new(
        WorkSession {
            capabilities: Arc::new(package.manifest.capabilities.clone()),
            package: Some(package), generation: 7, assets: AssetSource::Fixture(runtime.clone()),
            fonts: zgui::app::Fonts::shipped_only(), offscreen_capture_supported: false,
            resolved, launch: Default::default(),
        },
        zgui::view::HostHandle::from_rc(Rc::new(zgui::view::stub::StubHost::default())),
        zgui::platform::SurfaceId::new(7),
        waker,
    );
    engine.with_context(|ctx| work.install(&ctx)).unwrap();
    work.mounted();

    engine.with_context(|ctx| ctx.eval::<(), _>(r#"{
        const s = __zguiServices; globalThis.codes = {};
        const h1 = s.httpRequest({ url: 'https://api.example.com/head-cancel', method: 'GET' });
        h1.headPromise.then(() => codes.head = 'resolved', e => codes.head = e.code); h1.cancel();
        globalThis.h2 = s.httpRequest({ url: 'https://api.example.com/chunk-cancel', method: 'GET' });
        globalThis.h3 = s.httpRequest({ url: 'https://api.example.com/drain-cancel', method: 'GET' });
    }"#)).unwrap();
    runtime.release_due().unwrap();
    while work.has_phase_work(crate::work::WorkPhase::Network) {
        engine.with_context(|ctx| work.step_phase(crate::work::WorkPhase::Network, &ctx)).unwrap();
    }
    let _ = engine.pump_jobs();
    engine.with_context(|ctx| ctx.eval::<(), _>(r#"
        h2.readChunk().then(() => codes.chunk = 'resolved', e => codes.chunk = e.code); h2.cancel();
        h3.drainBody('text').then(() => codes.drain = 'resolved', e => codes.drain = e.code); h3.cancel();
    "#)).unwrap();
    let _ = engine.pump_jobs();
    let codes: String = engine.with_context(|ctx| ctx.eval::<rquickjs::Coerced<String>, _>("JSON.stringify(codes)").map(|s| s.0)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&codes).unwrap(), json!({ "head": "Cancelled", "chunk": "Cancelled", "drain": "Cancelled" }));

    // Admit handles across every service family, retire + drop Rc<Work>, then verify cleanup handles stay idempotent.
    engine.with_context(|ctx| ctx.eval::<(), _>(r#"{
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
    }"#)).unwrap();
    work.finish_stop();
    drop(work);

    let (invoked, has_exc) = engine.with_context(|ctx| {
        let count: i32 = ctx.eval("let ran = 0; for (let p = 0; p < 2; p++) for (const fn of cleanups) { fn(); ran++; } ran")?;
        Ok((count, ctx.has_exception()))
    }).unwrap();
    assert_eq!((invoked, has_exc), (34, false));
}
