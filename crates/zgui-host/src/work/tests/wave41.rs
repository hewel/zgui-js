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
    let Some(event) = session.work.next_system_file_event() else {
        return false;
    };
    session
        .engine
        .with_context(|ctx| session.work.settle_system_file_event(&ctx, event))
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
    assert_eq!(session.work.direct_images.get().bytes, 0);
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
    assert_eq!(session.work.system_files.counts().watchers, 0);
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
    assert_eq!(session.work.system_files.counts().handles, 0);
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
    let caps = Capabilities { unix_sockets: vec![path.to_str().unwrap().into()], ..Default::default() };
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
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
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
        session.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
    };
    let pixels: Arc<[u8]> = Arc::from(vec![0; 4096 * 4096 * 4]);
    let receive = |session: &mut Session, ticket: &str| {
        let image = RawSocketImage {
            ticket: ticket.into(), raster_key: "artboard".into(), width: 4096, height: 4096,
            premultiplied: true, pixels: Arc::clone(&pixels),
        };
        session.engine.with_context(|ctx| {
            session.work.settle_external(&ctx, crate::work::external::Event::Socket(id, Event::RawImage(image)))
        }).unwrap();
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
    assert_eq!(session.script("[closeCode, ...images.map(({ticket}) => ticket)].join(',')"),
        "TooLarge,first,second,third,fourth,replacement");
    assert_eq!(session.work.image_blobs().len(), 4, "rejected pixels must not become a handle");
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
