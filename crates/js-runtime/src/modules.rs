use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
};

use v8::{
    Context, FixedArray, Function, Global, Local, Module, ModuleStatus, Object, PinScope, Promise,
    PromiseState, Value,
};

use crate::{
    callbacks::catch_callback,
    code_cache::{self, Container},
    rejections::observe_evaluation,
    v8_helpers::{
        JsResult, PendingException, alloc_string, new_closure, new_resolver, reject, resolve,
        set_prop, throw_error, throw_type_error,
    },
};

/// Verified ESM bytes supplied by a host-owned provider. Code caches must come
/// from trusted producers; V8 does not offer safe deserialization of untrusted caches.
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
    modules: HashMap<Rc<str>, Global<Module>>,
    script_id_to_canonical: HashMap<usize, Rc<str>>,
    script_id_to_display: HashMap<usize, Rc<str>>,
    origin_id_to_canonical: HashMap<u64, Rc<str>>,
    next_origin_id: u64,
    linking: Option<Graph>,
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
        self.modules.clear();
        self.linking = None;
        self.script_id_to_canonical.clear();
        self.script_id_to_display.clear();
        self.origin_id_to_canonical.clear();
        self.provider.replace(provider)
    }
}

#[derive(Default)]
struct Graph {
    prepared: HashMap<Rc<str>, Prepared>,
    edges: HashMap<i32, HashMap<String, Rc<str>>>,
    reuse: bool,
}

struct Prepared {
    module: Global<Module>,
    origin_id: u64,
    display: Rc<str>,
}

pub(crate) enum Input<'a> {
    Source(&'a str),
    Bytecode(Container<'a>),
    CachedSource {
        source: &'a str,
        cache: Option<&'a [u8]>,
    },
}

fn registry(s: &v8::Isolate) -> &ModuleRegistry {
    s.get_slot().expect("module registry installed")
}

fn registry_mut(s: &mut v8::Isolate) -> &mut ModuleRegistry {
    s.get_slot_mut().expect("module registry installed")
}

fn next_origin(s: &mut PinScope<'_, '_>) -> JsResult<u64> {
    let next = &mut registry_mut(s).next_origin_id;
    let value = next
        .checked_add(1)
        .ok_or_else(|| throw_error(s, "module origin IDs exhausted"))?;
    registry_mut(s).next_origin_id = value;
    Ok(value)
}

fn compile<'s>(
    s: &mut PinScope<'s, '_>,
    canonical: &str,
    input: Input<'_>,
    provider: Option<&dyn VerifiedModuleProvider>,
) -> JsResult<(Local<'s, Module>, u64, Rc<str>)> {
    let id = next_origin(s)?;
    let options = v8::PrimitiveArray::new(s, 1);
    let value = v8::BigInt::new_from_u64(s, id);
    options.set(s, 0, value.into());
    let name = match &input {
        Input::Bytecode(container) => container.name,
        _ => canonical,
    };
    let origin = code_cache::origin(s, name, Some(options.into()))?;
    let module = match input {
        Input::Source(source) => code_cache::compile_source(s, &origin, source, false)?,
        Input::Bytecode(container) => code_cache::consume(s, &origin, &container)?
            .ok_or_else(|| code_cache::cache_error(s, "V8 rejected packaged module code cache"))?,
        Input::CachedSource { source, cache } => {
            let valid = cache
                .and_then(|bytes| Container::decode(bytes).ok())
                .filter(|c| c.name == name && c.source == source);
            let consumed = match valid {
                Some(cache) => code_cache::consume(s, &origin, &cache)?,
                None => None,
            };
            if let Some(module) = consumed {
                module
            } else {
                let module = code_cache::compile_source(s, &origin, source, true)?;
                if let Some(provider) = provider {
                    v8::tc_scope!(let tc, s);
                    if let Ok(bytes) = code_cache::serialize(tc, module, name, source) {
                        provider.store_code_cache(canonical, &bytes);
                    } else if tc.has_terminated() {
                        tc.rethrow();
                        return Err(PendingException);
                    }
                }
                module
            }
        }
    };
    Ok((module, id, Rc::from(name)))
}

