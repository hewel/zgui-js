//! Windowless verification of a sealed package without mounting its entry.

use std::{cell::{Cell, RefCell}, error::Error, ffi::OsString, path::PathBuf, rc::Rc, sync::Arc};

use host_services::compute_worker::{DeterministicWorkerEnv, LockstepWorker, WorkerConfig, WorkerEvent};
use js_runtime::{Diagnostic, DiagnosticKind, VerifiedModulePayload};
use zgui::{app::Fonts, platform::{SurfaceId, WakeReason, Waker}, view::{DomHandle, ElementName, HostHandle, stub::StubHost}};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use crate::{package::Package, session::{Session, SessionModule, SessionPolicy}, session_host::MountRegion};

const USAGE: &str = "Usage: zgui-host preflight --bundle <DIR>";

pub(crate) fn command(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let mut bundle = None;
    let mut help = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or("preflight option names must be valid UTF-8")?;
        let duplicate = match flag {
            "--bundle" => bundle.is_some(),
            "-h" | "--help" if !help => {
                help = true;
                continue;
            }
            "-h" | "--help" => true,
            _ => return Err(format!("unknown preflight option: {flag}").into()),
        };
        if duplicate {
            return Err(format!("duplicate preflight option: {flag}").into());
        }
        let value = args.next()
            .filter(|value| !value.as_encoded_bytes().starts_with(b"--") && value != "-h")
            .ok_or_else(|| format!("missing value for {flag}"))?;
        bundle = Some(PathBuf::from(value));
    }
    if help {
        println!("{USAGE}");
        return Ok(());
    }
    let bundle = bundle.ok_or("preflight requires --bundle <DIR>")?;
    let package = Rc::new(Package::load(&bundle)?);
    let manifest = &package.manifest;
    // Shell-capable packages without a primary window declaration boot with no region.
    let pure_shell = manifest.window.is_none()
        && (manifest.capabilities.shell_surfaces || manifest.capabilities.session_lock);
    let policy = SessionPolicy::package_preflight();
    let module = SessionModule::package(Rc::clone(&package));
    let waker = Arc::new(NoWake);
    let fonts = Fonts::shipped_only();
    let session = if pure_shell {
        Session::prepare_shell(fonts, Default::default(), module, 1, waker, policy)
    } else {
        Session::prepare(stub_region(fonts), module, 1, waker, SurfaceId::new(1), policy)
    }?;
    let workers = preflight_workers(&package);
    drop(session);
    workers
}

fn stub_region(fonts: Fonts) -> MountRegion {
    let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
    let document = backend.document_id();
    let container = backend.root_node();
    let dom = DomHandle::from_rc(backend);
    let root = dom.create_element(ElementName::new("column"));
    dom.insert(container, root, None);
    MountRegion {
        document,
        root,
        dom,
        host: HostHandle::from_rc(Rc::new(StubHost::default())),
        fonts,
        root_anchor: Rc::new(Cell::new(root)),
    }
}

struct NoWake;
impl Waker for NoWake {
    fn wake(&self, _: WakeReason) {}
}

fn preflight_workers(package: &Package) -> Result<(), Box<dyn Error>> {
    let profile = package.manifest.resource_profile;
    let budget = profile.worker_session_budget();
    for (index, declaration) in package.manifest.workers.iter().enumerate() {
        let name = &declaration.name;
        let (module_id, payload) = package.load_worker_payload(name)?;
        let mut config = match payload {
            VerifiedModulePayload::Source(source) => WorkerConfig::new(name, module_id, source),
            VerifiedModulePayload::Bytecode(bytes) => WorkerConfig::new(name, module_id, "").with_bytecode(bytes),
            VerifiedModulePayload::CachedSource { .. } => {
                return Err(format!("sealed worker {name:?} must use source or packaged bytecode").into());
            }
        };
        config.heap_limit_bytes = profile.default_worker_heap_bytes();
        config.max_binary_message_bytes = profile.max_worker_binary_message_bytes();
        config.mailbox_limit_bytes = profile.worker_mailbox_bytes();
        config.deterministic_env = Some(DeterministicWorkerEnv {
            initial_epoch_ms: 0,
            rng_seed: 1,
            crypto_seed: Some(crate::environment::derive_worker_crypto_seed(
                1,
                (index as u64) + 1,
            )),
        });
        let mut worker = LockstepWorker::new(config, &budget)?;
        worker.step_quantum(0);
        while let Some(event) = worker.try_recv() {
            if let WorkerEvent::Error(error) = event {
                let diagnostic = package.remap_diagnostic(Diagnostic {
                    stack: error.stack,
                    ..Diagnostic::new(
                        DiagnosticKind::Exception,
                        "worker preflight",
                        format!("{name}: {}: {}", error.code, error.message),
                    )
                });
                return Err(diagnostic.into());
            }
        }
        worker.terminate();
    }
    Ok(())
}
