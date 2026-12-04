//! Host-owned `globalThis.__zguiShellHost` bridge enforcing base-shell exclusivity,
//! shared runtime isolation, bounded handoff hooks, and 3-phase generation status notifications.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

use js_runtime::{
    JsResult, PendingException, new_closure, register_teardown_hook,
    v8::{self, Function, FunctionCallbackArguments, Global, Local, Object, PinScope, Value},
    v8_helpers::{
        alloc_string, caller_module_names, import_module, parse_json_bytes, set_method, set_prop,
        set_readonly_prop, throw_error, throw_range_error, throw_reference_error, throw_type_error,
    },
};

use super::{
    manifest::VerifiedOverlay,
    provider::{SharedRuntimeRegistry, is_forbidden_shared_specifier},
};
use crate::handoff::{SessionHandoffSnapshot, SessionHandoffStore};

const MAX_CALLER_FRAMES: usize = 256;

/// A missing or truncated frame could hide an extension caller in an overlay generation.
pub(crate) fn base_shell_referrer(s: &mut PinScope<'_, '_>, overlay_active: bool) -> Option<String> {
    let names = caller_module_names(s, MAX_CALLER_FRAMES);
    if (overlay_active
        && (names.is_empty() || names.len() >= MAX_CALLER_FRAMES || names.iter().any(Option::is_none)))
        || names.iter().flatten().any(|name| name.starts_with("zgui-ext://"))
    {
        return None;
    }
    Some(names.into_iter().flatten().next().unwrap_or_default())
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverlayFailureInfo {
    pub overlay_id: Option<String>,
    pub phase: &'static str,
    pub reason: String,
    pub rollback_blocked_by_policy: bool,
    pub client_metadata: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OverlayPhase {
    Base,
    Staged,
    Observing,
    Committed,
    SafeBaseShell,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverlayStatusSnapshot {
    pub generation: u64,
    pub overlay_id: Option<String>,
    pub phase: OverlayPhase,
    pub safe_base_shell: bool,
    pub active_extension_ids: Vec<String>,
    pub client_metadata: Option<serde_json::Value>,
    pub last_failure: Option<OverlayFailureInfo>,
}

impl OverlayStatusSnapshot {
    pub(crate) fn initial(
        generation: u64,
        overlay: Option<&VerifiedOverlay>,
        safe_base_shell: bool,
        last_failure: Option<OverlayFailureInfo>,
    ) -> Self {
        let (overlay_id, active_extension_ids, client_metadata, phase) = if safe_base_shell {
            (None, Vec::new(), None, OverlayPhase::SafeBaseShell)
        } else if let Some(overlay) = overlay {
            (
                Some(overlay.overlay_id.clone()),
                overlay.extension_ids.clone(),
                overlay.client_metadata.clone(),
                OverlayPhase::Staged,
            )
        } else {
            (None, Vec::new(), None, OverlayPhase::Base)
        };
        Self {
            generation,
            overlay_id,
            phase,
            safe_base_shell,
            active_extension_ids,
            client_metadata,
            last_failure,
        }
    }
}

struct GateReset<'a>(&'a Cell<bool>);
impl Drop for GateReset<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

type CommitCallbacks = RefCell<Vec<(u64, Global<Function>)>>;

#[derive(Clone, Copy)]
enum CommitEvent {
    Before,
    Committed,
}

pub(crate) struct ShellHostBridge {
    overlay: Option<Rc<VerifiedOverlay>>,
    shared_runtime: Rc<RefCell<SharedRuntimeRegistry>>,
    approved_load_gate: Rc<Cell<bool>>,
    handoff: SessionHandoffStore,
    status: RefCell<OverlayStatusSnapshot>,
    shared_module_objects: RefCell<BTreeMap<String, Global<Object>>>,
    before_commit_callbacks: CommitCallbacks,
    committed_callbacks: CommitCallbacks,
    next_cb_id: Cell<u64>,
    committed: Cell<bool>,
    notified_committed: Cell<bool>,
}

impl ShellHostBridge {
    pub(crate) fn new(
        generation: u64,
        overlay: Option<Rc<VerifiedOverlay>>,
        shared_runtime: Rc<RefCell<SharedRuntimeRegistry>>,
        approved_load_gate: Rc<Cell<bool>>,
        incoming_handoff: Option<SessionHandoffSnapshot>,
        safe_base_shell: bool,
        last_failure: Option<OverlayFailureInfo>,
    ) -> Rc<Self> {
        let status = OverlayStatusSnapshot::initial(
            generation,
            overlay.as_deref(),
            safe_base_shell,
            last_failure,
        );
        Rc::new(Self {
            overlay,
            shared_runtime,
            approved_load_gate,
            handoff: SessionHandoffStore::new(incoming_handoff),
            status: RefCell::new(status),
            shared_module_objects: RefCell::new(BTreeMap::new()),
            before_commit_callbacks: RefCell::new(Vec::new()),
            committed_callbacks: RefCell::new(Vec::new()),
            next_cb_id: Cell::new(1),
            committed: Cell::new(false),
            notified_committed: Cell::new(false),
        })
    }

    pub(crate) fn set_phase(&self, phase: OverlayPhase) {
        self.status.borrow_mut().phase = phase;
        self.committed.set(matches!(
            phase,
            OverlayPhase::Observing | OverlayPhase::Committed | OverlayPhase::SafeBaseShell | OverlayPhase::Base
        ));
    }

    pub(crate) fn set_failure(&self, failure: OverlayFailureInfo) {
        self.status.borrow_mut().last_failure = Some(failure);
    }

    pub(crate) fn set_incoming_handoff(&self, snapshot: Option<SessionHandoffSnapshot>) {
        self.handoff.set_incoming(snapshot);
    }

    pub(crate) fn capture_handoff(&self, s: &mut PinScope<'_, '_>) -> Option<SessionHandoffSnapshot> {
        self.handoff.capture(s)
    }

    pub(crate) fn invoke_before_commit(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        invoke_callbacks(s, &self.before_commit_callbacks, &[])
    }

    pub(crate) fn invoke_session_committed(&self, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        if self.notified_committed.replace(true) {
            return Ok(());
        }
        let status = status_to_js(s, &self.status.borrow())?;
        invoke_callbacks(s, &self.committed_callbacks, &[status])
    }

    fn commit_callbacks(&self, event: CommitEvent) -> &CommitCallbacks {
        match event {
            CommitEvent::Before => &self.before_commit_callbacks,
            CommitEvent::Committed => &self.committed_callbacks,
        }
    }

    /// Release JS roots on explicit disposal, even if the session cannot re-enter JS.
    pub(crate) fn clear_roots(&self) {
        self.handoff.clear_all();
        self.shared_module_objects.borrow_mut().clear();
        self.before_commit_callbacks.borrow_mut().clear();
        self.committed_callbacks.borrow_mut().clear();
    }

    pub(crate) fn install(self: &Rc<Self>, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        self.handoff.register_teardown(s)?;
        let weak = Rc::downgrade(self);
        register_teardown_hook(s, move || {
            if let Some(bridge) = weak.upgrade() {
                bridge.clear_roots();
            }
        })?;

        let obj = Object::new(s);
        self.shell_method(s, obj, "listApprovedEntries", |s, bridge, _, _| {
            list_entries(s, bridge).map(Into::into)
        })?;
        self.shell_method(s, obj, "loadApprovedEntry", |s, bridge, args, referrer| {
            let entry_id = string_arg(s, args.get(0), "extension entry ID")?;
            let bridge = require_bridge(s, bridge)?;
            load_approved_entry(s, bridge, referrer, &entry_id)
        })?;
        self.shell_method(s, obj, "registerSharedRuntimeModules", |s, bridge, args, _| {
            let table = Local::<Object>::try_from(args.get(0))
                .map_err(|_| throw_type_error(s, "shared runtime table must be an object"))?;
            let bridge = require_bridge(s, bridge)?;
            register_shared_runtime_modules(s, bridge, table)?;
            Ok(v8::undefined(s).into())
        })?;
        self.shell_method(s, obj, "registerSessionHandoff", |s, bridge, args, _| {
            let cb = function_arg(s, args.get(0))?;
            let bridge = require_bridge(s, bridge)?;
            let id = bridge.handoff.reserve_capture_id(s)?;
            let weak = Rc::downgrade(bridge);
            let unsubscribe = new_closure(s, move |_, _, _| {
                if let Some(bridge) = weak.upgrade() {
                    bridge.handoff.unregister_capture(id);
                }
            })?;
            bridge.handoff.register_capture(id, Global::new(s, cb));
            Ok(unsubscribe.into())
        })?;
        self.shell_method(s, obj, "takeSessionHandoff", |s, bridge, _, _| {
            match bridge {
                Some(bridge) => bridge.handoff.take_incoming(s),
                None => Ok(v8::null(s).into()),
            }
        })?;
        for (name, event) in [
            ("onBeforeCommit", CommitEvent::Before),
            ("onSessionCommitted", CommitEvent::Committed),
        ] {
            self.shell_method(s, obj, name, move |s, bridge, args, _| {
                let cb = function_arg(s, args.get(0))?;
                let bridge = require_bridge(s, bridge)?;
                subscribe_commit(s, bridge, event, cb).map(Into::into)
            })?;
        }
        self.shell_method(s, obj, "getOverlayStatus", |s, bridge, _, _| {
            match bridge {
                Some(bridge) => status_to_js(s, &bridge.status.borrow()),
                None => Ok(v8::null(s).into()),
            }
        })?;

        let frozen = obj.set_integrity_level(s, v8::IntegrityLevel::Frozen);
        property_result(s, frozen)?;
        let globals = s.get_current_context().global(s);
        set_readonly_prop(s, globals, "__zguiShellHost", obj.into())?;

        let weak = Rc::downgrade(self);
        let shared_get = new_closure(s, move |s, args, mut rv| {
            let result = (|| {
                let specifier = string_arg(s, args.get(0), "shared module specifier")?;
                let bridge = weak.upgrade();
                let bridge = require_bridge(s, bridge.as_ref())?;
                get_shared_runtime_module(s, bridge, &specifier)
            })();
            if let Ok(obj) = result {
                rv.set(obj.into());
            }
        })?;
        let key = alloc_string(s, "__zguiSharedRuntimeGet")?;
        let defined = globals.define_own_property(
            s,
            key.into(),
            shared_get.into(),
            v8::PropertyAttribute::READ_ONLY
                | v8::PropertyAttribute::DONT_DELETE
                | v8::PropertyAttribute::DONT_ENUM,
        );
        property_result(s, defined)
    }

    fn shell_method<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        obj: Local<'s, Object>,
        name: &str,
        f: impl for<'a, 'i> Fn(
            &mut PinScope<'a, 'i>,
            Option<&Rc<Self>>,
            FunctionCallbackArguments<'a>,
            &str,
        ) -> JsResult<Local<'a, Value>> + 'static,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        let overlay_active = self.overlay.is_some();
        let callback = new_closure(s, move |s, args, mut rv| {
            let Some(referrer) = base_shell_referrer(s, overlay_active) else {
                throw_type_error(
                    s,
                    "E_CAPABILITY: @hewel/zgui/shell-host is restricted to the base shell",
                );
                return;
            };
            if let Ok(result) = f(s, weak.upgrade().as_ref(), args, &referrer) {
                rv.set(result);
            }
        })?;
        set_method(s, obj, name, callback)
    }
}

fn require_bridge<'a>(
    s: &mut PinScope<'_, '_>,
    bridge: Option<&'a Rc<ShellHostBridge>>,
) -> JsResult<&'a Rc<ShellHostBridge>> {
    bridge.ok_or_else(|| throw_reference_error(s, "session disposed"))
}