fn compile_dep<'s>(
    s: &mut PinScope<'s, '_>,
    canonical: &str,
    provider: &dyn VerifiedModuleProvider,
) -> JsResult<(Local<'s, Module>, u64, Rc<str>)> {
    match provider
        .load(canonical)
        .map_err(|err| throw_error(s, &err))?
    {
        VerifiedModulePayload::Source(source) => {
            compile(s, canonical, Input::Source(&source), None)
        }
        VerifiedModulePayload::Bytecode(bytes) => {
            let parsed =
                Container::decode(&bytes).map_err(|msg| code_cache::cache_error(s, msg))?;
            compile(s, canonical, Input::Bytecode(parsed), None)
        }
        VerifiedModulePayload::CachedSource { source, cache } => compile(
            s,
            canonical,
            Input::CachedSource {
                source: &source,
                cache: cache.as_deref(),
            },
            Some(provider),
        ),
    }
}

fn provider(s: &v8::Isolate) -> Option<Rc<dyn VerifiedModuleProvider>> {
    registry(s).provider.clone()
}

pub(crate) fn prepare<'s>(
    s: &mut PinScope<'s, '_>,
    canonical: &str,
    input: Input<'_>,
) -> JsResult<Local<'s, Module>> {
    let (module, id, display) = compile(s, canonical, input, None)?;
    link(s, canonical, module, id, display, true)?;
    Ok(module)
}

fn link<'s>(
    s: &mut PinScope<'s, '_>,
    canonical: &str,
    root: Local<'s, Module>,
    id: u64,
    display: Rc<str>,
    reuse: bool,
) -> JsResult<()> {
    let root_name: Rc<str> = Rc::from(canonical);
    let mut graph = Graph {
        reuse,
        ..Graph::default()
    };
    graph.prepared.insert(
        Rc::clone(&root_name),
        Prepared {
            module: Global::new(s, root),
            origin_id: id,
            display,
        },
    );
    let mut pending = VecDeque::from([root_name]);
    let provider = provider(s);
    while let Some(referrer) = pending.pop_front() {
        // Release temporary request/string handles after each module rather than
        // retaining all handles across discovery of a large graph.
        v8::scope!(let s, s);
        let module = Local::new(s, &graph.prepared[&referrer].module);
        let requests = module.get_module_requests();
        let script_id = module
            .script_id()
            .expect("compiled source module has a script ID");
        for index in 0..requests.length() {
            let request = requests
                .get(s, index)
                .and_then(|v| Local::<v8::ModuleRequest>::try_from(v).ok())
                .ok_or(PendingException)?;
            if request.get_phase() != v8::ModuleImportPhase::kEvaluation
                || request.get_import_attributes().length() != 0
            {
                return Err(throw_type_error(
                    s,
                    "unsupported static import attributes or phase",
                ));
            }
            let specifier = request.get_specifier().to_rust_string_lossy(s);
            let provider = provider.as_deref().ok_or_else(|| {
                throw_error(
                    s,
                    &format!("no verified module provider for {specifier} from {referrer}"),
                )
            })?;
            let target = provider
                .resolve(&referrer, &specifier)
                .map_err(|err| throw_error(s, &err))?;
            let target: Rc<str> = Rc::from(target);
            if !graph.prepared.contains_key(target.as_ref())
                && !(reuse && registry(s).modules.contains_key(target.as_ref()))
            {
                let (module, origin_id, display) = compile_dep(s, &target, provider)?;
                graph.prepared.insert(
                    Rc::clone(&target),
                    Prepared {
                        module: Global::new(s, module),
                        origin_id,
                        display,
                    },
                );
                pending.push_back(Rc::clone(&target));
            }
            graph
                .edges
                .entry(script_id)
                .or_default()
                .insert(specifier, target);
        }
        if s.is_execution_terminating() {
            return Err(PendingException);
        }
    }
    registry_mut(s).linking = Some(graph);
    let instantiated = root.instantiate_module(s, resolve_module_callback);
    let graph = registry_mut(s)
        .linking
        .take()
        .expect("module link graph installed");
    if instantiated != Some(true) {
        return Err(PendingException);
    }
    if reuse {
        for (canonical, prepared) in graph.prepared {
            let module = Local::new(s, &prepared.module);
            let script_id = module
                .script_id()
                .expect("linked source module has a script ID")
                as usize;
            let registry = registry_mut(s);
            registry
                .script_id_to_canonical
                .insert(script_id, Rc::clone(&canonical));
            registry
                .script_id_to_display
                .insert(script_id, prepared.display);
            registry
                .origin_id_to_canonical
                .insert(prepared.origin_id, Rc::clone(&canonical));
            registry.modules.insert(canonical, prepared.module);
        }
    }
    Ok(())
}

