use super::{Assets, ChannelWaker, DEADLINE, Session};
use crate::{
    assets::{
        AssetSource,
        fixture::{FixtureDefinition, FixtureRuntime},
    },
    environment::Environment,
    package::Capabilities,
    runtime_capabilities::ResolvedCapabilities,
    work::WorkSession,
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use zgui::platform::{
    Clipboard, ClipboardData, ClipboardKind, DragAction, VirtualClock, WakeReason,
};
use zgui_platform_headless::MemoryClipboard;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
const PRELUDE: &str = r#"
    const s = __zguiServices;
    const done = Object.create(null);
    const track = (name, req, map = value => value) => {
        req.promise.then(value => done[name] = map(value), error => done[name] = { error: error.code });
        return req;
    };
    const rejected = operation => {
        try { operation(); return 'accepted'; }
        catch (error) { return error.code ?? error.name; }
    };
    'ready';
"#;

fn fixture_session(caps: Value, definition: Value) -> (Session, Rc<FixtureRuntime>) {
    let caps: Capabilities = serde_json::from_value(caps).unwrap();
    caps.validate().unwrap();
    let definition: FixtureDefinition = serde_json::from_value(definition).unwrap();
    let environment = Environment::new(Arc::new(VirtualClock::new()), Some(0), 0);
    let runtime = FixtureRuntime::new(definition, environment);
    let resolved = runtime.resolve_capabilities(&caps).unwrap();
    let mut session = Session::from_work(WorkSession {
        package: None,
        capabilities: Arc::new(caps),
        generation: 7,
        assets: AssetSource::Fixture(runtime.clone()),
        fonts: zgui::app::Fonts::shipped_only(),
        offscreen_capture_supported: false,
        resolved,
        launch: Default::default(),
    });
    session.work.mounted();
    session.script(PRELUDE);
    (session, runtime)
}

fn deliver_system(session: &mut Session) -> bool {
    let Some(event) = session.work.next_fs_event() else {
        return false;
    };
    session
        .engine
        .with_context(|ctx| session.work.settle_fs_event(&ctx, event))
        .unwrap();
    session.jobs();
    true
}

fn deliver_external(session: &mut Session) -> bool {
    let Some(event) = session.work.next_external() else {
        return false;
    };
    session
        .engine
        .with_context(|ctx| session.work.settle_external(&ctx, event))
        .unwrap();
    session.jobs();
    true
}

fn until_done(session: &mut Session, keys: &str) -> Value {
    let deadline = Instant::now() + DEADLINE;
    let pending = format!("[{keys}].some(key => !(key in done))");
    while session.script(&pending) == "true" {
        assert!(Instant::now() < deadline, "requests did not settle: {keys}");
        if !deliver_system(session) && !deliver_external(session) {
            session
                .wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
    }
    serde_json::from_str(&session.script("JSON.stringify(done)")).unwrap()
}

#[test]
fn system_file_bridge_reads_ranges_reserves_images_publishes_thumbnails_and_renames() {
    let (mut session, _) = fixture_session(
        json!({
            "systemFiles":{"read":true,"write":true,"thumbnails":true,"directories":[{"path":"/data","mode":"readwrite"}]}
        }),
        json!({
            "schemaVersion":1,"id":"system-io","services":{"systemFiles":{
                "files":{"/data/a":"héllo","/data/b":"other"},
                "filesBase64":{"/data/icon.png":PNG,"/data/invalid":"/w=="}
            }},"events":[]
        }),
    );
    assert_eq!(
        session.script(
            r#"
        const dir = s.openSystemDirectory('/data');
        const entry = relativePath => ({dir, relativePath});
        track('text', s.readSystemFileText(entry('a')));
        track('range', s.readSystemFileBytes(entry('a'), {offset: 1, maxBytes: 2}),
            bytes => bytes instanceof Uint8Array && Array.from(bytes));
        track('eof', s.readSystemFileBytes(entry('a'), {offset: 99}), bytes => bytes.length);
        track('limit', s.readSystemFileText(entry('a'), {maxBytes: 5}));
        track('utf8', s.readSystemFileText(entry('invalid')));
        const requests = Array.from({length:8}, () => s.registerSystemImage(entry('icon.png')));
        const denial = rejected(() => s.registerSystemImage(entry('icon.png')));
        for (const [i, request] of requests.entries()) track('cancel' + i, request).cancel();
        track('invalidImage', s.registerSystemImage(entry('invalid')));
        track('thumbnail', s.registerSystemImage(entry('icon.png')), image => {
            track('published', s.saveCachedThumbnail({...entry('a'), png: image}), () => {
                track('cached', s.loadCachedThumbnail(entry('a')), cached => {
                    const found = cached !== null;
                    cached?.release();
                    return found;
                });
                return true;
            });
            image.release();
            return true;
        });
        denial;
    "#
        ),
        "RangeError"
    );
    let result = until_done(
        &mut session,
        "'text','range','eof','limit','utf8','invalidImage','cached'",
    );
    assert_eq!(result["text"], "héllo");
    assert_eq!(result["range"], json!([195, 169]));
    assert_eq!(result["eof"], 0);
    assert_eq!(result["limit"]["error"], "TooLarge");
    assert_eq!(result["utf8"]["error"], "InvalidUtf8");
    assert_eq!(result["invalidImage"]["error"], "UnsupportedFormat");
    assert_eq!(result["cancel7"]["error"], "Cancelled");
    assert_eq!(result["cached"], true);
    assert_eq!(session.work.images.direct_total_bytes(), 0);
    session.script(
        r#"
        track('renamed', s.startFileJob({operation:'rename', directory: {dir}, items:[
            {sourceName:'a', destinationName:'b'}, {sourceName:'b', destinationName:'a'},
        ]}), report => {
            track('swapped', s.readSystemFileText(entry('b')));
            return report.items.map(item => item.outcome.status);
        });
        'queued';
    "#,
    );
    let result = until_done(&mut session, "'renamed','swapped'");
    assert_eq!(result["renamed"], json!(["completed", "completed"]));
    assert_eq!(result["swapped"], "héllo");
    session.script("dir.close(); 'closed'");
}

#[test]
fn directory_watches_deliver_terminal_batches_and_follow_disposer_and_handle_lifetimes() {
    let (mut session, runtime) = fixture_session(
        json!({
            "systemFiles":{"read":true,"directories":[{"path":"/data","mode":"read"}]}
        }),
        json!({"schemaVersion":1,"id":"watches","events":[],"services":{"systemFiles":{
            "dirs":["/data"]
        }}}),
    );
    session.script(
        r#"
        const dir = s.openSystemDirectory('/data');
        const batches = [];
        const fail = () => { throw Error('closed watch called'); };
        s.watchSystemDirectory(dir, undefined, batch => batches.push(batch));
        s.watchSystemDirectory(dir, {debounceMs:10}, fail)();
        const closed = s.openSystemDirectory('/data');
        s.watchSystemDirectory(closed, {}, fail);
        closed.close();
        'watching';
    "#,
    );
    runtime
        .emit(
            "system-files.watch",
            &json!({"directory":"/data","batch":{
                "events":[{"path":"a","kind":"create"}]
            }}),
        )
        .unwrap();
    assert!(deliver_system(&mut session));
    runtime
        .emit(
            "system-files.watch",
            &json!({"directory":"/data","batch":{"rescan":true}}),
        )
        .unwrap();
    assert!(deliver_system(&mut session));
    runtime
        .emit(
            "system-files.watch",
            &json!({"directory":"/data","batch":{"invalidated":true}}),
        )
        .unwrap();
    assert!(deliver_system(&mut session));
    runtime
        .emit(
            "system-files.watch",
            &json!({"directory":"/data","batch":{"rescan":true}}),
        )
        .unwrap();
    assert!(!deliver_system(&mut session));
    assert_eq!(
        serde_json::from_str::<Value>(&session.script("JSON.stringify(batches)")).unwrap(),
        json!([
            {"events":[{"path":"a","kind":"create"}],"rescan":false,"invalidated":false},
            {"events":[],"rescan":true,"invalidated":false},
            {"events":[],"rescan":false,"invalidated":true},
        ])
    );
    assert_eq!(
        session
            .work
            .fs
            .counts(&session.work.slots)
            .volume_watchers,
        0
    );
    session.script("dir.close(); 'closed'");
}

#[test]
fn activation_and_clipboard_redeem_scoped_handles_and_cut_preserves_the_link() {
    let definition = json!({"schemaVersion":1,"id":"selection","services":{"systemFiles":{
        "files":{"/covered/data":"secret","/outside/file":"external"},
        "symlinks":{"/covered/link":"/outside/file"}
    }},"activation":{"args":["--flag","data"],"paths":["/covered/data","/outside/file"]},"events":[
        {"atMs":0,"channel":"activation","value":{"args":[],"paths":["/outside"]}}
    ]});
    let (mut disabled, _) = fixture_session(json!({"clipboard":{"read":true}}), definition.clone());
    assert_eq!(
        disabled.script("s.getInitialActivation().systemEntries.length"),
        "0"
    );
    assert_eq!(
        disabled.script("rejected(() => s.readClipboardSystemEntries())"),
        "E_CAPABILITY"
    );
    let (mut session, runtime) = fixture_session(
        json!({"clipboard":{"read":true},"systemFiles":{
            "read":true,"write":true,"directories":[{"path":"/covered","mode":"readwrite"}]
        }}),
        definition,
    );
    session.script(
        r#"
        const dir = s.openSystemDirectory('/covered');
        const cold = s.getInitialActivation();
        const summarize = ({dir, relativePath}) => [dir.mode, relativePath];
        let activation;
        const stop = s.onActivation(info => activation = info);
        'listening';
    "#,
    );
    runtime.release_due().unwrap();
    let activation = session.work.next_invocation().unwrap();
    session
        .engine
        .with_context(|ctx| session.work.deliver_invocation(&ctx, &activation.info))
        .unwrap();
    assert_eq!(session.script("JSON.stringify([cold.systemEntries.map(summarize), activation.systemEntries.map(summarize)])"),
        r#"[[["readwrite","data"],["read","file"]],[["read",""]]]"#);
    let clipboard = MemoryClipboard::default();
    session.script(
        r#"
        track('write', s.writeClipboardSystemEntries([{dir, relativePath:'link'}], {action:'cut'}));
        'queued';
    "#,
    );
    assert!(session.work.drain_clipboard(&clipboard));
    assert_eq!(
        clipboard.snapshot(ClipboardKind::Standard),
        Some(ClipboardData::FileSelection {
            paths: vec![PathBuf::from("/covered/link")],
            cut: true,
        })
    );
    clipboard
        .write(
            ClipboardKind::Standard,
            ClipboardData::FileSelection {
                paths: vec![PathBuf::from("/outside/file")],
                cut: true,
            },
            Default::default(),
        )
        .unwrap();
    let (sender, reads) = std::sync::mpsc::channel();
    clipboard.attach_waker(Arc::new(ChannelWaker(sender)));
    session.script(
        r#"
        track('pasted', s.readClipboardSystemEntries(), selection => {
            const [entry] = selection.entries;
            const cut = rejected(() => s.writeClipboardSystemEntries([entry], {action:'cut'}));
            entry.dir.close();
            return [selection.action, ...summarize(entry), cut];
        });
        'queued';
    "#,
    );
    session.work.drain_clipboard(&clipboard);
    let WakeReason::ClipboardRead { serial, result } = reads.recv_timeout(DEADLINE).unwrap() else {
        panic!("expected clipboard response")
    };
    session.work.finish_clipboard_read(serial, result);
    while let Some(event) = session.work.next_clipboard_completion() {
        session
            .engine
            .with_context(|ctx| session.work.settle_clipboard(&ctx, event))
            .unwrap();
    }
    session.jobs();
    assert_eq!(
        session.script("JSON.stringify(done.pasted)"),
        r#"["cut","read","file","E_CAPABILITY"]"#
    );
    session.script("stop(); for (const entry of [...cold.systemEntries, ...activation.systemEntries]) entry.dir.close(); dir.close(); 'closed'");
    assert_eq!(
        session
            .work
            .fs
            .counts(&session.work.slots)
            .system_handles,
        0
    );
}

#[test]
fn fixture_handoff_matches_wire_order_and_rechecks_closed_or_unreadable_sources() {
    let (mut session, runtime) = fixture_session(
        json!({
            "namedSockets":["peer"],"commands":["read-inputs","denied"],
            "descriptorHandoff":{"namedSockets":["peer"],"commands":["read-inputs"]},
            "systemFiles":{"read":true,"write":true,"directories":[{"path":"/data","mode":"readwrite"}]}
        }),
        json!({"schemaVersion":1,"id":"handoff","runtimeEnvironment":{"namedSockets":{"peer":"/run/peer"}},"events":[],"services":{
            "systemFiles":{"files":{"/data/input":"first","/data/private":"hidden"},"dirs":["/data/dest"],
                "metadata":{"/data/private":{"mode":0}}},
            "files":{"files":{"/workspace/dropped":"second"}},
            "sockets":[{"path":"/run/peer","framing":"length","send":["begin",{
                "headerJson":"{}","descriptors":[{"role":"regular-input","logicalPath":"/data/input"},
                    {"role":"archive-destination","logicalPath":"/data/dest"}]
            },"end"],"events":[]}],
            "commands":[{"program":"read-inputs","args":[],"fds":["/workspace/dropped","/data/input"],"mode":"buffered",
                "events":[{"kind":"output","atMs":0,"status":0,"stdout":"ok","stderr":""}]}]
        }}),
    );
    session
        .engine
        .with_context(|ctx| {
            let dropped = session
                .work
                .mint_dropped_handles(
                    &ctx,
                    &[PathBuf::from("/workspace/dropped")],
                    DragAction::Copy,
                )?
                .unwrap();
            ctx.globals()
                .set("dropped", dropped.files.get::<rquickjs::Value>(0)?)
        })
        .unwrap();
    assert_eq!(session.script(r#"
        const dir = s.openSystemDirectory('/data');
        const input = relativePath => ({dir, relativePath});
        const socket = s.connectUnixSocket(s.getAuthorizedEndpoint('peer'), {framing:'length', onMessage() {}});
        const send = (...descriptors) => socket.sendDescriptorHandoff('{}', descriptors);
        const file = source => ({role:'regular-input', source});
        const other = s.openSystemDirectory('/data');
        const errors = [
            rejected(() => send(file({dir: {...dir}, relativePath:'input'}))),
            rejected(() => send(file(input('private')))),
            rejected(() => send(file({dir:other, relativePath:'input'}), {get role() {other.close(); return 'regular-input'}, source: input('input')})),
            rejected(() => s.spawnCommand('denied', [], {fds:[dropped]})),
        ];
        socket.send('begin');
        send(file(input('input')), {role:'archive-destination', source:input('dest')});
        socket.send('end');
        track('command', s.spawnCommand('read-inputs', [], {fds:[dropped,input('input')]}), output => output.stdout);
        socket.close(); dropped.close(); dir.close();
        errors.join(',');
    "#), "TypeError,PermissionDenied,InvalidState,E_CAPABILITY");
    runtime.release_due().unwrap();
    assert_eq!(until_done(&mut session, "'command'")["command"], "ok");
    runtime
        .assert_calls("sockets", "sendDescriptorHandoff", 1, None)
        .unwrap();
    runtime.finalize().unwrap();
}

#[test]
fn raw_socket_image_handles_keep_native_bytes_and_release_their_separate_lease() {
    use host_services::unix_socket::{Event, RawSocketImage};
    use zgui::runtime::image_policy::BlobEntry;

    let temp = Assets::new();
    let path = temp.0.canonicalize().unwrap().join("raster.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let caps = Capabilities {
        unix_sockets: vec![path.to_str().unwrap().into()],
        ..Default::default()
    };
    let resolved = ResolvedCapabilities::live(&caps, &Default::default(), |_| None).unwrap();
    let mut session = Session::from_work(WorkSession {
        package: None,
        capabilities: Arc::new(caps),
        generation: 9,
        assets: AssetSource::Live(host_services::Executor::new(1, 8).unwrap()),
        fonts: zgui::app::Fonts::shipped_only(),
        offscreen_capture_supported: false,
        resolved,
        launch: Default::default(),
    });
    session.work.mounted();
    assert_eq!(session.script(&format!(r#"
        const path = {};
        const services = __zguiServices;
        const images = [];
        let closeCode;
        let invalidCode;
        try {{
            services.connectUnixSocket(path, {{ framing: 'line', acceptRawImages: true, onMessage() {{}} }});
        }} catch (err) {{ invalidCode = err.code; }}
        const socket = services.connectUnixSocket(path, {{
            framing: 'length', acceptRawImages: true,
            onMessage() {{}}, onRawImage(delivery) {{ images.push(delivery); }},
            onClose(error) {{ closeCode = error?.code; }},
        }});
        invalidCode;
    "#, json!(path))), "InvalidArgument");
    let deadline = Instant::now() + DEADLINE;
    let mut peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::yield_now();
            }
            Err(error) => panic!("cannot accept raster client: {error}"),
        }
    };
    // Obtain the real socket registration. Inject validated worker events at the Work
    // boundary to exercise a full 256 MiB lease using one native allocation.
    peer.write_all(b"\0\0\0\x01\0").unwrap();
    let id = loop {
        if let Some(event) = session.work.next_external() {
            let crate::work::external::Event::Socket(id, Event::Message(_)) = event else {
                panic!("expected a text event on the live socket");
            };
            break id;
        }
        session
            .wakes
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
    };
    let pixels: Arc<[u8]> = Arc::from(vec![0; 4096 * 4096 * 4]);
    let receive = |session: &mut Session, ticket: &str| {
        let image = RawSocketImage {
            ticket: ticket.into(),
            raster_key: "artboard".into(),
            width: 4096,
            height: 4096,
            premultiplied: true,
            pixels: Arc::clone(&pixels),
        };
        session
            .engine
            .with_context(|ctx| {
                session.work.settle_external(
                    &ctx,
                    crate::work::external::Event::Socket(id, Event::RawImage(image)),
                )
            })
            .unwrap();
    };
    for ticket in ["first", "second", "third", "fourth"] {
        receive(&mut session, ticket);
    }
    assert_eq!(session.script("JSON.stringify(images.map(({ticket,rasterKey,width,height}) => [ticket,rasterKey,width,height])[0])"),
        r#"["first","artboard",4096,4096]"#);
    let src = session.script("images[0].handle.src");
    let Some(BlobEntry::RawRgba(blob)) = session.work.image_blobs().lookup_entry(&src) else {
        panic!("the JS handle must point to a native raw image");
    };
    assert!(blob.premultiplied && Arc::ptr_eq(&blob.pixels, &pixels));
    assert_eq!(session.work.image_blobs().len(), 4);
    session.script("images[0].handle.release(); images[0].handle.release(); 'released'");
    assert!(session.work.image_blobs().lookup_entry(&src).is_none());
    receive(&mut session, "replacement");
    receive(&mut session, "over-budget");
    assert_eq!(
        session.script("[closeCode, ...images.map(({ticket}) => ticket)].join(',')"),
        "TooLarge,first,second,third,fourth,replacement"
    );
    assert_eq!(
        session.work.image_blobs().len(),
        4,
        "rejected pixels must not become a handle"
    );
    session.script("for (const {handle} of images) handle.release(); 'done'");
    assert!(session.work.image_blobs().is_empty());
}

#[test]
fn live_socket_carries_read_only_fds_and_child_inputs_have_independent_offsets() {
    let temp = Assets::new();
    let root = temp.0.canonicalize().unwrap();
    let peer_path = root.join("peer.sock");
    let listener = UnixListener::bind(&peer_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write(root.join("payload"), b"content").unwrap();
    let caps: Capabilities = serde_json::from_value(json!({
        "unixSockets":[peer_path],"commands":["/bin/sh"],
        "descriptorHandoff":{"unixSockets":[peer_path],"commands":["/bin/sh"]},
        "systemFiles":{"read":true,"write":true,"directories":[{"path":root,"mode":"readwrite"}]}
    }))
    .unwrap();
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
    session.script(PRELUDE);
    session.script(&format!(r#"
        const dir = s.openSystemDirectory({});
        const source = {{dir, relativePath:'payload'}};
        const socket = s.connectUnixSocket({}, {{framing:'length', onMessage() {{}}}});
        socket.sendDescriptorHandoff('{{"id":1}}', [{{role:'regular-input',source}},{{role:'archive-destination',source:{{dir}}}}]);
        track('command', s.spawnCommand('/bin/sh', ['-c','cat <&3; cat <&4'], {{fds:[source,source]}}));
        dir.close();
        'sent';
    "#, json!(root), json!(peer_path)));
    let deadline = Instant::now() + DEADLINE;
    let mut peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("could not accept Unix socket: {error}"),
        }
    };
    peer.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut wire = [0; 17];
    let [mut file, directory] = receive_two_descriptors(&peer, &mut wire[0]);
    peer.read_exact(&mut wire[1..]).unwrap();
    assert_eq!(&wire, b"\0\0\0\x0d\x03\x01\x02\x01\x02{\"id\":1}");
    assert!(directory.metadata().unwrap().is_dir());
    // SAFETY: file owns this open descriptor; F_GETFL takes no third argument.
    assert_eq!(
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE,
        libc::O_RDONLY
    );
    let mut bytes = String::new();
    file.read_to_string(&mut bytes).unwrap();
    assert_eq!(bytes, "content");
    let result = until_done(&mut session, "'command'");
    assert_eq!(result["command"]["status"], 0);
    assert_eq!(result["command"]["stdout"], "contentcontent");
    session.script("socket.close(); 'closed'");
}

fn receive_two_descriptors(peer: &UnixStream, first: &mut u8) -> [File; 2] {
    // SAFETY: the initialized aligned control buffer and byte outlive recvmsg; all ancillary
    // pointers are checked before adopting the two received descriptors as owned Files.
    unsafe {
        let mut control = [0_usize; 8];
        let mut data = libc::iovec {
            iov_base: std::ptr::from_mut(first).cast(),
            iov_len: 1,
        };
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control);
        assert_eq!(
            libc::recvmsg(peer.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC),
            1
        );
        let header = libc::CMSG_FIRSTHDR(&message);
        assert!(!header.is_null());
        assert_eq!(
            ((*header).cmsg_level, (*header).cmsg_type),
            (libc::SOL_SOCKET, libc::SCM_RIGHTS)
        );
        assert_eq!(
            (*header).cmsg_len,
            libc::CMSG_LEN(size_of::<[libc::c_int; 2]>() as u32) as usize
        );
        let [file, dir] = libc::CMSG_DATA(header)
            .cast::<[libc::c_int; 2]>()
            .read_unaligned();
        [File::from_raw_fd(file), File::from_raw_fd(dir)]
    }
}

#[test]
fn http_cancellation_uses_canonical_code_and_all_cleanup_handles_stay_idempotent_after_drop() {
    let package = crate::test_package::Fixture::new(
        "export const hostApiVersion = 1; export function mount() { return () => {}; }",
        "",
    )
    .with_capabilities({
        let caps: Capabilities = serde_json::from_value(json!({
            "clipboard": { "read": true },
            "files": { "allowBookmarks": true },
            "systemFiles": {
                "read": true,
                "write": true,
                "directories": [{ "path": "/data", "mode": "readwrite" }]
            },
            "sqlite": { "databases": ["app"] },
            "network": { "origins": ["https://api.example.com", "wss://api.example.com"] },
            "namedSockets": ["peer"],
            "commands": ["slow-cmd", "stream-cmd"],
            "controlChannel": true
        }))
        .unwrap();
        caps.validate().unwrap();
        caps
    })
    .package();
    let definition: FixtureDefinition = serde_json::from_value(json!({
        "schemaVersion": 1,
        "id": "canonical-cancel-and-post-drop",
        "runtimeEnvironment": { "namedSockets": { "peer": "/run/peer" } },
        "events": [],
        "services": {
            "assets": {
                "provider": "mock-text-assets-v1",
                "latencyMs": 100,
                "initialState": { "assets": { "test.txt": {} } }
            },
            "systemFiles": { "files": { "/data/a": "alpha" }, "dirs": ["/data/sub"] },
            "network": {
                "http": [
                    {
                        "method": "GET",
                        "url": "https://api.example.com/head-cancel",
                        "atMs": 500,
                        "status": 200,
                        "responseBody": "never"
                    },
                    {
                        "method": "GET",
                        "url": "https://api.example.com/chunk-cancel",
                        "atMs": 0,
                        "status": 200,
                        "chunks": [{ "atMs": 500, "text": "slow" }]
                    },
                    {
                        "method": "GET",
                        "url": "https://api.example.com/drain-cancel",
                        "atMs": 0,
                        "status": 200,
                        "chunks": [{ "atMs": 500, "text": "slow" }]
                    },
                    {
                        "method": "GET",
                        "url": "https://api.example.com/post-drop",
                        "atMs": 500,
                        "status": 200,
                        "responseBody": "never"
                    }
                ],
                "sse": [{
                    "url": "https://api.example.com/sse",
                    "atMs": 500,
                    "status": 200,
                    "events": []
                }],
                "websockets": [{
                    "url": "wss://api.example.com/ws",
                    "atMs": 500,
                    "events": []
                }]
            },
            "sockets": [{
                "path": "/run/peer",
                "framing": "line",
                "send": [],
                "events": []
            }],
            "control": {},
            "commands": [
                {
                    "program": "slow-cmd",
                    "args": [],
                    "mode": "buffered",
                    "events": [{ "kind": "output", "atMs": 500, "status": 0, "stdout": "", "stderr": "" }]
                },
                {
                    "program": "stream-cmd",
                    "args": [],
                    "mode": "streaming",
                    "events": [{ "kind": "exit", "atMs": 500, "status": 0 }]
                }
            ]
        }
    }))
    .unwrap();
    let environment = Environment::new(Arc::new(VirtualClock::new()), Some(0), 0);
    let runtime = FixtureRuntime::new(definition, environment);
    let resolved = runtime
        .resolve_capabilities(&package.manifest.capabilities)
        .unwrap();
    let host = Rc::new(zgui::view::stub::StubHost::default());
    let (sender, _wakes) = std::sync::mpsc::channel();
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
        zgui::view::HostHandle::from_rc(host),
        zgui::platform::SurfaceId::new(7),
        Arc::new(ChannelWaker(sender)),
    );
    engine.with_context(|ctx| work.install(&ctx)).unwrap();
    work.mounted();

    engine
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                {
                    const s = __zguiServices;
                    globalThis.codes = {};
                    const h1 = s.httpRequest({ url: 'https://api.example.com/head-cancel', method: 'GET' });
                    h1.headPromise.then(() => { codes.head = 'resolved'; }, e => { codes.head = e.code; });
                    h1.cancel();

                    globalThis.h2 = s.httpRequest({ url: 'https://api.example.com/chunk-cancel', method: 'GET' });
                    globalThis.h3 = s.httpRequest({ url: 'https://api.example.com/drain-cancel', method: 'GET' });
                }
                "#,
            )
        })
        .unwrap();
    runtime.release_due().unwrap();
    while work.has_phase_work(crate::work::WorkPhase::Network) {
        engine
            .with_context(|ctx| work.step_phase(crate::work::WorkPhase::Network, &ctx))
            .unwrap();
    }
    let _ = engine.pump_jobs();

    engine
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                h2.readChunk().then(() => { codes.chunk = 'resolved'; }, e => { codes.chunk = e.code; });
                h2.cancel();
                h3.drainBody('text').then(() => { codes.drain = 'resolved'; }, e => { codes.drain = e.code; });
                h3.cancel();
                "#,
            )
        })
        .unwrap();
    let _ = engine.pump_jobs();
    let codes: String = engine
        .with_context(|ctx| {
            ctx.eval::<rquickjs::Coerced<String>, _>("JSON.stringify(codes)")
                .map(|s| s.0)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&codes).unwrap(),
        json!({ "head": "Cancelled", "chunk": "Cancelled", "drain": "Cancelled" })
    );

    // Admit handles across every service family, then retire and drop Rc<Work> completely.
    engine
        .with_context(|ctx| {
            ctx.eval::<(), _>(
                r#"
                {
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
                        () => asset.cancel(),
                        () => img.release(),
                        () => clip.cancel(),
                        () => fonts.cancel(),
                        () => http.cancel(),
                        () => sse.close(),
                        () => ws.close(1000, 'bye'),
                        () => sock.close(),
                        () => cmdBuf.cancel(),
                        () => cmdStream.cancel(),
                        () => cmdStream.kill(),
                        () => unsubCtl(),
                        () => sql.cancel(),
                        () => db.close(),
                        () => filesReq.cancel(),
                        () => sysReq.cancel(),
                        () => dir.close(),
                    ];
                }
                "#,
            )
        })
        .unwrap();

    work.finish_stop();
    drop(work);

    let (invoked, has_exc) = engine
        .with_context(|ctx| {
            let count: i32 = ctx.eval(
                r#"
                let ran = 0;
                for (let pass = 0; pass < 2; pass++) {
                    for (const fn of globalThis.cleanups) {
                        fn();
                        ran++;
                    }
                }
                ran
                "#,
            )?;
            Ok((count, ctx.has_exception()))
        })
        .unwrap();
    assert_eq!(invoked, 34);
    assert!(
        !has_exc,
        "post-drop cleanup left a dangling JS exception on Ctx"
    );
}

