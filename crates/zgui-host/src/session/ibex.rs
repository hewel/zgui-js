//! Single-window source-package experiment. All UI operations still use the session's
//! native BridgeGroup; an Ibex session never creates a V8 isolate or evaluates a V8 cache.
use std::{
    error::Error,
    rc::Rc,
    time::{Duration, Instant},
};

use ibex_compile::{CompileOptions, compile_module_with_exports};
use ibex_value::{HostCap, Value};
use ibex_vm::{Vm, VmConfig, make_host_cap_fn, object, promise, proxy};
use js_runtime::{Diagnostic, DiagnosticKind, RuntimeLimits};
use serde_json::Value as Json;
use ui_bridge::ibex::Port;

use super::{
    Result, RuntimeTelemetry, Session, SessionModule, SessionPolicy, Startup, sample_process_memory,
};
use crate::package::{EntryPayload, HOST_API_VERSION};

type Js<T> = std::result::Result<T, Box<dyn Error>>;

pub(super) fn validate(
    startup: &Startup,
    module: &SessionModule,
    policy: &SessionPolicy,
) -> Result<()> {
    if !matches!(startup, Startup::Primary { .. }) || policy.extension_overlay.is_some() {
        return Err("Ibex requires a single primary window without overlays".into());
    }
    if let Some(package) = module.as_package() {
        let manifest = &package.manifest;
        if package.is_bytecode() || !manifest.chunks.is_empty() || !manifest.workers.is_empty() {
            return Err(
                "Ibex needs a single source module, without V8 bytecode, chunks or workers".into(),
            );
        }
        if !manifest.capabilities.is_empty() {
            return Err(
                "the experimental Ibex UI bridge does not grant host service capabilities".into(),
            );
        }
    }
    Ok(())
}

// Values can move on every allocation. Keep handle indices, never raw pointers, between entries.
pub(super) struct Engine {
    vm: Vm,
    port: Rc<Port>,
    root: usize,
    dispatch: usize,
    retire: usize,
    namespace: usize,
    disposer: Option<usize>,
    limits: RuntimeLimits,
    longest: Duration,
    peak: u64,
}

fn global(vm: &mut Vm, key: &str) -> Js<usize> {
    let value = vm.get_global(key);
    let handle = vm.push_root(value);
    if value == Value::UNDEFINED || !vm.delete_global(key) {
        return Err(format!("cannot take Ibex bridge handle {key}").into());
    }
    Ok(handle)
}

fn evaluate(vm: &mut Vm, filename: &str, source: &str) -> Js<Value> {
    let module = compile_module_with_exports(
        source,
        &CompileOptions {
            filename: filename.to_owned(),
            ..CompileOptions::default()
        },
    )?;
    Ok(vm.run_module(module)?)
}

fn install(vm: &mut Vm, port: Rc<Port>) -> Js<()> {
    ibex_web_core::install(vm)?;
    vm.host_cap_handler = Some(Box::new(move |vm, _, args| {
        let [request] = args else {
            return Err(vm.make_type_error("expected a bridge operation"));
        };
        let json = vm.format_value(*request);
        let params = serde_json::from_str::<Vec<Json>>(&json)
            .map_err(|error| vm.make_type_error(&error.to_string()))?;
        let result = port
            .call(&params)
            .map_err(|error| vm.make_type_error(&error))?;
        vm.alloc_str(&result.to_string())
            .map(Value::from_string)
            .map_err(|_| Value::UNDEFINED)
    }));
    let transport =
        make_host_cap_fn(vm, "__zguiOp", HostCap(1)).map_err(|_| "Ibex host allocation failed")?;
    vm.set_global("__zguiOp", transport)?;
    evaluate(vm, "zgui:ibex", include_str!("ibex.js"))?;
    if !vm.delete_global("__zguiOp") {
        return Err("Ibex native transport could not be hidden".into());
    }
    Ok(())
}

