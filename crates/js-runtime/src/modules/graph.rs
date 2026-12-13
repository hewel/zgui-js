use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use ibex_compile::{CompiledHostModule, HostExport, HostModuleMetadata};
use ibex_heap::ElementsKind;
use ibex_value::{HeapPtr32, Value as Raw};
use ibex_vm::{
    array::{alloc_array, array_get, array_set},
    descriptor::{alloc_accessor_pair, prevent_extensions},
    modules_rt::ModuleInput,
    object::{alloc_object_with_proto, put_own_prop_with_attrs},
    shape::{PROP_ACCESSOR, PROP_ENUMERABLE},
    symbol::SYM_TO_STRING_TAG,
};

use crate::{
    VerifiedModulePayload, VerifiedModuleProvider,
    code_cache::{self, ConsumeError, Container},
    helpers::{
        JsResult, PendingException, alloc_string, set_prop, throw_error, throw_syntax_error,
    },
    js::{Function, Global, Local, Object, Scope, compilation_checkpoint},
};

use super::{Input, Module, ModuleId, ModuleObject, ModuleRegistry, dynamic_import};

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Runtime,
    Preflight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum LinkId {
    New(usize),
    Existing(ModuleId),
}

impl LinkId {
    fn registered(self, base: usize) -> ModuleId {
        match self {
            Self::New(index) => ModuleId(base + index),
            Self::Existing(id) => id,
        }
    }
}

pub(super) struct Prepared {
    canonical: Rc<str>,
    display: Rc<str>,
    compiled: CompiledHostModule,
    dependencies: Vec<LinkId>,
}

impl Prepared {
    pub(super) fn new(canonical: &str, display: &str, compiled: CompiledHostModule) -> Self {
        let canonical: Rc<str> = Rc::from(canonical);
        let display = if canonical.as_ref() == display {
            canonical.clone()
        } else {
            Rc::from(display)
        };
        Self {
            canonical,
            display,
            compiled,
            dependencies: Vec::new(),
        }
    }

    pub(super) fn compile(
        s: &mut Scope<'_, '_>,
        canonical: &str,
        input: Input<'_>,
    ) -> JsResult<Self> {
        let (display, compiled) = match input {
            Input::Source(source) => (canonical, code_cache::compile_source(s, canonical, source)?),
            Input::Bytecode(container) => {
                let compiled = container.consume(s).map_err(|err| match err {
                    ConsumeError::Invalid(msg) => code_cache::cache_error(s, msg),
                    ConsumeError::Interrupted => PendingException,
                })?;
                (container.name, compiled)
            }
        };
        Ok(Self::new(canonical, display, compiled))
    }

    pub(super) fn load(
        s: &mut Scope<'_, '_>,
        canonical: &str,
        provider: &dyn VerifiedModuleProvider,
    ) -> JsResult<Self> {
        match provider
            .load(canonical)
            .map_err(|err| throw_error(s, &err))?
        {
            VerifiedModulePayload::Source(source) => {
                Self::compile(s, canonical, Input::Source(&source))
            }
            VerifiedModulePayload::Bytecode(bytes) => {
                let container =
                    Container::decode(&bytes).map_err(|msg| code_cache::cache_error(s, msg))?;
                Self::compile(s, canonical, Input::Bytecode(container))
            }
            VerifiedModulePayload::CachedSource { source, cache } => {
                let cached = cache
                    .as_deref()
                    .and_then(|bytes| Container::decode(bytes).ok())
                    .filter(|c| c.name == canonical && c.source == source)
                    .map(|c| c.consume(s));
                let compiled = match cached {
                    Some(Ok(compiled)) => compiled,
                    Some(Err(ConsumeError::Interrupted)) => return Err(PendingException),
                    None | Some(Err(ConsumeError::Invalid(_))) => {
                        let compiled = code_cache::compile_source(s, canonical, &source)?;
                        if let Ok(bytes) = code_cache::serialize(&compiled, canonical, &source) {
                            provider.store_code_cache(canonical, &bytes);
                        }
                        compiled
                    }
                };
                Ok(Self::new(canonical, canonical, compiled))
            }
        }
    }
}

pub(super) struct Graph {
    nodes: Vec<Prepared>,
}