#[test]
fn phase_stepping_rotates_fairly_within_fast_completions_and_host_io() {
    let package = crate::test_package::Fixture::new(
        "export const hostApiVersion = 1; export function mount() { return () => {}; }",
        "",
    )
    .with_capabilities({
        let caps: Capabilities = serde_json::from_value(json!({
            "clipboard": { "read": true },
            "files": { "allowBookmarks": true },
            "sqlite": { "databases": ["app"] },
            "namedSockets": ["peer"]
        }))
        .unwrap();
        caps.validate().unwrap();
        caps
    })
    .package();
    let socket_events: Vec<Value> = (0..32)
        .map(|i| json!({ "kind": "message", "atMs": 0, "text": format!("m{i}") }))
        .collect();
    let definition: FixtureDefinition = serde_json::from_value(json!({
        "schemaVersion": 1,
        "id": "intra-phase-fairness",
        "runtimeEnvironment": { "namedSockets": { "peer": "/run/peer" } },
        "events": [],
        "services": {
            "assets": {
                "provider": "mock-text-assets-v1",
                "latencyMs": 0,
                "initialState": { "assets": { "test.txt": {} } }
            },
            "sockets": [{
                "path": "/run/peer",
                "framing": "line",
                "send": [],
                "events": socket_events
            }]
        }
    }))
    .unwrap();
    let environment = Environment::new(Arc::new(VirtualClock::new()), Some(0), 0);
    let runtime = FixtureRuntime::new(definition, environment);
    let resolved = runtime
        .resolve_capabilities(&package.manifest.capabilities)
        .unwrap();
    let mut session = Session::from_work(WorkSession {
        package: Some(package),
        capabilities: Arc::new(
            serde_json::from_value::<Capabilities>(json!({
                "clipboard": { "read": true },
                "files": { "allowBookmarks": true },
                "sqlite": { "databases": ["app"] },
                "namedSockets": ["peer"]
            }))
            .unwrap(),
        ),
        generation: 7,
        assets: AssetSource::Fixture(runtime.clone()),
        fonts: zgui::app::Fonts::shipped_only(),
        offscreen_capture_supported: false,
        resolved,
        launch: Default::default(),
    });
    session.work.mounted();
    session.script(PRELUDE);

    let clipboard = MemoryClipboard::default();
    let (clip_tx, clip_rx) = std::sync::mpsc::channel();
    clipboard.attach_waker(Arc::new(ChannelWaker(clip_tx)));
    clipboard
        .write(
            ClipboardKind::Standard,
            ClipboardData::Text("clip-ok".into()),
            Default::default(),
        )
        .unwrap();
    session.script(
        r#"
        done.assets = 0;
        for (let i = 0; i < 32; i++) {
            s.readTextAsset('test.txt').promise.then(() => { done.assets++; });
        }
        track('clip', s.readClipboardText());
        track('fonts', s.listFontFamilies(), list => Array.isArray(list));
        'queued-fast';
        "#,
    );
    session.work.drain_clipboard(&clipboard);
    let WakeReason::ClipboardRead { serial, result } = clip_rx.recv_timeout(DEADLINE).unwrap()
    else {
        panic!("expected clipboard read completion")
    };
    session.work.finish_clipboard_read(serial, result);
    runtime.release_due().unwrap();

    // Only 4 steps of FastCompletions must interleave assets, clipboard, and fonts rather than
    // draining all 32 asset completions first.
    for _ in 0..4 {
        session
            .engine
            .with_context(|ctx| {
                session
                    .work
                    .step_phase(crate::work::WorkPhase::FastCompletions, &ctx)
            })
            .unwrap();
    }
    session.jobs();
    let fast_snapshot: Value =
        serde_json::from_str(&session.script("JSON.stringify(done)")).unwrap();
    assert_eq!(fast_snapshot["clip"], "clip-ok");
    assert_eq!(fast_snapshot["fonts"], true);
    assert!(
        fast_snapshot["assets"].as_u64().unwrap() <= 2,
        "expected asset flood not to monopolize FastCompletions: {fast_snapshot}"
    );

    // Drain remaining fast completions before testing HostIo fairness.
    while session
        .work
        .has_phase_work(crate::work::WorkPhase::FastCompletions)
    {
        session
            .engine
            .with_context(|ctx| {
                session
                    .work
                    .step_phase(crate::work::WorkPhase::FastCompletions, &ctx)
            })
            .unwrap();
    }
    session.jobs();

    session.script(
        r#"
        done.sock = 0;
        globalThis.sock = s.connectUnixSocket(s.getAuthorizedEndpoint('peer'), {
            framing: 'line',
            onMessage() { done.sock++; },
        });
        globalThis.db = s.openDatabase('app');
        track('sql', db.query('SELECT 42 AS answer'), rows => rows[0].answer);
        track('bookmarks', s.listBookmarks(), list => list.length);
        'queued-io';
        "#,
    );
    runtime.release_due().unwrap();
    let wait_end = Instant::now() + DEADLINE;
    while !session.work.sqlite.has_events() {
        assert!(
            Instant::now() < wait_end,
            "timed out waiting for SQLite worker completion"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    // 4 steps of HostIo must interleave external socket flood, sqlite, and files.
    for _ in 0..4 {
        session
            .engine
            .with_context(|ctx| {
                session
                    .work
                    .step_phase(crate::work::WorkPhase::HostIo, &ctx)
            })
            .unwrap();
    }
    session.jobs();
    let io_snapshot: Value = serde_json::from_str(&session.script("JSON.stringify(done)")).unwrap();
    assert_eq!(io_snapshot["sql"], 42);
    assert_eq!(io_snapshot["bookmarks"], 0);
    assert!(
        io_snapshot["sock"].as_u64().unwrap() <= 2,
        "expected socket flood not to monopolize HostIo: {io_snapshot}"
    );
    session.script("sock.close(); db.close(); 'closed'");
}

#[test]
fn unified_fixture_fs_survives_generation_reload_tracks_system_grants_and_unifies_drop_and_bookmark_checks()
{
    let caps_json = json!({
        "files": { "directories": [{ "path": "/work", "mode": "readwrite" }] },
        "systemFiles": {
            "read": true,
            "write": true,
            "directories": [{ "path": "/work", "mode": "readwrite" }]
        }
    });
    let caps: Capabilities = serde_json::from_value(caps_json).unwrap();
    caps.validate().unwrap();
    let definition: FixtureDefinition = serde_json::from_value(json!({
        "schemaVersion": 1,
        "id": "unified-fs-reload",
        "events": [],
        "services": {
            "files": {
                "dirs": ["/work"],
                "files": { "/work/initial.md": "seed" },
                "dialogs": [{ "action": "openFile", "path": "/work/initial.md" }]
            },
            "systemFiles": {
                "dirs": ["/sys-only-dir", "/sys-dropped-dir"],
                "files": {
                    "/sys-only-dir/note.txt": "sys-note",
                    "/sys-dropped-dir/dropped.txt": "drop-note"
                }
            },
            "grants": [
                {
                    "token": "top-grant",
                    "kind": "system-dir",
                    "path": "/sys-only-dir",
                    "mode": "read",
                    "label": "sys-only-dir",
                    "createdMs": 55
                }
            ]
        }
    }))
    .unwrap();
    let clock = Arc::new(VirtualClock::new());
    clock.advance(Duration::from_millis(12_345));
    let environment = Environment::new(clock, Some(0), 0);
    let runtime = FixtureRuntime::new(definition, environment);

    let make_session = |generation: u64| {
        let resolved = runtime.resolve_capabilities(&caps).unwrap();
        let mut session = Session::from_work(WorkSession {
            package: None,
            capabilities: Arc::new(caps.clone()),
            generation,
            assets: AssetSource::Fixture(runtime.clone()),
            fonts: zgui::app::Fonts::shipped_only(),
            offscreen_capture_supported: false,
            resolved,
            launch: Default::default(),
        });
        session.work.mounted();
        session.script(PRELUDE);
        session
    };

    // Generation 7: verify systemFiles-only dir drop recognition, workspace writes,
    // worker_now_ms() timestamps, and both workspace + system grant persistence.
    let mut gen7 = make_session(7);
    assert!(
        gen7.work
            .dropped_path_is_directory(std::path::Path::new("/sys-only-dir")),
        "dropped_path_is_directory must see directories seeded only under services.systemFiles"
    );
    let dropped_dir = gen7
        .engine
        .with_context(|ctx| {
            let dropped = gen7
                .work
                .mint_dropped_handles(
                    &ctx,
                    &[PathBuf::from("/sys-dropped-dir")],
                    DragAction::Copy,
                )?
                .expect("dropped /sys-dropped-dir must be accepted");
            ctx.globals().set("droppedSys", dropped.system_entries)?;
            Ok::<_, rquickjs::Error>(())
        });
    dropped_dir.unwrap();

    gen7.script(
        r#"
        const dir = s.openAuthorizedDirectory('/work');
        const sysDir = droppedSys[0].dir;
        track('write', { promise: (async () => {
            await dir.writeText('saved.md', 'persisted-across-reload').promise;
            const st = await dir.stat('saved.md').promise;
            const wsToken = await s.persistHandle(dir).promise;
            const sysToken = await s.persistSystemGrant(sysDir).promise;
            const grants = await s.listGrants().promise;
            dir.close();
            sysDir.close();
            return { modifiedMs: st.modifiedMs, wsToken, sysToken, grants };
        })() });
        'gen7';
        "#,
    );
    let gen7_res = until_done(&mut gen7, "'write'");
    assert_eq!(gen7_res["write"]["modifiedMs"], 12_345);
    let ws_token = gen7_res["write"]["wsToken"].as_str().unwrap().to_owned();
    let sys_token = gen7_res["write"]["sysToken"].as_str().unwrap().to_owned();
    let grants = gen7_res["write"]["grants"].as_array().unwrap();
    assert_eq!(grants.len(), 3, "top-level + workspace + system grants: {grants:?}");
    assert_eq!(
        grants
            .iter()
            .find(|g| g["token"] == ws_token)
            .unwrap()["createdMs"],
        12_345
    );
    assert_eq!(
        grants
            .iter()
            .find(|g| g["token"] == sys_token)
            .unwrap()["createdMs"],
        12_345
    );
    runtime
        .assert_calls("system-files", "persistSystemGrant", 1, None)
        .unwrap();
    gen7.work.stop(crate::work::StopStage::Finish);
    drop(gen7);

    // Generation 8 on the same FixtureRuntime: edits and runtime grants must survive reload,
    // restoreSystemGrant must record in the call ledger, and restoreBookmark must fail NotFound
    // if the underlying virtual file is deleted.
    let mut gen8 = make_session(8);
    gen8.script(&format!(
        r#"
        track('reload', {{
            promise: (async () => {{
                const wsDir = await s.restoreBookmark({ws_token:?}).promise;
                const savedText = await wsDir.readText('saved.md').promise;
                const restoredSys = await s.restoreSystemGrant({sys_token:?}).promise;
                const sysNote = await s.readSystemFileText({{ dir: restoredSys, relativePath: 'dropped.txt' }}).promise;
                const topSys = await s.restoreSystemGrant('top-grant').promise;
                const topStat = await topSys.lstat('note.txt').promise;

                // Persist a file bookmark via a dropped file handle, then delete the file and verify NotFound.
                const fileDir = s.openAuthorizedDirectory('/work');
                await fileDir.remove('saved.md').promise;
                fileDir.close();
                wsDir.close();
                restoredSys.close();
                topSys.close();
                return {{ savedText, sysNote, topKind: topStat.kind }};
            }})()
        }});
        'gen8';
        "#
    ));
    let gen8_res = until_done(&mut gen8, "'reload'");
    assert_eq!(gen8_res["reload"]["savedText"], "persisted-across-reload");
    assert_eq!(gen8_res["reload"]["sysNote"], "drop-note");
    assert_eq!(gen8_res["reload"]["topKind"], "file");
    runtime
        .assert_calls("system-files", "restoreSystemGrant", 2, None)
        .unwrap();

    // Verify restoreBookmark checks path existence in preview when the target file was removed.
    gen8.engine
        .with_context(|ctx| {
            let dropped = gen8
                .work
                .mint_dropped_handles(
                    &ctx,
                    &[PathBuf::from("/work/initial.md")],
                    DragAction::Copy,
                )?
                .expect("dropped /work/initial.md accepted");
            ctx.globals().set("droppedFile", dropped.files)?;
            Ok::<_, rquickjs::Error>(())
        })
        .unwrap();
    gen8.script(
        r#"
        track('missingBookmark', {
            promise: (async () => {
                const f = droppedFile[0];
                const tok = await s.persistHandle(f).promise;
                f.close();
                const d = s.openAuthorizedDirectory('/work');
                await d.remove('initial.md').promise;
                d.close();
                try {
                    const restored = await s.restoreBookmark(tok).promise;
                    restored.close();
                    return 'unexpected';
                } catch (err) {
                    return err.code;
                }
            })()
        });
        'missing';
        "#,
    );
    let missing_res = until_done(&mut gen8, "'missingBookmark'");
    assert_eq!(missing_res["missingBookmark"], "NotFound");
    gen8.work.stop(crate::work::StopStage::Finish);
    runtime.finalize().unwrap();
}
