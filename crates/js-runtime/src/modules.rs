mod evaluation;
#[cfg(zgui_pgo_train)]
pub(crate) mod feedback;
mod graph;

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use ibex_compile::HostModuleMetadata;
use ibex_heap::CellKind;
use ibex_value::{HeapPtr32, Value as Raw};
use ibex_vm::{
    coerce::{self, PrimHint},
    collections::{alloc_collection, map_get, map_set},
    inspect_hooks::RawFrame,
    vm::MicrotaskJob,
};

use crate::{
    code_cache::Container,
    helpers::{
        JsResult, PendingException, get_prop, new_closure, new_resolver, reject, throw_error,
        throw_type_error,
    },
    js::{self, Function, Global, Local, Object, Promise, PromiseResolver, Scope, Value},
};

/// Verified ESM source or bytecode supplied by a host-owned provider.
/// Bytecode and advisory caches must come from trusted producers; the container digest is not a signature.
#[derive(Clone, Debug)]
pub enum VerifiedModulePayload {
    Source(String),
    Bytecode(Vec<u8>),
    CachedSource {
        source: String,
        cache: Option<Vec<u8>>,
    },
}

/// Host-controlled module authority. `resolve` is consulted even on a module cache hit.
pub trait VerifiedModuleProvider: 'static {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String>;
    fn load(&self, canonical_name: &str) -> Result<VerifiedModulePayload, String>;

    /// Advisory cache write-back, called only with new cache data from verified source.
    fn store_code_cache(&self, _canonical_name: &str, _container: &[u8]) {}
}

#[derive(Default)]
pub(crate) struct ModuleRegistry {
    provider: Option<Rc<dyn VerifiedModuleProvider>>,
    provider_generation: u64,
    pub(crate) root: Option<Global<Object>>,
    pub(crate) pending_root: Option<Global<Object>>,
    by_name: HashMap<Rc<str>, ModuleId>,
    by_frame: HashMap<u32, Rc<str>>,
    modules: Vec<Rc<Module>>,
}

impl ModuleRegistry {
    pub(crate) fn replace_provider(
        &mut self,
        provider: Rc<dyn VerifiedModuleProvider>,
        changes: usize,
    ) -> Option<Rc<dyn VerifiedModuleProvider>> {
        self.provider_generation = self
            .provider_generation
            .checked_add(changes as u64)
            .expect("module provider generations exhausted");
        self.by_name.clear();
        self.by_frame.clear();
        self.modules.clear();
        self.provider.replace(provider)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ModuleId(usize);

struct Module {
    namespace: Global<Object>,
    getters: Vec<Global<Function>>,
    driver: RefCell<Option<Global<Function>>>,
    dependencies: Vec<ModuleId>,
    metadata: HostModuleMetadata,
    evaluation: RefCell<Option<Global<PromiseResolver>>>,
}

pub(crate) enum Input<'a> {
    Source(&'a str),
    Bytecode(Container<'a>),
}

pub(crate) fn prepare(
    s: &mut Scope<'_, '_>,
    canonical: &str,
    input: Input<'_>,
) -> JsResult<ModuleId> {
    let root = graph::Prepared::compile(s, canonical, input)?;
    graph::Graph::build(s, root, graph::Mode::Runtime)?.instantiate(s)
}

pub(crate) fn compile_preflight_graph(
    s: &mut Scope<'_, '_>,
    canonical: &str,
    source: &str,
) -> JsResult<()> {
    let root = graph::Prepared::compile(s, canonical, Input::Source(source))?;
    graph::Graph::build(s, root, graph::Mode::Preflight).map(drop)
}

pub(crate) fn link_for_compile(
    s: &mut Scope<'_, '_>,
    name: &str,
    module: ibex_compile::CompiledHostModule,
) -> JsResult<()> {
    let root = graph::Prepared::new(name, name, module);
    graph::Graph::build(s, root, graph::Mode::Preflight).map(drop)
}

pub(crate) fn evaluate<'s>(
    s: &mut Scope<'s, '_>,
    module: ModuleId,
) -> JsResult<Local<'s, Promise>> {
    evaluation::evaluate(s, module)
}

pub(crate) fn namespace<'s>(
    s: &mut Scope<'s, '_>,
    module: ModuleId,
) -> JsResult<Local<'s, Object>> {
    let namespace = s
        .state
        .modules
        .borrow()
        .modules
        .get(module.0)
        .map(|m| m.namespace.clone());
    let namespace = namespace.ok_or_else(|| throw_error(s, "module is no longer linked"))?;
    Ok(Local::new(s, &namespace))
}