impl Engine {
    pub(super) fn load(
        session: &Rc<Session>,
        bridge: Rc<ui_bridge::UiBridge>,
        limits: RuntimeLimits,
    ) -> Result<Self> {
        let weak = Rc::downgrade(session);
        let dispatch = Rc::new(move |id, payload| {
            let owner = weak.upgrade().ok_or("retired Ibex session")?;
            match owner.ibex_turn(|engine| engine.event(id, payload)) {
                Ok(result) => Ok(result),
                Err(error) => {
                    let message = error.to_string();
                    owner.record_fault(error);
                    Err(message)
                }
            }
        });
        let port = Rc::new(Port::new(bridge, dispatch));
        let EntryPayload::Source(source) = session.module.take_or_load_entry()? else {
            return Err("Ibex cannot execute V8 bytecode".into());
        };
        let started = Instant::now();
        let deadline = session.deadline(started + limits.bootstrap_timeout);
        let result = session.bridges.run((), |_| -> Js<Self> {
            let mut vm = Vm::new(VmConfig {
                max_heap_bytes: limits.memory_limit_bytes,
                host_env: session
                    .policy
                    .environment
                    .as_ref()
                    .map(|env| env.ibex_env())
                    .unwrap_or_default(),
                ..VmConfig::default()
            })?;
            // stdout carries the preview worker's control protocol, never application logs.
            vm.host_env_mut().console =
                Some(ibex_vm::HostConsole::new(|_, line| eprintln!("{line}")));
            vm.set_deadline(Some(deadline));
            install(&mut vm, Rc::clone(&port))?;
            let root = global(&mut vm, "mountRoot")?;
            let dispatch = global(&mut vm, "__zguiDispatch")?;
            let retire = global(&mut vm, "__zguiRetire")?;
            let namespace = evaluate(&mut vm, session.module.name(), &source)?;
            let namespace = vm.push_root(namespace);
            let mut engine = Self {
                vm,
                port,
                root,
                dispatch,
                retire,
                namespace,
                disposer: None,
                limits,
                longest: Duration::ZERO,
                peak: 0,
            };
            if engine.export("hostApiVersion")?.as_f64() != Some(f64::from(HOST_API_VERSION)) {
                return Err("invalid module hostApiVersion".into());
            }
            engine.checkpoint()?;
            Ok(engine)
        });
        let mut engine = result.map_err(|e| diagnostic("bootstrap", deadline, e))?;
        engine
            .complete(started, deadline)
            .map_err(|e| diagnostic("bootstrap", deadline, e))?;
        Ok(engine)
    }

    fn export(&mut self, name: &str) -> Js<Value> {
        let atom = self.vm.roots.atoms.intern(name);
        let ns = self.vm.root_at(self.namespace);
        Ok(object::get_prop_result(&mut self.vm, ns, atom, None)
            .map_err(|e| self.vm.inspect_thrown(e).format_with_stack())?)
    }

    fn call(&mut self, function: Value, args: &[Value]) -> Js<Value> {
        Ok(self
            .vm
            .call_value(function, Value::UNDEFINED, args)
            .map_err(|e| self.vm.inspect_thrown(e).format_with_stack())?)
    }

    pub(super) fn mount(&mut self) -> Js<()> {
        let function = self.export("mount")?;
        let disposer = self.call(function, &[self.vm.root_at(self.root)])?;
        if !proxy::is_callable(&self.vm, disposer) {
            return Err("module mount must return a disposer function".into());
        }
        self.disposer = Some(self.vm.push_root(disposer));
        Ok(())
    }

    pub(super) fn invoke(&mut self, name: &str) -> Js<()> {
        let export = self.export(name)?;
        self.call(export, &[])?;
        Ok(())
    }

    fn event(&mut self, id: u32, payload: Json) -> Js<Json> {
        let data = self.string(&payload.to_string())?;
        let result = self.call(
            self.vm.root_at(self.dispatch),
            &[Value::from_f64(f64::from(id)), data],
        )?;
        Ok(serde_json::from_str(&self.vm.format_value(result))?)
    }

    fn string(&mut self, text: &str) -> Js<Value> {
        Ok(Value::from_string(
            self.vm
                .alloc_str(text)
                .map_err(|_| "Ibex string allocation failed")?,
        ))
    }

    fn checkpoint(&mut self) -> Js<()> {
        match promise::drain_microtasks(&mut self.vm) {
            Err(ibex_vm::VmError::Thrown(_)) => {
                return Err(self
                    .vm
                    .inspect_pending_exception()
                    .format_with_stack()
                    .into());
            }
            other => other?,
        }
        let (rejections, dropped) = self.vm.take_unhandled_rejections();
        if !rejections.is_empty() || dropped != 0 {
            return Err(format!(
                "unhandled Ibex promise rejections: {}",
                rejections.len() + dropped
            )
            .into());
        }
        Ok(())
    }