fn string_arg(s: &mut PinScope<'_, '_>, value: Local<'_, Value>, label: &str) -> JsResult<String> {
    let value = Local::<v8::String>::try_from(value)
        .map_err(|_| throw_type_error(s, &format!("{label} must be a string")))?;
    Ok(value.to_rust_string_lossy(s))
}

fn function_arg<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Value>) -> JsResult<Local<'s, Function>> {
    Local::try_from(value).map_err(|_| throw_type_error(s, "callback must be a function"))
}

fn property_result(s: &mut PinScope<'_, '_>, result: Option<bool>) -> JsResult<()> {
    match result {
        Some(true) => Ok(()),
        Some(false) => Err(throw_type_error(s, "cannot define shell-host property")),
        None => Err(PendingException),
    }
}

fn list_entries<'s>(
    s: &mut PinScope<'s, '_>,
    bridge: Option<&Rc<ShellHostBridge>>,
) -> JsResult<Local<'s, v8::Array>> {
    let Some(overlay) = bridge.and_then(|bridge| bridge.overlay.as_deref()) else {
        return Ok(v8::Array::new(s, 0));
    };
    let mut items = Vec::with_capacity(overlay.entries_by_id.len());
    for entry in overlay.entries_by_id.values() {
        let item = Object::new(s);
        for (key, text) in [
            ("entryId", &entry.entry_id),
            ("extensionId", &entry.extension_id),
            ("version", &entry.version),
            ("kind", &entry.kind),
            ("bundle", &entry.bundle),
            ("canonicalSpecifier", &entry.canonical_specifier),
        ] {
            let value = alloc_string(s, text)?;
            set_prop(s, item, key, value.into())?;
        }
        items.push(item.into());
    }
    Ok(v8::Array::new_with_elements(s, &items))
}