/// Authorize and link a verified import, then defer evaluation until a checkpoint.
pub fn import_module<'s>(
    s: &mut Scope<'s, '_>,
    referrer: &str,
    specifier: &str,
) -> JsResult<Local<'s, Promise>> {
    import_request(s, |s| prepare_import(s, referrer, specifier))
}

fn import_request<'s>(
    s: &mut Scope<'s, '_>,
    prepare: impl FnOnce(&mut Scope<'s, '_>) -> JsResult<ModuleId>,
) -> JsResult<Local<'s, Promise>> {
    let resolver = new_resolver(s)?;
    let promise = resolver.get_promise(s);
    let failure = {
        let tc = &mut s.catch_scope();
        match prepare(tc).and_then(|module| enqueue_import(tc, module, promise)) {
            Ok(()) => return Ok(promise),
            Err(_) if tc.has_terminated() => {
                tc.rethrow();
                return Err(PendingException);
            }
            Err(_) => tc.exception().ok_or(PendingException)?,
        }
    };
    reject(s, resolver, failure)?;
    Ok(promise)
}

fn enqueue_import(
    s: &mut Scope<'_, '_>,
    module: ModuleId,
    promise: Local<'_, Promise>,
) -> JsResult<()> {
    let generation = s.state.modules.borrow().provider_generation;
    let run = new_closure(s, move |s, _, mut out| {
        if s.state.modules.borrow().provider_generation != generation {
            throw_error(s, "module provider changed before import evaluation");
        } else if let Ok(value) = evaluation::evaluate_import(s, module) {
            out.set(value);
        }
    })?;
    let callback = run.raw(s);
    let child = promise
        .raw(s)
        .as_ptr()
        .expect("import promise is an object");
    s.vm.enqueue_microtask(MicrotaskJob {
        callback,
        arg: Raw::UNDEFINED,
        child,
        is_reject: false,
    })
    .map_err(|_| s.oom())
}

fn prepare_import(s: &mut Scope<'_, '_>, referrer: &str, specifier: &str) -> JsResult<ModuleId> {
    let provider = s.state.modules.borrow().provider.clone();
    let provider = provider.ok_or_else(|| throw_error(s, "no verified module provider"))?;
    let canonical = provider
        .resolve(referrer, specifier)
        .map_err(|err| throw_error(s, &err))?;
    if let Some(&module) = s.state.modules.borrow().by_name.get(canonical.as_str()) {
        return Ok(module);
    }
    let root = graph::Prepared::load(s, &canonical, provider.as_ref())?;
    graph::Graph::build(s, root, graph::Mode::Runtime)?.instantiate(s)
}

fn dynamic_import<'s>(
    s: &mut Scope<'s, '_>,
    canonical: Rc<str>,
    generation: u64,
) -> JsResult<Local<'s, Function>> {
    new_closure(s, move |s, args, mut out| {
        if args.get(2).is_true() {
            if let Ok(resolver) = new_resolver(s)
                && reject(s, resolver, args.get(0)).is_ok()
            {
                out.set(resolver.get_promise(s).into());
            }
            return;
        }
        let imported = import_request(s, |s| {
            let specifier = module_specifier(s, args.get(0))?;
            validate_import_options(s, args.get(1))?;
            if s.state.modules.borrow().provider_generation != generation {
                return Err(throw_type_error(s, "unknown dynamic import referrer"));
            }
            prepare_import(s, &canonical, &specifier)
        });
        if let Ok(promise) = imported {
            out.set(promise.into());
        }
    })
}