impl Graph {
    pub(super) fn build(s: &mut Scope<'_, '_>, root: Prepared, mode: Mode) -> JsResult<Self> {
        let mut graph_bytes = root.compiled.bytecode.as_bytes().len();
        s.vm.check_code_capacity(graph_bytes)
            .map_err(|_| PendingException)?;
        let mut names = HashMap::from([(root.canonical.clone(), LinkId::New(0))]);
        let mut nodes = vec![root];
        let provider = s.state.modules.borrow().provider.clone();
        let mut next = 0;
        while next < nodes.len() {
            let mut links = Vec::with_capacity(nodes[next].compiled.metadata.requests.len());
            for i in 0..nodes[next].compiled.metadata.requests.len() {
                let node = &nodes[next];
                let specifier = &node.compiled.metadata.requests[i];
                let provider = provider.as_deref().ok_or_else(|| {
                    throw_error(
                        s,
                        &format!(
                            "no verified module provider for {specifier} from {}",
                            node.canonical,
                        ),
                    )
                })?;
                let target = provider
                    .resolve(&node.canonical, specifier)
                    .map_err(|err| throw_error(s, &err))?;
                let link = if let Some(&link) = names.get(target.as_str()) {
                    link
                } else {
                    let cached = match mode {
                        Mode::Preflight => None,
                        Mode::Runtime => s
                            .state
                            .modules
                            .borrow()
                            .by_name
                            .get(target.as_str())
                            .copied(),
                    };
                    if let Some(id) = cached {
                        LinkId::Existing(id)
                    } else {
                        let node = Prepared::load(s, &target, provider)?;
                        graph_bytes =
                            graph_bytes.saturating_add(node.compiled.bytecode.as_bytes().len());
                        s.vm.check_code_capacity(graph_bytes)
                            .map_err(|_| PendingException)?;
                        let link = LinkId::New(nodes.len());
                        names.insert(node.canonical.clone(), link);
                        nodes.push(node);
                        link
                    }
                };
                links.push(link);
            }
            nodes[next].dependencies = links;
            next += 1;
            compilation_checkpoint(s.vm)?;
        }
        let validation = {
            let registry = s.state.modules.borrow();
            Linker {
                nodes: &nodes,
                registry: &registry,
            }
            .validate()
        };
        validation.map_err(|msg| throw_syntax_error(s, &msg))?;
        Ok(Self { nodes })
    }