fn load_approved_entry<'s>(
    s: &mut PinScope<'s, '_>,
    bridge: &ShellHostBridge,
    referrer: &str,
    entry_id: &str,
) -> JsResult<Local<'s, Value>> {
    let overlay = bridge.overlay.as_ref()
        .ok_or_else(|| throw_reference_error(s, "no extension overlay is active"))?;
    let entry = overlay.entries_by_id.get(entry_id).ok_or_else(|| {
        throw_reference_error(s, &format!("unapproved extension entry: {entry_id:?}"))
    })?;
    bridge.approved_load_gate.set(true);
    let _guard = GateReset(&bridge.approved_load_gate);
    // The helper resolves and links here; evaluation can only run after this gate closes.
    import_module(s, referrer, &entry.canonical_specifier).map(Into::into)
}

fn own_enumerable_keys<'s>(s: &mut PinScope<'s, '_>, obj: Local<'s, Object>) -> JsResult<Local<'s, v8::Array>> {
    let args = v8::GetPropertyNamesArgsBuilder::new()
        .mode(v8::KeyCollectionMode::OwnOnly)
        .property_filter(v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_SYMBOLS)
        .index_filter(v8::IndexFilter::IncludeIndices)
        .key_conversion(v8::KeyConversionMode::ConvertToString)
        .build();
    obj.get_own_property_names(s, args).ok_or(PendingException)
}