fn module_specifier(s: &mut Scope<'_, '_>, value: Local<'_, Value>) -> JsResult<String> {
    let primitive =
        coerce::to_primitive(s.vm, value.raw(s), PrimHint::String).map_err(|err| s.error(err))?;
    let text = coerce::to_string_val(s.vm, primitive).map_err(|err| s.error(err))?;
    // The authority interface takes Rust UTF-8. A malformed UTF-16 string must
    // not alias a distinct, authorized name containing a literal replacement character.
    if text.contains(char::REPLACEMENT_CHARACTER) && primitive.is_string() {
        let value: Local<js::String> = s.bind(primitive);
        if char::decode_utf16(value.to_utf16(s)).any(|unit| unit.is_err()) {
            return Err(throw_type_error(s, "module specifier must be Unicode"));
        }
    }
    Ok(text)
}

fn validate_import_options<'s>(s: &mut Scope<'s, '_>, options: Local<'s, Value>) -> JsResult<()> {
    if options.is_undefined() {
        return Ok(());
    }
    let options = Local::<Object>::try_from(options)
        .map_err(|_| throw_type_error(s, "dynamic import options must be an object"))?;
    let attrs = get_prop(s, options, "with")?;
    if attrs.is_undefined() {
        return Ok(());
    }
    let attrs = Local::<Object>::try_from(attrs)
        .map_err(|_| throw_type_error(s, "dynamic import attributes must be an object"))?;
    let keys = attrs.own_keys(s).ok_or(PendingException)?;
    if keys.length(s) != 0 {
        return Err(throw_type_error(s, "unsupported dynamic import attributes"));
    }
    Ok(())
}

/// Return canonical verified names for live JavaScript frames, innermost first.
/// Other frames have no module authority, regardless of their diagnostic filename.
pub fn caller_module_names(s: &mut Scope<'_, '_>, max_frames: usize) -> Vec<Option<String>> {
    if max_frames == 0 {
        return Vec::new();
    }
    let mut frames: Vec<RawFrame> = Vec::new();
    s.vm.capture_raw_stack(&mut frames);
    let registry = s.state.modules.borrow();
    frames
        .into_iter()
        .rev()
        .take(max_frames)
        .map(|f| {
            registry
                .by_frame
                .get(&f.mod_id)
                .map(|name| name.to_string())
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) enum ModuleObject {
    Namespace,
    BytecodeError,
}

impl ModuleObject {
    fn marker(self) -> Raw {
        // Other engine users of the host slot map encode their records as arrays.
        match self {
            Self::Namespace => Raw::TRUE,
            Self::BytecodeError => Raw::FALSE,
        }
    }

    pub(crate) fn mark(self, s: &mut Scope<'_, '_>, value: Local<'_, Value>) -> JsResult<()> {
        if s.vm.roots.host_slots.is_null() {
            let proto = s.vm.roots.intrinsics.weakmap_proto;
            s.vm.roots.host_slots =
                alloc_collection(s.vm, CellKind::WeakMap, proto).map_err(|_| s.oom())?;
        }
        let map = s.vm.roots.host_slots;
        let key = value.raw(s);
        map_set(s.vm, map, key, self.marker(), true).map_err(|_| s.oom())
    }

    pub(crate) fn contains(self, s: &Scope<'_, '_>, value: Raw) -> bool {
        let map = s.vm.roots.host_slots;
        value.is_object() && !map.is_null() && map_get(s.vm, map, value) == Some(self.marker())
    }
}

pub(crate) fn is_namespace(s: &Scope<'_, '_>, value: Raw) -> bool {
    ModuleObject::Namespace.contains(s, value)
}

fn attach(
    s: &mut Scope<'_, '_>,
    promise: Local<'_, Promise>,
    fulfilled: Local<'_, Function>,
    rejected: Local<'_, Function>,
) -> JsResult<()> {
    let p = promise
        .raw(s)
        .as_ptr()
        .expect("Promise has an object pointer");
    let f = fulfilled.raw(s);
    let r = rejected.raw(s);
    ibex_vm::promise::perform_promise_then(s.vm, p, f, r, HeapPtr32::NULL).map_err(|_| s.oom())
}