    pub(super) fn instantiate(self, s: &mut Scope<'_, '_>) -> JsResult<ModuleId> {
        let (exposed, base, generation) = {
            let registry = s.state.modules.borrow();
            let linker = Linker {
                nodes: &self.nodes,
                registry: &registry,
            };
            let exports = (0..self.nodes.len())
                .map(|i| linker.namespace_exports(LinkId::New(i)))
                .collect::<Vec<_>>();
            (
                exports,
                registry.modules.len(),
                registry.provider_generation,
            )
        };
        let mut namespaces = Vec::with_capacity(self.nodes.len());
        for exports in &exposed {
            let s = &mut s.child();
            let namespace = null_object(s, exports.len().saturating_add(1))?;
            ModuleObject::Namespace.mark(s, namespace.into())?;
            namespaces.push(Global::new(s, namespace));
        }
        let mut pending = Vec::with_capacity(self.nodes.len());
        for (node, namespace) in self.nodes.into_iter().zip(&namespaces) {
            let s = &mut s.child();
            let metadata = node.compiled.metadata;
            let getter_count = metadata
                .exports
                .iter()
                .filter(|e| matches!(e, HostExport::Local { .. }))
                .count();
            let getter_array = array(s, getter_count)?;
            let env = array(s, metadata.requests.len() + 3)?;
            set_index(s, env, 0, getter_array.raw(s))?;
            for (i, &dep) in node.dependencies.iter().enumerate() {
                let raw = match dep {
                    LinkId::New(dep) => namespaces[dep].raw(s),
                    LinkId::Existing(dep) => {
                        s.state.modules.borrow().modules[dep.0].namespace.raw(s)
                    }
                };
                set_index(s, env, i + 1, raw)?;
            }
            let meta = null_object(s, 1)?;
            let url = alloc_string(s, &node.display)?;
            set_prop(s, meta, "url", url.into())?;
            set_index(s, env, metadata.requests.len() + 1, meta.raw(s))?;
            let import = dynamic_import(s, node.canonical.clone(), generation)?;
            set_index(s, env, metadata.requests.len() + 2, import.raw(s))?;
            let (vm_id, entry) =
                s.vm.load_entry_closure(ModuleInput::Verified(node.compiled.bytecode))
                    .map_err(|err| code_cache::cache_error(s, &err.to_string()))?;
            #[cfg(zgui_aot)]
            crate::aot::bind(s.vm, vm_id).map_err(|err| code_cache::cache_error(s, &err))?;
            let arg = env.raw(s);
            let result = s.vm.call_value(entry, Raw::UNDEFINED, &[arg]);
            let result = s.result(result)?;
            let driver = Local::<Function>::try_from(result).map_err(|_| {
                code_cache::cache_error(s, "Ibex module factory did not return a body closure")
            })?;
            let driver = Global::new(s, driver);
            let mut getters = Vec::with_capacity(getter_count);
            for i in 0..getter_count {
                let ptr = getter_array
                    .raw(s)
                    .as_ptr()
                    .expect("factory getters array is an object");
                let raw = array_get(s.vm, ptr, i);
                let getter = s.local(raw);
                let getter = Local::<Function>::try_from(getter).map_err(|_| {
                    code_cache::cache_error(
                        s,
                        "Ibex module factory did not create its export getter",
                    )
                })?;
                getters.push(Global::new(s, getter));
            }
            let module = Rc::new(Module {
                namespace: namespace.clone(),
                getters,
                driver: RefCell::new(Some(driver)),
                dependencies: node
                    .dependencies
                    .into_iter()
                    .map(|id| id.registered(base))
                    .collect(),
                metadata,
                evaluation: RefCell::new(None),
            });
            pending.push((node.canonical, vm_id, module));
        }

        // All environments and hoisted declarations now exist. Bind the final namespaces
        // directly to their defining getters (including re-exports through a cycle).
        for ((_, _, module), exports) in pending.iter().zip(exposed) {
            let s = &mut s.child();
            for (name, binding) in exports {
                let s = &mut s.child();
                let target = match binding.module() {
                    LinkId::New(i) => pending[i].2.clone(),
                    LinkId::Existing(id) => s.state.modules.borrow().modules[id.0].clone(),
                };
                let atom = s.vm.roots.atoms.intern(&name);
                let (value, attrs) = match binding {
                    ExportBinding::Local { getter, .. } => {
                        let getter = target.getters[getter].raw(s);
                        let pair = alloc_accessor_pair(s.vm, getter, Raw::UNDEFINED)
                            .map_err(|_| s.oom())?;
                        (pair, PROP_ENUMERABLE | PROP_ACCESSOR)
                    }
                    ExportBinding::Namespace(_) => (target.namespace.raw(s), PROP_ENUMERABLE),
                };
                define(s, &module.namespace, atom, value, attrs)?;
            }
            let tag = alloc_string(s, "Module")?;
            let atom = s.vm.roots.atoms.intern_symbol(SYM_TO_STRING_TAG);
            define(s, &module.namespace, atom, tag.raw(s), 0)?;
            let ptr = module
                .namespace
                .raw(s)
                .as_ptr()
                .expect("namespace is an object");
            prevent_extensions(s.vm, ptr);
        }

        let mut registry = s.state.modules.borrow_mut();
        for (canonical, vm_id, module) in pending {
            let id = ModuleId(registry.modules.len());
            registry.by_name.insert(canonical.clone(), id);
            registry.by_frame.insert(vm_id, canonical);
            registry.modules.push(module);
        }
        Ok(ModuleId(base))
    }
}

fn define(
    s: &mut Scope<'_, '_>,
    namespace: &Global<Object>,
    atom: u32,
    val: Raw,
    attrs: u8,
) -> JsResult<()> {
    let ptr = namespace.raw(s).as_ptr().expect("namespace is an object");
    put_own_prop_with_attrs(s.vm, ptr, atom, val, attrs).map_err(|_| s.oom())
}

fn null_object<'s>(s: &mut Scope<'s, '_>, slots: usize) -> JsResult<Local<'s, Object>> {
    let capacity = u16::try_from(slots).map_err(|_| throw_error(s, "too many module exports"))?;
    let ptr = alloc_object_with_proto(s.vm, HeapPtr32::NULL, capacity).map_err(|_| s.oom())?;
    Ok(s.bind(Raw::from_object(ptr)))
}

fn array<'s>(s: &mut Scope<'s, '_>, cap: usize) -> JsResult<Local<'s, Object>> {
    let ptr = alloc_array(s.vm, cap, ElementsKind::PackedValues).map_err(|_| s.oom())?;
    Ok(s.bind(Raw::from_object(ptr)))
}