fn key_at<'s>(s: &mut PinScope<'s, '_>, keys: Local<'s, v8::Array>, index: u32) -> JsResult<Local<'s, v8::String>> {
    let key = keys.get_index(s, index).ok_or(PendingException)?;
    Ok(Local::try_from(key).expect("V8 returned own property keys as strings"))
}

fn register_shared_runtime_modules<'s>(
    s: &mut PinScope<'s, '_>,
    bridge: &ShellHostBridge,
    table: Local<'s, Object>,
) -> JsResult<()> {
    let specifiers = own_enumerable_keys(s, table)?;
    let mut staged = Vec::new();
    for i in 0..specifiers.length() {
        let key = key_at(s, specifiers, i)?;
        let specifier = key.to_rust_string_lossy(s);
        let module_obj = table.get(s, key.into()).ok_or(PendingException)?;
        let module_obj = Local::<Object>::try_from(module_obj)
            .map_err(|_| throw_type_error(s, "shared runtime module must be an object"))?;
        if is_forbidden_shared_specifier(&specifier) {
            return Err(throw_type_error(s, &format!(
                "cannot register forbidden shared module specifier {specifier:?}"
            )));
        }
        let exports = own_enumerable_keys(s, module_obj)?;
        let sanitized = Object::new(s);
        let mut names = Vec::new();
        for i in 0..exports.length() {
            let key = key_at(s, exports, i)?;
            let name = key.to_rust_string_lossy(s);
            let value = module_obj.get(s, key.into()).ok_or(PendingException)?;
            if specifier == "@hewel/zgui" && matches!(name.as_str(), "SessionLockSurface" | "requestSessionLock") {
                continue;
            }
            let defined = sanitized.create_data_property(s, key.into(), value);
            property_result(s, defined)?;
            names.push(name);
        }
        names.sort();
        names.dedup();
        staged.push((specifier, names, sanitized));
    }
    let mut shared = bridge.shared_runtime.borrow_mut();
    let mut objects = bridge.shared_module_objects.borrow_mut();
    for (specifier, names, object) in staged {
        shared.register_module_exports(&specifier, names)
            .map_err(|message| throw_type_error(s, &message))?;
        objects.insert(specifier, Global::new(s, object));
    }
    Ok(())
}

