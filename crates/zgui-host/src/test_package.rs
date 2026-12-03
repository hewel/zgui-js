use crate::{
    package::Package,
    session::{Result as SessionResult, Session},
    session_host::{MountRegion, SessionSurface, ShellWindows},
    shell::Monitor,
};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};
use zgui::{
    app::Fonts,
    platform::{SessionLockState, SurfaceId, WakeReason, Waker},
    runtime::WindowToken,
    view::{DocumentId, DomHandle, ElementName, HostHandle, stub::StubHost},
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(crate) const SIMPLE_APP: &str = r#"
export const hostApiVersion = 1;
export function mount(root) {
    const label = __zgui.createTextNode('active');
    __zgui.insertNode(root, label, null);
    return () => __zgui.clearRoot(root);
}
"#;

pub(crate) struct Fixture(PathBuf);

impl Fixture {
    pub(crate) fn new(source: &str, css: &str) -> Self {
        Self::with_styles(source, &[("style.css", css)])
    }

    pub(crate) fn with_styles(source: &str, styles: &[(&str, &str)]) -> Self {
        Self::with_assets(source, styles, &[("test.txt", b"completed")])
    }

    pub(crate) fn with_assets(
        source: &str,
        styles: &[(&str, &str)],
        assets: &[(&str, &[u8])],
    ) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "zgui-lifecycle-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let style_system = serde_json::json!({
            "name": "lightningcss", "profile": "lightningcss-v1",
            "configDigest": format!("sha256:{:x}", Sha256::digest(b"test"))
        });
        let metadata = serde_json::to_vec(&serde_json::json!({"styleSystem": style_system})).unwrap();
        let mut files = BTreeMap::from([
            ("app.mjs", source.as_bytes()),
            ("app.mjs.map", br#"{"version":3,"sources":[],"names":[],"mappings":""}"#.as_slice()),
            ("build-info.json", metadata.as_slice()),
        ]);
        files.extend(styles.iter().map(|(path, css)| (*path, css.as_bytes())));
        files.extend(assets.iter().copied());
        let mut digests = BTreeMap::new();
        for (path, bytes) in files {
            fs::write(directory.join(path), bytes).unwrap();
            digests.insert(path, format!("sha256:{:x}", Sha256::digest(bytes)));
        }
        let mut manifest = serde_json::json!({
            "schemaVersion": 2, "id": "lifecycle-tests", "hostApiVersion": 1,
            "entry": "app.mjs", "sourceMap": "app.mjs.map",
            "styles": styles.iter().map(|(path, _)| path).collect::<Vec<_>>(),
            "assets": assets.iter().map(|(path, _)| path).collect::<Vec<_>>(),
            "fonts": [], "artifactDigests": digests, "styleSystem": style_system
        });
        seal_manifest(&directory, &mut manifest);
        Self(directory)
    }

    pub(crate) fn dir(&self) -> &Path { &self.0 }
    pub(crate) fn package(&self) -> Rc<Package> { Rc::new(Package::load(&self.0).unwrap()) }

    fn edit_manifest(self, edit: impl FnOnce(&Path, &mut serde_json::Value)) -> Self {
        let path = self.0.join("manifest.json");
        let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(&self.0, &mut manifest);
        seal_manifest(&self.0, &mut manifest);
        self
    }

    pub(crate) fn with_capabilities(self, capabilities: crate::package::Capabilities) -> Self {
        self.edit_manifest(|_, manifest| {
            manifest["capabilities"] = serde_json::to_value(capabilities).unwrap();
        })
    }

    pub(crate) fn with_font(self, family: &str, bytes: &[u8]) -> Self {
        self.edit_manifest(|dir, manifest| {
            fs::write(dir.join("font.ttf"), bytes).unwrap();
            manifest["assets"].as_array_mut().unwrap().push(serde_json::json!("font.ttf"));
            manifest["fonts"] = serde_json::json!([{"family": family, "path": "font.ttf"}]);
            manifest["artifactDigests"]["font.ttf"] = serde_json::json!(format!("sha256:{:x}", Sha256::digest(bytes)));
        })
    }

    pub(crate) fn with_worker(self, source: &str) -> Self {
        self.edit_manifest(|dir, manifest| {
            let map = br#"{"version":3,"sources":[],"names":[],"mappings":""}"#;
            for (name, bytes) in [("worker.mjs", source.as_bytes()), ("worker.mjs.map", map.as_slice())] {
                fs::write(dir.join(name), bytes).unwrap();
                manifest["artifactDigests"][name] = serde_json::json!(format!("sha256:{:x}", Sha256::digest(bytes)));
            }
            manifest["workers"] = serde_json::json!([{"name": "bg", "path": "worker.mjs", "sourceMap": "worker.mjs.map"}]);
        })
    }

    pub(crate) fn with_resource_profile(self, profile: crate::package::ResourceProfile) -> Self {
        self.edit_manifest(|_, manifest| {
            let obj = manifest.as_object_mut().unwrap();
            if profile.is_standard() {
                obj.remove("resourceProfile");
            } else {
                obj.insert("resourceProfile".into(), serde_json::to_value(profile).unwrap());
            }
        })
    }
}