#[allow(unsafe_code)]
fn resolve_module_callback<'s>(
    context: Local<'s, Context>,
    specifier: Local<'s, v8::String>,
    attributes: Local<'s, FixedArray>,
    referrer: Local<'s, Module>,
) -> Option<Local<'s, Module>> {
    // SAFETY: V8 supplies the entered context and a caller handle scope for the result.
    v8::callback_scope!(unsafe s, context);
    catch_callback(s, |s| {
        if attributes.length() != 0 {
            throw_type_error(s, "unsupported import attributes");
            return None;
        }
        let name = specifier.to_rust_string_lossy(s);
        let registry = registry(s);
        let found = referrer.script_id().and_then(|id| {
            let graph = registry.linking.as_ref()?;
            let canonical = graph.edges.get(&id)?.get(&name)?;
            graph
                .prepared
                .get(canonical)
                .map(|m| &m.module)
                .or_else(|| {
                    if graph.reuse {
                        registry.modules.get(canonical)
                    } else {
                        None
                    }
                })
        });
        if let Some(module) = found {
            Some(Local::new(s, module))
        } else {
            throw_type_error(s, "static module edge is not authorized");
            None
        }
    })
    .flatten()
}

#[allow(unsafe_code)]
pub(crate) unsafe extern "C" fn import_meta(
    context: Local<'_, Context>,
    module: Local<'_, Module>,
    meta: Local<'_, Object>,
) {
    // SAFETY: V8 calls this with the current context and live module/meta handles.
    v8::callback_scope!(unsafe s, context);
    catch_callback(s, |s| {
        if let Some(name) = module
            .script_id()
            .and_then(|id| registry(s).script_id_to_display.get(&(id as usize)))
            .cloned()
            && let Ok(text) = alloc_string(s, &name)
        {
            let _ = set_prop(s, meta, "url", text.into());
        }
    });
}

pub(crate) fn evaluate<'s>(
    s: &mut PinScope<'s, '_>,
    module: Local<'s, Module>,
) -> JsResult<Local<'s, Promise>> {
    let result = module.evaluate(s).ok_or(PendingException)?;
    let promise = Local::<Promise>::try_from(result)
        .map_err(|_| throw_error(s, "V8 module evaluation did not return a promise"))?;
    observe_evaluation(s, promise);
    Ok(promise)
}

pub(crate) fn namespace<'s>(
    s: &mut PinScope<'s, '_>,
    module: Local<'s, Module>,
) -> JsResult<Local<'s, Object>> {
    Local::<Object>::try_from(module.get_module_namespace())
        .map_err(|_| throw_error(s, "V8 module did not return a namespace"))
}

pub(crate) fn dynamic_import<'s, 'i>(
    s: &mut PinScope<'s, 'i>,
    options: Local<'s, v8::Data>,
    _resource_name: Local<'s, Value>,
    specifier: Local<'s, v8::String>,
    attributes: Local<'s, FixedArray>,
) -> Option<Local<'s, Promise>> {
    catch_callback(s, |s| {
        let referrer = (|| {
            let options = Local::<FixedArray>::try_from(options).ok()?;
            let value = Local::<Value>::try_from(options.get(s, 0)?).ok()?;
            let (id, lossless) = Local::<v8::BigInt>::try_from(value).ok()?.u64_value();
            lossless
                .then(|| registry(s).origin_id_to_canonical.get(&id).cloned())
                .flatten()
        })();
        if let Some(referrer) = referrer.filter(|_| attributes.length() == 0) {
            let specifier = specifier.to_rust_string_lossy(s);
            import_module(s, &referrer, &specifier).ok()
        } else {
            let r = new_resolver(s).ok()?;
            let text = alloc_string(
                s,
                "unknown dynamic import referrer or unsupported import attributes",
            )
            .ok()?;
            let error = v8::Exception::type_error(s, text);
            reject(s, r, error).ok()?;
            Some(r.get_promise(s))
        }
    })
    .flatten()
}