fn subscribe_commit<'s>(
    s: &mut PinScope<'s, '_>,
    bridge: &Rc<ShellHostBridge>,
    event: CommitEvent,
    cb: Local<'s, Function>,
) -> JsResult<Local<'s, Function>> {
    let id = bridge.next_cb_id.get();
    let next = id.checked_add(1)
        .ok_or_else(|| throw_range_error(s, "callback identifiers exhausted"))?;
    bridge.next_cb_id.set(next);
    if matches!(event, CommitEvent::Committed) && bridge.committed.get() {
        let status = status_to_js(s, &bridge.status.borrow())?;
        let receiver = v8::undefined(s);
        cb.call(s, receiver.into(), &[status]).ok_or(PendingException)?;
    }
    let weak = Rc::downgrade(bridge);
    let unsubscribe = new_closure(s, move |_, _, _| {
        if let Some(bridge) = weak.upgrade() {
            bridge.commit_callbacks(event).borrow_mut().retain(|(cid, _)| *cid != id);
        }
    })?;
    let callback = Global::new(s, cb);
    bridge.commit_callbacks(event).borrow_mut().push((id, callback));
    Ok(unsubscribe)
}

fn invoke_callbacks<'s>(
    s: &mut PinScope<'s, '_>,
    callbacks: &CommitCallbacks,
    args: &[Local<'s, Value>],
) -> JsResult<()> {
    // Callbacks can unsubscribe or register more callbacks; take a local snapshot.
    let callbacks: Vec<_> = callbacks.borrow().iter().map(|(_, cb)| Local::new(s, cb)).collect();
    let receiver = v8::undefined(s);
    for cb in callbacks {
        cb.call(s, receiver.into(), args).ok_or(PendingException)?;
    }
    Ok(())
}

fn get_shared_runtime_module<'s>(
    s: &mut PinScope<'s, '_>,
    bridge: &ShellHostBridge,
    specifier: &str,
) -> JsResult<Local<'s, Object>> {
    if is_forbidden_shared_specifier(specifier) {
        return Err(throw_type_error(s, &format!("forbidden shared runtime module {specifier:?}")));
    }
    let objs = bridge.shared_module_objects.borrow();
    let saved = objs.get(specifier).ok_or_else(|| {
        throw_reference_error(s, &format!("shared runtime module {specifier:?} is not registered"))
    })?;
    Ok(Local::new(s, saved))
}