fn seal_manifest(dir: &Path, manifest: &mut serde_json::Value) {
    manifest.as_object_mut().unwrap().remove("buildId");
    manifest["buildId"] = serde_json::json!(format!(
        "sha256:{:x}",
        Sha256::digest(serde_json::to_vec(manifest).unwrap())
    ));
    fs::write(dir.join("manifest.json"), serde_json::to_vec(manifest).unwrap()).unwrap();
}

impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

pub(crate) struct ChannelWaker(pub(crate) mpsc::Sender<WakeReason>);
impl Waker for ChannelWaker {
    fn wake(&self, reason: WakeReason) { let _ = self.0.send(reason); }
}

pub(crate) fn channel_waker() -> (Arc<dyn Waker>, mpsc::Receiver<WakeReason>) {
    let (tx, rx) = mpsc::channel();
    (Arc::new(ChannelWaker(tx)), rx)
}

pub(crate) fn no_retry() -> Rc<dyn Fn(DocumentId, u64)> { Rc::new(|_, _| {}) }

pub(crate) fn make_mount_region() -> (Rc<DocumentDom>, Rc<StubHost>, MountRegion) {
    let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
    let dom = DomHandle::from_rc(backend.clone());
    let root = dom.create_element(ElementName::new("column"));
    dom.insert(backend.root_node(), root, None);
    let stub = Rc::new(StubHost::default());
    let region = MountRegion {
        document: backend.document_id(),
        root,
        dom,
        host: HostHandle::from_rc(stub.clone()),
        fonts: Fonts::shipped_only(),
        root_anchor: Rc::new(Cell::new(root)),
    };
    (backend, stub, region)
}

pub(crate) fn capture_app() -> zgui::runtime::App {
    zgui::runtime::App::new().with_renderer(Box::new(|_, target| {
        let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
        zgui::render::Renderer::configure(&mut renderer, target);
        Ok(Box::new(renderer))
    }))
}

pub(crate) struct StubSessionSurface {
    pub(crate) document: DocumentId,
    pub(crate) surface_id: SurfaceId,
    pub(crate) bindings: HashMap<DocumentId, Weak<Session>>,
    pub(crate) images: Option<(u64, zgui::runtime::ImageBlobs)>,
    pub(crate) frames: RefCell<Vec<DocumentId>>,
    pub(crate) lock_state: Rc<Cell<Option<SessionLockState>>>,
}

impl StubSessionSurface {
    pub(crate) fn new(document: DocumentId) -> Self {
        Self {
            document,
            surface_id: SurfaceId::new(7),
            bindings: HashMap::new(),
            images: None,
            frames: RefCell::new(Vec::new()),
            lock_state: Rc::new(Cell::new(None)),
        }
    }
}

impl SessionSurface for StubSessionSurface {
    type Checkpoint = ();
    type MountWrites = ();

    fn surface(&self, document: DocumentId) -> Option<SurfaceId> {
        (document == self.document).then_some(self.surface_id)
    }
    fn bind(&mut self, document: DocumentId, session: &Rc<Session>) {
        self.bindings.insert(document, Rc::downgrade(session));
    }
    fn image_source_checkpoint(&mut self, _document: DocumentId) {}
    fn seal_image_source_writes(&self, _document: DocumentId, _checkpoint: ()) {}
    fn discard_image_source_writes(&mut self, _document: DocumentId, _checkpoint: ()) {}
    fn commit_image_policy(&mut self, _document: DocumentId, session: &Session, _mount_writes: ()) {
        if let Some((_, old)) = self.images.replace((session.generation, session.image_blobs().clone())) {
            old.clear();
        }
    }
    fn request_frame(&self, document: DocumentId) { self.frames.borrow_mut().push(document); }
    fn session_lock_support(&self) -> Option<SessionLockState> { self.lock_state.get() }
    fn close_shell_surface(&mut self, _token: WindowToken, _id: Option<SurfaceId>) -> bool { false }
    fn stage_shell_surfaces(&mut self, _: &mut ShellWindows, _: &ShellWindows, _: &[Monitor], _: &Rc<Session>) -> SessionResult<()> {
        Ok(())
    }
}