/// Authorize, compile, and instantiate a verified import. Evaluation is deferred to
/// the microtask queue so authorization gates can close before any module code runs.
pub fn import_module<'s>(
    s: &mut PinScope<'s, '_>,
    referrer: &str,
    specifier: &str,
) -> JsResult<Local<'s, Promise>> {
    let r = new_resolver(s)?;
    let failure = {
        v8::tc_scope!(let tc, s);
        match prepare_import(tc, referrer, specifier) {
            Ok(module) => {
                let module = Global::new(tc, module);
                let generation = registry(tc).provider_generation;
                let run = new_closure(tc, move |s, _, mut rv| {
                    if registry(s).provider_generation != generation {
                        throw_error(s, "module provider changed before import evaluation");
                        return;
                    }
                    let module = Local::new(s, &module);
                    if let Ok(value) = evaluate_import(s, module) {
                        rv.set(value);
                    }
                })?;
                let trigger = new_resolver(tc)?;
                let ready = v8::undefined(tc);
                resolve(tc, trigger, ready.into())?;
                return trigger
                    .get_promise(tc)
                    .then(tc, run)
                    .ok_or(PendingException);
            }
            Err(_) if tc.has_terminated() => {
                tc.rethrow();
                return Err(PendingException);
            }
            Err(_) => tc.exception().ok_or(PendingException)?,
        }
    };
    reject(s, r, failure)?;
    Ok(r.get_promise(s))
}

fn prepare_import<'s>(
    s: &mut PinScope<'s, '_>,
    referrer: &str,
    specifier: &str,
) -> JsResult<Local<'s, Module>> {
    let provider = provider(s).ok_or_else(|| throw_error(s, "no verified module provider"))?;
    let canonical = provider
        .resolve(referrer, specifier)
        .map_err(|err| throw_error(s, &err))?;
    if let Some(module) = registry(s).modules.get(canonical.as_str()) {
        return Ok(Local::new(s, module));
    }
    let (module, id, display) = compile_dep(s, &canonical, provider.as_ref())?;
    link(s, &canonical, module, id, display, true)?;
    Ok(module)
}

fn evaluate_import<'s>(
    s: &mut PinScope<'s, '_>,
    module: Local<'s, Module>,
) -> JsResult<Local<'s, Value>> {
    if module.get_status() == ModuleStatus::Errored {
        s.throw_exception(module.get_exception());
        return Err(PendingException);
    }
    let evaluation = evaluate(s, module)?;
    match evaluation.state() {
        PromiseState::Fulfilled => Ok(namespace(s, module)?.into()),
        PromiseState::Rejected => {
            let error = evaluation.result(s);
            s.throw_exception(error);
            Err(PendingException)
        }
        PromiseState::Pending => {
            let namespace = namespace(s, module)?;
            let callback = Function::builder(return_callback_data)
                .data(namespace.into())
                .build(s)
                .ok_or(PendingException)?;
            Ok(evaluation.then(s, callback).ok_or(PendingException)?.into())
        }
    }
}

fn return_callback_data<'s>(
    _: &mut PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue<'s>,
) {
    rv.set(args.data());
}

/// Compile and instantiate a temporary graph, without changing the application namespace.
pub fn preflight_compile_module(
    s: &mut PinScope<'_, '_>,
    canonical: &str,
    source: &str,
) -> JsResult<()> {
    let (module, id, display) = compile(s, canonical, Input::Source(source), None)?;
    link(s, canonical, module, id, display, false)
}

pub(crate) fn link_for_compile<'s>(
    s: &mut PinScope<'s, '_>,
    name: &str,
    module: Local<'s, Module>,
) -> JsResult<()> {
    link(s, name, module, 0, Rc::from(name), false)
}

/// Return canonical verified names for live JS frames; other frames have no authority.
pub fn caller_module_names(s: &mut PinScope<'_, '_>, max_frames: usize) -> Vec<Option<String>> {
    let Some(trace) = v8::StackTrace::current_stack_trace(s, max_frames) else {
        return Vec::new();
    };
    (0..trace.get_frame_count())
        .map(|index| {
            let frame = trace.get_frame(s, index)?;
            registry(s)
                .script_id_to_canonical
                .get(&frame.get_script_id())
                .map(|name| name.to_string())
        })
        .collect()
}