fn status_to_js<'s>(s: &mut PinScope<'s, '_>, status: &OverlayStatusSnapshot) -> JsResult<Local<'s, Value>> {
    let json = serde_json::to_vec(status)
        .map_err(|err| throw_error(s, &format!("serialize overlay status: {err}")))?;
    parse_json_bytes(s, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use js_runtime::{JsRuntime, RuntimeLimits, VerifiedModulePayload, VerifiedModuleProvider};
    use js_runtime::v8_helpers::get_prop;
    use std::fs;

    struct ShimBaseProvider;
    impl VerifiedModuleProvider for ShimBaseProvider {
        fn resolve(&self, _r: &str, s: &str) -> Result<String, String> {
            Err(format!("unused: {s}"))
        }
        fn load(&self, c: &str) -> Result<VerifiedModulePayload, String> {
            Err(format!("unused: {c}"))
        }
    }

    #[test]
    fn shell_host_bridge_isolates_extension_caller_and_strips_session_lock_from_shared_zgui() {
        let dir = std::env::temp_dir().join(format!("zgui-bridge-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dist")).unwrap();
        let ext_src = r#"
import * as zgui from '@hewel/zgui';
globalThis.probeLoadGate();
export const sameRender = zgui.renderApp;
export const hasLock = typeof zgui.SessionLockSurface;
export const hasReqLock = typeof zgui.requestSessionLock;
export const hasRender = typeof zgui.renderApp;
export function probePrivileged() { return globalThis.__zguiShellHost.listApprovedEntries(); }
export function probeNested() {
    let call = new Function("return globalThis.__zguiShellHost.listApprovedEntries()");
    for (let depth = 1; depth < 10; depth++) {
        call = new Function("next", "return () => next()")(call);
    }
    return call();
}
export function probeEval() { return eval("globalThis.__zguiShellHost.listApprovedEntries()"); }
"#;
        let named_lock_src = "import { SessionLockSurface } from '@hewel/zgui'; export const x = SessionLockSurface;\n";
        fs::write(dir.join("dist/widget.mjs"), ext_src).unwrap();
        fs::write(dir.join("dist/named-lock.mjs"), named_lock_src).unwrap();
        let digest = |s: &str| {
            use sha2::{Digest, Sha256};
            format!("sha256:{:x}", Sha256::digest(s.as_bytes()))
        };
        let build_manifest = serde_json::json!({
            "schema_version": 1,
            "shared_runtime_abi": "1.0",
            "files": {
                "dist/widget.mjs": digest(ext_src),
                "dist/named-lock.mjs": digest(named_lock_src),
            }
        });
        fs::write(dir.join("dist/manifest.build.json"), serde_json::to_vec(&build_manifest).unwrap()).unwrap();
        let overlay_json = serde_json::json!({
            "schema_version": 1,
            "overlay_id": "ovl-bridge-1",
            "rollback_allowed_extensions": [],
            "effective_host_capabilities": {},
            "extensions": [{
                "id": "acme/widget",
                "version": "1.0.0",
                "shared_runtime_abi": "1.0",
                "content_digest": digest(ext_src),
                "bundle_root": dir,
                "build_manifest": "dist/manifest.build.json",
                "styles": [],
                "entries": [
                    { "entry_id": "acme/widget:main", "kind": "panel", "bundle": "dist/widget.mjs" },
                    { "entry_id": "acme/widget:named-lock", "kind": "panel", "bundle": "dist/named-lock.mjs" }
                ]
            }]
        });
        let overlay = Rc::new(
            VerifiedOverlay::load_from_bytes(
                &serde_json::to_vec(&overlay_json).unwrap(),
                super::super::manifest::SharedRuntimeAbi::CURRENT,
            )
            .unwrap(),
        );
        let shared = Rc::new(RefCell::new(SharedRuntimeRegistry::new(&[])));
        let gate = Rc::new(Cell::new(false));
        let bridge = ShellHostBridge::new(
            1,
            Some(Rc::clone(&overlay)),
            Rc::clone(&shared),
            Rc::clone(&gate),
            None,
            false,
            None,
        );
        let provider = Rc::new(super::super::provider::CompositeVerifiedModuleProvider::new(
            Rc::new(ShimBaseProvider),
            Some(overlay),
            shared,
            None,
            gate,
        ));

        let mut rt = JsRuntime::new(RuntimeLimits::default()).unwrap();
        rt.set_module_provider(provider);
        rt.with_context(|s| bridge.install(s)).unwrap();
        let base_src = r#"
export const refRender = () => "ok";
export function probeDepth(depth) {
    return depth === 0 ? globalThis.__zguiShellHost.listApprovedEntries() : probeDepth(depth - 1);
}
if (probeDepth(0).length !== 2) throw Error("missing approved entries");
if (Reflect.set(globalThis, "__zguiShellHost", null) || Reflect.deleteProperty(globalThis, "__zguiShellHost")) {
    throw Error("shell-host global could be replaced");
}
globalThis.__zguiShellHost.registerSharedRuntimeModules({
    "@hewel/zgui": { renderApp: refRender, SessionLockSurface: () => null, requestSessionLock: () => null }
});
export let loadedMod = null;
export let namedLockErr = null;
export let directImportErr = null;
globalThis.probeLoadGate = () => {
    import("zgui-ext://acme/widget/dist/widget.mjs").catch(e => { directImportErr = String(e); });
};
globalThis.__zguiShellHost.loadApprovedEntry("acme/widget:main").then(m => { loadedMod = m; });
globalThis.__zguiShellHost.loadApprovedEntry("acme/widget:named-lock").catch(e => { namedLockErr = String(e); });
"#;
        rt.load_module("app.mjs", base_src).unwrap();
        let jobs = rt.pump_jobs();
        assert!(jobs.diagnostics.is_empty(), "{:?}", jobs.diagnostics);

        let (has_lock, has_req_lock, has_render, named_lock_err, direct_import_err) = rt
            .with_module(|s, m| {
                let loaded = Local::<Object>::try_from(get_prop(s, m, "loadedMod")?).unwrap();
                let same = get_prop(s, loaded, "sameRender")?.strict_equals(get_prop(s, m, "refRender")?);
                assert!(same, "shared runtime reference identity must be preserved");
                let mut text = |obj, name| -> JsResult<String> {
                    let value = Local::<v8::String>::try_from(get_prop(s, obj, name)?).unwrap();
                    Ok(value.to_rust_string_lossy(s))
                };
                Ok((
                    text(loaded, "hasLock")?,
                    text(loaded, "hasReqLock")?,
                    text(loaded, "hasRender")?,
                    text(m, "namedLockErr")?,
                    text(m, "directImportErr")?,
                ))
            })
            .unwrap();
        assert_eq!(has_lock, "undefined", "SessionLockSurface must be stripped from extension @hewel/zgui");
        assert_eq!(has_req_lock, "undefined", "requestSessionLock must be stripped from extension @hewel/zgui");
        assert_eq!(has_render, "function");
        assert!(named_lock_err.contains("SessionLockSurface"), "unexpected named lock error: {named_lock_err}");
        assert!(direct_import_err.contains("direct import of zgui-ext:// is forbidden"), "{direct_import_err}");

        for export in ["probePrivileged", "probeNested", "probeEval"] {
            let err = rt
                .with_module(|s, m| {
                    let loaded = Local::<Object>::try_from(get_prop(s, m, "loadedMod")?).unwrap();
                    let probe = Local::<Function>::try_from(get_prop(s, loaded, export)?).unwrap();
                    let receiver = v8::undefined(s);
                    probe.call(s, receiver.into(), &[]).ok_or(PendingException)?;
                    Ok(())
                })
                .expect_err("extension call to __zguiShellHost must throw");
            assert!(err.message.contains("E_CAPABILITY"), "{export}: {}", err.message);
        }

        let err = rt.with_module(|s, m| {
            let probe = Local::<Function>::try_from(get_prop(s, m, "probeDepth")?).unwrap();
            let receiver = v8::undefined(s);
            let depth = v8::Integer::new(s, MAX_CALLER_FRAMES as i32 - 1);
            probe.call(s, receiver.into(), &[depth.into()]).ok_or(PendingException)?;
            Ok(())
        }).expect_err("a saturated stack must fail closed");
        assert!(err.message.contains("E_CAPABILITY"), "{}", err.message);

        let err = rt.evaluate_script("__zguiShellHost.listApprovedEntries(); 'allowed'")
            .expect_err("an unverified script must fail closed");
        assert!(err.message.contains("E_CAPABILITY"), "{}", err.message);
        let err = rt.with_context(|s| {
            let global = s.get_current_context().global(s);
            let host = Local::<Object>::try_from(get_prop(s, global, "__zguiShellHost")?).unwrap();
            let list = Local::<Function>::try_from(get_prop(s, host, "listApprovedEntries")?).unwrap();
            list.call(s, host.into(), &[]).ok_or(PendingException)?;
            Ok(())
        }).expect_err("no JS caller frames must fail closed");
        assert!(err.message.contains("E_CAPABILITY"), "{}", err.message);

        drop(rt);
        assert!(bridge.shared_module_objects.borrow().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_replaces_and_consumes_serializer_without_consuming_incoming_twice() {
        let bridge = ShellHostBridge::new(
            1,
            None,
            Rc::new(RefCell::new(SharedRuntimeRegistry::new(&[]))),
            Rc::new(Cell::new(false)),
            Some(SessionHandoffSnapshot { json: r#"{"generation":0}"#.into() }),
            false,
            None,
        );
        let mut rt = JsRuntime::new(RuntimeLimits::default()).unwrap();
        rt.with_context(|s| bridge.install(s)).unwrap();
        let incoming = rt.evaluate_script(r#"
            const host = __zguiShellHost;
            const cancelOld = host.registerSessionHandoff(() => ({generation: -1}));
            host.registerSessionHandoff(() => {
                host.registerSessionHandoff(() => ({generation: 2}));
                return {generation: 1};
            });
            cancelOld();
            JSON.stringify([host.takeSessionHandoff(), host.takeSessionHandoff()]);
        "#).unwrap();
        assert_eq!(incoming, r#"[{"generation":0},null]"#);
        for expected in [r#"{"generation":1}"#, r#"{"generation":2}"#] {
            let snapshot = rt.with_context(|s| Ok(bridge.capture_handoff(s))).unwrap().unwrap();
            assert_eq!(snapshot.json, expected);
        }
        assert!(rt.with_context(|s| Ok(bridge.capture_handoff(s))).unwrap().is_none());

        rt.evaluate_script("host.registerSessionHandoff(() => 3); 'registered'").unwrap();
        drop(rt);
        let mut fresh = JsRuntime::new(RuntimeLimits::default()).unwrap();
        assert!(fresh.with_context(|s| Ok(bridge.capture_handoff(s))).unwrap().is_none());
    }
}