fn set_index(
    s: &mut Scope<'_, '_>,
    array: Local<'_, Object>,
    index: usize,
    value: Raw,
) -> JsResult<()> {
    let ptr = array
        .raw(s)
        .as_ptr()
        .expect("module environment is an array");
    array_set(s.vm, ptr, index, value).map_err(|_| s.oom())
}

struct Linker<'a> {
    nodes: &'a [Prepared],
    registry: &'a ModuleRegistry,
}

#[derive(Clone, Copy)]
enum ExportBinding {
    Local { module: LinkId, getter: usize },
    Namespace(LinkId),
}

impl ExportBinding {
    fn module(self) -> LinkId {
        match self {
            Self::Local { module, .. } | Self::Namespace(module) => module,
        }
    }
}

impl Linker<'_> {
    fn metadata(&self, id: LinkId) -> &HostModuleMetadata {
        match id {
            LinkId::New(i) => &self.nodes[i].compiled.metadata,
            LinkId::Existing(id) => &self.registry.modules[id.0].metadata,
        }
    }

    fn dependency(&self, id: LinkId, index: usize) -> LinkId {
        match id {
            LinkId::New(i) => self.nodes[i].dependencies[index],
            LinkId::Existing(id) => {
                LinkId::Existing(self.registry.modules[id.0].dependencies[index])
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        for (index, node) in self.nodes.iter().enumerate() {
            let id = LinkId::New(index);
            let meta = &node.compiled.metadata;
            let indirects = meta.exports.iter().filter_map(|export| match export {
                HostExport::Indirect {
                    dependency, target, ..
                } => Some((*dependency, target)),
                _ => None,
            });
            for (dep, imported) in meta
                .imports
                .iter()
                .map(|(dep, name)| (*dep, name))
                .chain(indirects)
            {
                match self.resolve(self.dependency(id, dep), imported) {
                    Ok(Some(_)) => (),
                    Ok(None) => {
                        return Err(format!(
                            "module {:?} does not provide an export named {imported:?} (imported by {})",
                            meta.requests[dep], node.display
                        ));
                    }
                    Err(()) => {
                        return Err(format!(
                            "module {:?} has an ambiguous export named {imported:?} (imported by {})",
                            meta.requests[dep], node.display
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve<'a>(&'a self, id: LinkId, name: &'a str) -> Result<Option<ExportBinding>, ()> {
        let mut pending = vec![(id, name)];
        let mut seen = HashSet::new();
        let mut found = None;
        while let Some((id, name)) = pending.pop() {
            if !seen.insert((id, name)) {
                continue;
            }
            let meta = self.metadata(id);
            let explicit = meta
                .exports
                .binary_search_by(|e| e.name().encode_utf16().cmp(name.encode_utf16()))
                .ok()
                .map(|index| &meta.exports[index]);
            let (candidate, identity) = match explicit {
                Some(HostExport::Local {
                    getter, binding, ..
                }) => (
                    ExportBinding::Local {
                        module: id,
                        getter: *getter,
                    },
                    Some(binding.as_str()),
                ),
                Some(HostExport::Namespace { dependency, .. }) => (
                    ExportBinding::Namespace(self.dependency(id, *dependency)),
                    None,
                ),
                Some(HostExport::Indirect {
                    dependency, target, ..
                }) => {
                    pending.push((self.dependency(id, *dependency), target));
                    continue;
                }
                None => {
                    if name != "default" {
                        pending.extend(
                            meta.stars
                                .iter()
                                .map(|&dep| (self.dependency(id, dep), name)),
                        );
                    }
                    continue;
                }
            };
            let key = (candidate.module(), identity);
            match found {
                Some((old, _)) if old != key => return Err(()),
                Some(_) => (),
                None => found = Some((key, candidate)),
            }
        }
        Ok(found.map(|(_, binding)| binding))
    }

    fn namespace_exports(&self, root: LinkId) -> Vec<(String, ExportBinding)> {
        let mut names = HashSet::new();
        let mut seen = HashSet::new();
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let meta = self.metadata(id);
            names.extend(
                meta.exports
                    .iter()
                    .map(HostExport::name)
                    .filter(|&name| name != "default" || id == root),
            );
            pending.extend(meta.stars.iter().map(|&dep| self.dependency(id, dep)));
        }
        let mut bindings = names
            .into_iter()
            .filter_map(|name| {
                self.resolve(root, name)
                    .ok()
                    .flatten()
                    .map(|binding| (name.to_owned(), binding))
            })
            .collect::<Vec<_>>();
        bindings.sort_unstable_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        bindings
    }
}