    fn complete(&mut self, started: Instant, deadline: Instant) -> Js<()> {
        // BridgeGroup commits detachments only at the outer turn boundary.
        let ids = self.port.retire();
        if !ids.is_empty() {
            let batch = self.string(&serde_json::to_string(&ids)?)?;
            self.call(self.vm.root_at(self.retire), &[batch])?;
        }
        self.longest = self.longest.max(started.elapsed());
        self.peak = self.peak.max(self.vm.heap.charged_bytes() as u64);
        if self.vm.timed_out() || Instant::now() >= deadline {
            return Err("Ibex entry exceeded its wall deadline".into());
        }
        self.vm.set_deadline(None);
        Ok(())
    }

    fn turn<T>(
        &mut self,
        session: &Session,
        phase: &'static str,
        budget: Duration,
        action: impl FnOnce(&mut Self) -> Js<T>,
    ) -> std::result::Result<T, Diagnostic> {
        let started = Instant::now();
        let deadline = session.deadline(started + budget);
        self.vm.set_deadline(Some(deadline));
        let result = session.bridges.run((), |_| -> Js<T> {
            let value = action(self)?;
            self.checkpoint()?;
            Ok(value)
        });
        result
            .and_then(|value| {
                self.complete(started, deadline)?;
                Ok(value)
            })
            .map_err(|e| diagnostic(phase, deadline, e))
    }

    pub(super) fn callback_count(&self) -> usize {
        self.port.callback_count()
    }

    pub(super) fn telemetry(&self) -> RuntimeTelemetry {
        let live = self.vm.heap.charged_bytes() as u64;
        RuntimeTelemetry {
            max_entry_duration: self.longest,
            js_heap_bytes: self.peak.max(live),
            js_heap_live_bytes: live,
            js_memory_limit_bytes: self.limits.memory_limit_bytes,
            // Ibex limits register slots and call frames, not V8 native stack bytes.
            ..RuntimeTelemetry::default()
        }
    }

    pub(super) fn dispose(
        &mut self,
        session: &Session,
        collect: bool,
    ) -> (RuntimeTelemetry, Option<Diagnostic>) {
        let mut snapshot = self.telemetry();
        snapshot.process_memory = sample_process_memory();
        if collect && self.vm.collect_major().is_ok() {
            snapshot.js_heap_live_bytes = self.vm.heap.charged_bytes() as u64;
        }
        let error = self.disposer.take().and_then(|index| {
            self.turn(session, "cleanup", self.limits.cleanup_timeout, |engine| {
                engine.call(engine.vm.root_at(index), &[])?;
                Ok(())
            })
            .err()
        });
        self.vm.pop_roots(self.root);
        if collect && let Err(e) = self.vm.collect_major() {
            return (
                snapshot,
                Some(
                    error.unwrap_or_else(|| {
                        failure("cleanup", DiagnosticKind::Engine, e.to_string())
                    }),
                ),
            );
        }
        snapshot.max_entry_duration = self.longest;
        snapshot.js_heap_post_dispose_bytes = self.vm.heap.charged_bytes() as u64;
        (snapshot, error)
    }
}

fn failure(phase: &'static str, kind: DiagnosticKind, message: String) -> Diagnostic {
    Diagnostic {
        kind,
        phase,
        message,
        stack: None,
        generated_stack: None,
    }
}

fn diagnostic(phase: &'static str, deadline: Instant, error: Box<dyn Error>) -> Diagnostic {
    let kind = if Instant::now() >= deadline {
        DiagnosticKind::BudgetExceeded
    } else {
        DiagnosticKind::Exception
    };
    failure(phase, kind, error.to_string())
}

impl Session {
    pub(super) fn ibex_turn<T>(&self, action: impl FnOnce(&mut Engine) -> Js<T>) -> Result<T> {
        let mut slot = self
            .ibex
            .try_borrow_mut()
            .map_err(|_| "reentrant Ibex invocation")?;
        let engine = slot.as_mut().ok_or("session disposed")?;
        let (phase, timeout) = if engine.disposer.is_none() {
            ("mount", engine.limits.mount_timeout)
        } else {
            ("entry", engine.limits.entry_timeout)
        };
        let result = engine.turn(self, phase, timeout, action);
        self.check_contract()?;
        result.map_err(|e| self.diagnostic(e).into())
    }
}
