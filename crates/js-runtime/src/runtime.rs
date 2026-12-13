use std::{
    any::Any,
    cell::{Cell, RefCell},
    fmt,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ibex_vm::{Vm, VmConfig, VmError, interrupt::InterruptHandle};

use crate::{
    CheckpointReport, Diagnostic, DiagnosticKind, JsResult, MAX_MEMORY_LIMIT_BYTES,
    MAX_STACK_LIMIT_BYTES, MIN_MEMORY_LIMIT_BYTES, MIN_STACK_LIMIT_BYTES, PendingException,
    RejectionDrain, RejectionPolicy, RuntimeLimits, SmokeResult, State, VerifiedModuleProvider,
    code_cache::{self, Container},
    helpers::{get_prop, string_value, throw_type_error},
    isolate_owner::{self, FinalizerPoll, ThreadBusyGuard},
    js::{self, Function, Global, Local, Object, PromiseState, Scope},
    memory,
    modules::{self, Input},
    panic_boundary::catch_and_absorb,
    rejections::{self, RejectionTracker},
    watchdog, web_globals,
};

/// Runtime stack bounds. The native window also depends on available thread stack at entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackMetrics {
    /// Byte budget used for frame sizing and as the upper bound on native stack use.
    pub stack_limit_bytes: usize,
    /// Allocated JS frames, including the entry frame.
    pub max_frames: usize,
    /// Register slots shared by all active JS frames.
    pub register_stack_slots: usize,
}

/// Owner-thread Ibex realm. Entries never nest, even across separate runtimes.
pub struct JsRuntime(Option<Box<RuntimeInner>>);

pub(crate) struct RuntimeInner {
    vm: Option<Vm>,
    state: Option<Rc<State>>,
    cancel: Arc<AtomicBool>,
    interrupt: InterruptHandle,
    rejections: Rc<RefCell<RejectionTracker>>,
    enclosing_deadline: Option<Rc<Cell<Instant>>>,
    max_entry_duration: Duration,
    track_peak_memory: bool,
    peak_memory_bytes: u64,
    checkpoint_due: bool,
    finalizers: Option<isolate_owner::Finalizers>,
    poisoned: bool,
    pending_providers: Vec<Rc<dyn VerifiedModuleProvider>>,
    retained_guards: Vec<Box<dyn Any>>,
    stack_low: usize,
}

impl fmt::Debug for JsRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsRuntime")
            .field("limits", self.limits())
            .finish_non_exhaustive()
    }
}

/// Access to bounded JS entries during a host-owned structural turn.
#[derive(Debug)]
#[must_use]
pub struct JsTurn<'a>(&'a mut JsRuntime);

impl JsTurn<'_> {
    pub fn with_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_context(f)
    }
    pub fn with_cleanup_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_cleanup_context(f)
    }
    pub fn with_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_module(f)
    }
    pub fn with_mount_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_mount_module(f)
    }
    pub fn run_microtasks(&mut self, budget: Duration) -> Result<bool, Diagnostic> {
        self.0.run_microtasks(budget)
    }
    pub fn pump_platform_tasks(&mut self, deadline: Instant) -> Result<bool, Diagnostic> {
        self.0.pump_platform_tasks_until(deadline)
    }
    pub fn checkpoint_due(&self) -> bool {
        self.0.checkpoint_due()
    }
    pub fn evaluate_script(&mut self, source: &str) -> Result<String, Diagnostic> {
        self.0.evaluate_script(source)
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Dirty,
    Module,
    Checkpoint,
    Formatting,
    Foreground,
    Native,
}

struct EntryState<'a> {
    checkpoint_due: &'a mut bool,
    formatting: bool,
    execution_start: Option<Instant>,
}

impl EntryState<'_> {
    fn begin_formatting(&mut self, s: &mut Scope<'_, '_>) {
        self.formatting = true;
        watchdog::shorten(s.vm, s.state.limits.diagnostic_timeout);
    }

    fn mark_execution_start(&mut self) {
        self.execution_start = Some(Instant::now());
    }
}

impl JsRuntime {
    /// Construct a runtime with its own cancellation flag.
    pub fn new(limits: RuntimeLimits) -> Result<Self, Diagnostic> {
        Self::with_cancel_handle(limits, Arc::new(AtomicBool::new(false)))
    }

    /// Construct a runtime with a caller-owned, cross-thread cancellation flag.
    pub fn with_cancel_handle(
        limits: RuntimeLimits,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, Diagnostic> {
        Self::bootstrap(limits, cancel, web_globals::install)
    }

    fn bootstrap(
        limits: RuntimeLimits,
        cancel: Arc<AtomicBool>,
        install: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<()>,
    ) -> Result<Self, Diagnostic> {
        const PHASE: &str = "runtime bootstrap";
        let _owner = ThreadBusyGuard::acquire()?;
        let start = Instant::now();
        validate_limits(&limits, start)?;
        if cancel.load(Ordering::Acquire) {
            return Err(watchdog::cancelled(PHASE));
        }
        let stack_low = isolate_owner::stack_low()?;
        let vm = Vm::new(VmConfig {
            max_heap_bytes: limits.memory_limit_bytes,
            max_frames: isolate_owner::stack_frames(limits.stack_limit_bytes),
            lockdown: false,
            allow_eval: limits.allow_eval,
            ..VmConfig::default()
        })
        .map_err(|error| match error {
            VmError::OutOfMemory => memory::oom(PHASE),
            _ => Diagnostic::new(DiagnosticKind::Engine, PHASE, error.to_string()),
        })?;
        let mut inner = Box::new(RuntimeInner {
            vm: Some(vm),
            rejections: Rc::new(RefCell::new(RejectionTracker::new(
                limits.max_tracked_rejections,
            ))),
            state: Some(Rc::new(State::new(limits))),
            interrupt: InterruptHandle::with_cancel_flag(Arc::clone(&cancel)),
            cancel,
            enclosing_deadline: None,
            max_entry_duration: Duration::ZERO,
            track_peak_memory: false,
            peak_memory_bytes: 0,
            checkpoint_due: false,
            finalizers: None,
            poisoned: false,
            pending_providers: Vec::new(),
            retained_guards: Vec::new(),
            stack_low,
        });
        let state = inner.state.as_ref().expect("new runtime owns state");
        let vm = inner.vm.as_mut().expect("new runtime owns a VM");
        crate::time_zone::install(vm.host_env_mut());
        vm.set_weak_collection_enabled(true);
        vm.set_interrupt_handle(Some(inner.interrupt.clone()));
        vm.set_microtask_error_limit(state.limits.max_tracked_rejections);
        rejections::install(vm, Rc::clone(&inner.rejections));
        state.install(vm);
        let end = start + state.limits.bootstrap_timeout;
        inner.finalizers = Some(inner.run(PHASE, end, Entry::Native, |s, _| {
            let finalizers = isolate_owner::Finalizers::install(s)?;
            install(s)?;
            Ok(finalizers)
        })?);
        inner.checkpoint_due = inner.vm().has_pending_microtasks();
        inner.max_entry_duration = Duration::ZERO;
        Ok(Self(Some(inner)))
    }

    fn inner(&self) -> &RuntimeInner {
        self.0.as_deref().expect("runtime owns a VM")
    }

    fn inner_mut(&mut self) -> &mut RuntimeInner {
        self.0.as_deref_mut().expect("runtime owns a VM")
    }

    /// Retain a JS-free resource lease until after VM disposal.
    pub fn attach_lifetime_guard<T: 'static>(&mut self, guard: T) {
        self.inner_mut().retained_guards.push(Box::new(guard));
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner().cancel)
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner().cancel.load(Ordering::Acquire)
    }

    pub fn limits(&self) -> &RuntimeLimits {
        &self.inner().state().limits
    }

    pub fn turn(&mut self) -> JsTurn<'_> {
        JsTurn(self)
    }

    pub fn set_enclosing_deadline(&mut self, deadline: Rc<Cell<Instant>>) {
        self.inner_mut().enclosing_deadline = Some(deadline);
    }

    pub fn clear_enclosing_deadline(&mut self) {
        self.inner_mut().enclosing_deadline = None;
    }

    pub fn set_module_provider(&mut self, provider: Rc<dyn VerifiedModuleProvider>) {
        self.inner_mut().pending_providers.push(provider);
    }

    /// Enter with the normal synchronous deadline. Results must not borrow the scope.
    pub fn with_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter(
            "context entry",
            self.limits().entry_timeout,
            Entry::Dirty,
            |s, _| f(s),
        )
    }

    /// Enter for explicit JS cleanup under its independent timeout.
    pub fn with_cleanup_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter(
            "cleanup",
            self.limits().cleanup_timeout,
            Entry::Dirty,
            |s, _| f(s),
        )
    }

    pub fn with_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.with_module_budget(self.limits().entry_timeout, f)
    }

    pub fn with_mount_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.with_module_budget(self.limits().mount_timeout, f)
    }

    fn with_module_budget<T>(
        &mut self,
        budget: Duration,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter("module export", budget, Entry::Dirty, |s, _| {
            let root = {
                let registry = s.state.modules.borrow();
                registry.root.as_ref().map(|root| Local::new(s, root))
            };
            match root {
                Some(root) => f(s, root).map(Ok),
                None => Ok(Err(Diagnostic::new(
                    DiagnosticKind::Engine,
                    "module",
                    "no application module loaded",
                ))),
            }
        })?
    }

    /// Evaluate a script whose completion value must be a JS string.
    pub fn evaluate_script(&mut self, source: &str) -> Result<String, Diagnostic> {
        self.enter(
            "script",
            self.limits().entry_timeout,
            Entry::Dirty,
            |s, _| {
                let result = s.eval(source, "<script>")?;
                string_value(s, result)
            },
        )
    }

    pub fn load_module(&mut self, name: &str, source: &str) -> Result<(), Diagnostic> {
        self.load(name, Input::Source(source), false).map(drop)
    }

    /// Load bytecode from a trusted package after manifest, ABI and digest verification.
    pub fn load_bytecode_module(&mut self, bytes: &[u8]) -> Result<(), Diagnostic> {
        let container = decode(bytes)?;
        self.load(container.name, Input::Bytecode(container), false)
            .map(drop)
    }

    pub fn load_named_bytecode_module(
        &mut self,
        canonical_name: &str,
        expected_origin: &str,
        bytes: &[u8],
    ) -> Result<(), Diagnostic> {
        let container = decode(bytes)?;
        if container.name != expected_origin {
            return Err(Diagnostic::new(
                DiagnosticKind::Engine,
                "module evaluation",
                "Ibex bytecode logical origin does not match the expected origin",
            ));
        }
        self.load(canonical_name, Input::Bytecode(container), false)
            .map(drop)
    }

    pub fn preflight_module(
        &mut self,
        canonical_name: &str,
        source: &str,
    ) -> Result<(), Diagnostic> {
        self.enter(
            "module preflight",
            self.limits().bootstrap_timeout,
            Entry::Native,
            |s, _| modules::compile_preflight_graph(s, canonical_name, source),
        )
    }

    pub(crate) fn compile_cache(
        &mut self,
        name: &str,
        source: &str,
        link: bool,
    ) -> Result<Vec<u8>, Diagnostic> {
        self.enter(
            "bytecode compile",
            self.limits().bootstrap_timeout,
            Entry::Native,
            |s, _| code_cache::compile(s, name, source, link),
        )
    }

    fn load(
        &mut self,
        name: &str,
        input: Input<'_>,
        smoke: bool,
    ) -> Result<Option<String>, Diagnostic> {
        let phase = Cell::new("module evaluation");
        self.enter(phase.get(), self.limits().bootstrap_timeout, Entry::Module, |s, entry| {
            let module = modules::prepare(s, name, input)?;
            // Exclude ahead-of-time module compilation/verification under
            // `bootstrap_timeout` so `max_entry_duration` measures JS execution
            // consistently across raw source and `.ibc` packages.
            entry.mark_execution_start();
            let mount_timeout = s.state.limits.mount_timeout;
            let evaluation = watchdog::with_limit(s, mount_timeout, |s| modules::evaluate(s, module))?;
            if evaluation.state(s) == PromiseState::Pending {
                phase.set("pending job");
                *entry.checkpoint_due = false;
                let outer = s.vm.deadline();
                watchdog::shorten(s.vm, s.state.limits.job_timeout);
                let mut diagnostics = checkpoint_errors(s, entry, false)?;
                if let Some(diag) = diagnostics.pop() {
                    return Ok(Err(diag));
                }
                if s.vm.check_deadline() || s.vm.budget_exhausted() {
                    return Err(PendingException);
                }
                s.vm.set_deadline(outer);
                phase.set("module evaluation");
            }
            match evaluation.state(s) {
                PromiseState::Rejected => {
                    let reason = evaluation.result(s);
                    Err(s.error(reason.raw(s)))
                }
                PromiseState::Pending => Ok(Err(Diagnostic::new(DiagnosticKind::PendingModule, "module settlement", "module Promise remains pending without runnable jobs; host I/O is unsupported"))),
                PromiseState::Fulfilled => {
                    let root = modules::namespace(s, module)?;
                    if smoke {
                        phase.set("runSmoke");
                        *entry.checkpoint_due = true;
                        let entry_timeout = s.state.limits.entry_timeout;
                        watchdog::with_limit(s, entry_timeout, |s| {
                            let function = Local::<Function>::try_from(get_prop(s, root, "runSmoke")?)
                                .map_err(|_| throw_type_error(s, "module must export a runSmoke function"))?;
                            let receiver = js::undefined(s);
                            let result = function.call(s, receiver.into(), &[]).ok_or(PendingException)?;
                            string_value(s, result).map(|text| Ok(Some(text)))
                        })
                    } else {
                        let root = Global::new(s, root);
                        s.state.modules.borrow_mut().pending_root = Some(root);
                        Ok(Ok(None))
                    }
                }
            }
        }).map_err(|mut diag| {
            diag.phase = phase.get();
            diag
        })?
    }

    pub fn run_smoke_module(
        &mut self,
        name: &str,
        source: &str,
    ) -> Result<SmokeResult, Diagnostic> {
        self.load(name, Input::Source(source), true)
            .map(|result| result.expect("smoke requires a string result"))
    }

    pub fn run_smoke_module_file(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<SmokeResult, Diagnostic> {
        let path = path.as_ref();
        let source = std::fs::read_to_string(path).map_err(|err| {
            Diagnostic::new(
                DiagnosticKind::Io,
                "module read",
                format!("{}: {err}", path.display()),
            )
        })?;
        self.run_smoke_module(&path.to_string_lossy(), &source)
    }

    pub fn checkpoint_due(&self) -> bool {
        self.inner().checkpoint_due
    }

    pub fn run_microtasks(&mut self, budget: Duration) -> Result<bool, Diagnostic> {
        let report = self.checkpoint(budget, false);
        match report.diagnostics.into_iter().next() {
            Some(diag) => Err(diag),
            None => Ok(report.ran_checkpoint),
        }
    }

    pub fn pump_jobs(&mut self) -> CheckpointReport {
        self.checkpoint(self.limits().job_timeout, true)
    }

    fn checkpoint(&mut self, budget: Duration, all_errors: bool) -> CheckpointReport {
        if !self.checkpoint_due() {
            return CheckpointReport::default();
        }
        let mut ran_checkpoint = false;
        let diagnostics = self.enter("pending job", budget, Entry::Checkpoint, |s, entry| {
            ran_checkpoint = true;
            checkpoint_errors(s, entry, all_errors)
        });
        CheckpointReport {
            ran_checkpoint,
            diagnostics: diagnostics.unwrap_or_else(|diag| vec![diag]),
        }
    }

    pub fn drain_rejections(
        &mut self,
        policy: RejectionPolicy,
    ) -> Result<RejectionDrain, Diagnostic> {
        let inner = self.inner();
        if !inner.rejections.borrow().dirty() {
            inner.check_health(rejections::PHASE)?;
            return Ok(RejectionDrain::default());
        }
        let tracker = Rc::clone(&inner.rejections);
        self.enter(
            rejections::PHASE,
            self.limits().diagnostic_timeout,
            Entry::Formatting,
            |s, entry| {
                *entry.checkpoint_due |= watchdog::has_time(s.vm);
                Ok(rejections::drain(s, &tracker, policy))
            },
        )?
    }

    /// Run at most 16 ready finalization tasks without waiting or draining microtasks.
    pub fn pump_platform_tasks(&mut self) -> Result<bool, Diagnostic> {
        self.pump_platform_tasks_until(Instant::now() + self.limits().job_timeout)
    }

    /// Poll until the deadline or slice limit. Returns whether a callback ran.
    pub fn pump_platform_tasks_until(&mut self, deadline: Instant) -> Result<bool, Diagnostic> {
        const MAX_FINALIZERS_PER_PUMP: usize = 16;
        const MAX_SCAN_STEPS: usize = 16;
        const PHASE: &str = "foreground tasks";
        let _owner = ThreadBusyGuard::acquire()?;
        let inner = self.inner_mut();
        inner.check_health(PHASE)?;
        let end = deadline.min(inner.deadline(Instant::now(), inner.state().limits.job_timeout));
        let Some(mut finalizers) = inner.finalizers.take() else {
            return Ok(false);
        };
        let result = (|| {
            let mut callbacks = 0;
            for _ in 0..MAX_SCAN_STEPS {
                if !finalizers.may_have_work(inner.vm()) {
                    break;
                }
                let now = Instant::now();
                if now >= end {
                    break;
                }
                let end = end.min(now + inner.state().limits.entry_timeout);
                let status = inner.run(PHASE, end, Entry::Foreground, |s, entry| {
                    let status = finalizers.poll(s)?;
                    *entry.checkpoint_due |= status == FinalizerPoll::RanCallback;
                    Ok(status)
                })?;
                match status {
                    FinalizerPoll::Done => break,
                    FinalizerPoll::MoreScanWork => continue,
                    FinalizerPoll::RanCallback => callbacks += 1,
                }
                if callbacks == MAX_FINALIZERS_PER_PUMP {
                    break;
                }
            }
            Ok(callbacks != 0)
        })();
        inner.finalizers = Some(finalizers);
        result
    }

    pub fn memory_limit_bytes(&self) -> usize {
        self.limits().memory_limit_bytes
    }
    pub fn array_buffer_limit_bytes(&self) -> usize {
        self.memory_limit_bytes()
            .saturating_sub(memory::usage(self.inner().vm()))
    }
    /// Sample the current VM charge without collecting garbage or running JS.
    pub fn memory_breakdown(&self) -> crate::JsMemoryBreakdown {
        memory::breakdown(self.inner().vm())
    }
    /// Sample callback ID occupancy without running a collection or sweep.
    pub fn callback_metrics(&self) -> crate::CallbackMetrics {
        self.inner().state().callbacks.borrow().metrics()
    }
    pub fn memory_usage_bytes(&mut self) -> u64 {
        memory::usage(self.inner().vm()) as u64
    }
    pub fn collect_memory_usage_bytes(&mut self) -> Option<u64> {
        let _owner = ThreadBusyGuard::try_acquire()?;
        let inner = self.inner_mut();
        let state = inner.state.as_ref().expect("runtime owns state");
        let vm = inner.vm.as_mut().expect("runtime owns a VM");
        if !inner.poisoned {
            state.sweep(vm);
            if vm.collect_major().is_err() || memory::usage(vm) > state.limits.memory_limit_bytes {
                inner.poisoned = true;
            }
            state.sweep(vm);
        }
        Some(memory::usage(vm) as u64)
    }
    pub fn set_track_peak_memory(&mut self, enabled: bool) {
        self.inner_mut().track_peak_memory = enabled;
    }
    pub fn peak_memory_usage_bytes(&self) -> u64 {
        self.inner().peak_memory_bytes
    }
    pub fn array_buffer_live_bytes(&mut self) -> u64 {
        memory::buffer_bytes(self.inner().vm()) as u64
    }
    pub fn array_buffer_peak_bytes(&self) -> u64 {
        memory::peak_buffer_bytes(self.inner().vm()) as u64
    }
    pub fn stack_limit_bytes(&self) -> usize {
        self.limits().stack_limit_bytes
    }
    /// Report the actual VM capacities after applying the engine's frame ceiling.
    pub fn stack_metrics(&self) -> StackMetrics {
        let roots = &self.inner().vm().roots;
        StackMetrics {
            stack_limit_bytes: self.stack_limit_bytes(),
            max_frames: roots.frames.len(),
            register_stack_slots: roots.reg_stack.len(),
        }
    }
    pub fn max_entry_duration(&self) -> Duration {
        self.inner().max_entry_duration
    }
    pub fn reset_max_entry_duration(&mut self) {
        self.inner_mut().max_entry_duration = Duration::ZERO;
    }

    fn enter<T>(
        &mut self,
        phase: &'static str,
        budget: Duration,
        entry: Entry,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, &mut EntryState<'_>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        let _owner = ThreadBusyGuard::acquire()?;
        let inner = self.inner_mut();
        let end = inner.deadline(Instant::now(), budget);
        inner.run(phase, end, entry, f)
    }
}

impl RuntimeInner {
    fn state(&self) -> &State {
        self.state.as_deref().expect("runtime owns state")
    }

    fn vm(&self) -> &Vm {
        self.vm.as_ref().expect("runtime owns a VM")
    }

    fn check_health(&self, phase: &'static str) -> Result<(), Diagnostic> {
        if self.poisoned || self.vm().memory_exhausted() {
            Err(memory::fatal_oom(self.state(), phase))
        } else if self.cancel.load(Ordering::Acquire) {
            Err(watchdog::cancelled(phase))
        } else {
            Ok(())
        }
    }

    fn deadline(&self, now: Instant, budget: Duration) -> Instant {
        match (
            now.checked_add(budget),
            self.enclosing_deadline.as_deref().map(Cell::get),
        ) {
            (Some(end), Some(outer)) => end.min(outer),
            (Some(end), None) => end,
            (None, Some(outer)) => outer,
            (None, None) => now,
        }
    }

    fn run<T>(
        &mut self,
        phase: &'static str,
        end: Instant,
        kind: Entry,
        f: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>, &mut EntryState<'_>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.check_health(phase)?;
        let start = Instant::now();
        if end <= start && !matches!(kind, Entry::Formatting) {
            return Err(Diagnostic::new(
                DiagnosticKind::BudgetExceeded,
                phase,
                "entry deadline exceeded",
            ));
        }
        let state = self.state.as_ref().expect("runtime owns state");
        let marker = 0u8;
        let sp = (&raw const marker) as usize;
        let native_floor =
            isolate_owner::native_stack_floor(self.stack_low, state.limits.stack_limit_bytes, sp)?;
        let vm = self.vm.as_mut().expect("runtime owns a VM");
        self.interrupt.clear();
        state.terminated.set(false);
        state.take_callback_fault();
        vm.begin_host_entry(end, vm.roots.frames.len(), native_floor);
        if let Some(provider) = self.pending_providers.pop() {
            let changes = self.pending_providers.len() + 1;
            let previous = state
                .modules
                .borrow_mut()
                .replace_provider(provider, changes);
            catch_and_absorb(|| drop(previous));
            for superseded in self.pending_providers.drain(..) {
                catch_and_absorb(|| drop(superseded));
            }
        }
        match kind {
            Entry::Dirty | Entry::Module => self.checkpoint_due = true,
            Entry::Checkpoint => self.checkpoint_due = false,
            _ => {}
        }
        let mut entry = EntryState {
            checkpoint_due: &mut self.checkpoint_due,
            formatting: matches!(kind, Entry::Formatting),
            execution_start: match kind {
                Entry::Native | Entry::Module => None,
                Entry::Dirty | Entry::Checkpoint | Entry::Formatting | Entry::Foreground => {
                    Some(start)
                }
            },
        };
        let result = {
            let mut s = Scope::new(state, vm);
            let result = f(&mut s, &mut entry);
            if let Some(diag) = watchdog::interruption(&s, &self.cancel, phase, entry.formatting) {
                Err(diag)
            } else {
                result.map_err(|_| match s.exception() {
                    Some(value) => {
                        *entry.checkpoint_due = true;
                        entry.begin_formatting(&mut s);
                        rejections::diagnostic(&mut s, phase, value)
                    }
                    None => Diagnostic::new(
                        DiagnosticKind::Engine,
                        phase,
                        "Ibex returned no result and no exception",
                    ),
                })
            }
        };
        let elapsed = entry.execution_start.map(|since| since.elapsed());
        let timed_out = !entry.formatting && !state.terminated.get() && watchdog::expired(vm);
        let cancelled = self.cancel.load(Ordering::Acquire)
            || vm.interrupted_abort() && !state.terminated.get();
        let terminated = state.terminated.get() || !entry.formatting && vm.budget_exhausted();
        self.poisoned |= vm.memory_exhausted();
        if cancelled || terminated || timed_out || self.poisoned {
            vm.clear_pending_microtasks();
            *entry.checkpoint_due = false;
        }
        vm.finish_host_entry();
        vm.clear_kept_objects();
        self.interrupt.clear();
        state.terminated.set(false);
        state.sweep(vm);
        self.poisoned |= !memory::check_budget(vm, state.limits.memory_limit_bytes);
        let result = if self.poisoned {
            Err(memory::fatal_oom(state, phase))
        } else if state.take_callback_fault() {
            Err(Diagnostic::new(
                DiagnosticKind::Engine,
                phase,
                "internal native callback panic",
            ))
        } else if cancelled {
            Err(watchdog::cancelled(phase))
        } else if timed_out {
            Err(watchdog::timeout(phase))
        } else if terminated {
            Err(watchdog::terminated(phase))
        } else {
            result
        };
        if matches!(kind, Entry::Module) {
            let mut modules = state.modules.borrow_mut();
            let pending = modules.pending_root.take();
            if result.is_ok()
                && let Some(root) = pending
            {
                modules.root = Some(root);
            }
        }
        if self.track_peak_memory {
            self.peak_memory_bytes = self.peak_memory_bytes.max(memory::usage(vm) as u64);
        }
        if let Some(elapsed) = elapsed {
            self.max_entry_duration = self.max_entry_duration.max(elapsed);
        }
        result
    }
}

fn checkpoint_errors(
    s: &mut Scope<'_, '_>,
    entry: &mut EntryState<'_>,
    all_errors: bool,
) -> JsResult<Vec<Diagnostic>> {
    if let Err(error) = ibex_vm::promise::drain_microtasks(s.vm) {
        return Err(vm_failure(s, error));
    }
    let errors = s.vm.take_microtask_errors();
    if errors.is_empty() {
        return Ok(Vec::new());
    }
    entry.begin_formatting(s);
    *entry.checkpoint_due = true;
    let mut diagnostics = Vec::with_capacity(if all_errors { errors.len() } else { 1 });
    for root in errors {
        if (all_errors || diagnostics.is_empty())
            && let Some(value) = s.vm.read_host_root(&root)
        {
            let child = &mut s.child();
            let value = child.local(value);
            diagnostics.push(rejections::diagnostic(child, "pending job", value));
        }
        s.vm.unpin_host_root(root);
    }
    Ok(diagnostics)
}

fn vm_failure(s: &mut Scope<'_, '_>, error: VmError) -> PendingException {
    match error {
        VmError::Thrown(_) => {
            let raw = s.vm.roots.pending_exception;
            s.error(raw)
        }
        VmError::BudgetExceeded | VmError::OutOfMemory => PendingException,
        other => crate::helpers::throw_error(s, &other.to_string()),
    }
}

fn validate_limits(limits: &RuntimeLimits, now: Instant) -> Result<(), Diagnostic> {
    if [
        limits.entry_timeout,
        limits.mount_timeout,
        limits.bootstrap_timeout,
        limits.cleanup_timeout,
        limits.job_timeout,
        limits.diagnostic_timeout,
    ]
    .into_iter()
    .any(|d| d.is_zero() || now.checked_add(d).is_none())
        || limits.max_tracked_rejections == 0
        || limits.max_diagnostic_bytes == 0
    {
        return Err(Diagnostic::new(
            DiagnosticKind::InvalidLimits,
            "configuration",
            "limits and durations must be nonzero and finite",
        ));
    }
    for (name, value, min, max) in [
        (
            "memory",
            limits.memory_limit_bytes,
            MIN_MEMORY_LIMIT_BYTES,
            MAX_MEMORY_LIMIT_BYTES,
        ),
        (
            "stack",
            limits.stack_limit_bytes,
            MIN_STACK_LIMIT_BYTES,
            MAX_STACK_LIMIT_BYTES,
        ),
    ] {
        if !(min..=max).contains(&value) {
            return Err(Diagnostic::new(
                DiagnosticKind::InvalidLimits,
                "configuration",
                format!("JavaScript {name} limit must be between {min} and {max} bytes"),
            ));
        }
    }
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<Container<'_>, Diagnostic> {
    Container::decode(bytes)
        .map_err(|err| Diagnostic::new(DiagnosticKind::Engine, "module evaluation", err))
}

impl Drop for JsRuntime {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            isolate_owner::retire(inner);
        }
    }
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if let Some(mut vm) = self.vm.take() {
            vm.finish_host_entry();
            drop(self.finalizers.take());
            if let Some(state) = self.state.take() {
                state.teardown(&mut vm);
                catch_and_absorb(|| drop(state));
            }
            for provider in self.pending_providers.drain(..) {
                catch_and_absorb(|| drop(provider));
            }
            catch_and_absorb(|| drop(vm));
        }
        for guard in self.retained_guards.drain(..) {
            catch_and_absorb(|| drop(guard));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{new_closure, register_teardown_hook};

    fn boot(
        install: impl for<'s, 'i> FnOnce(&mut Scope<'s, 'i>) -> JsResult<()>,
    ) -> Result<JsRuntime, Diagnostic> {
        JsRuntime::bootstrap(
            RuntimeLimits::default(),
            Arc::new(AtomicBool::new(false)),
            install,
        )
    }

    #[test]
    fn failed_bootstrap_releases_roots_and_allows_another_runtime() {
        let mut parked = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let released = Rc::new(Cell::new(false));
        let observed = Rc::clone(&released);
        let error = boot(|s| {
            let callback = new_closure(s, |_, _, _| {})?;
            let root = Global::new(s, callback);
            register_teardown_hook(s, move || {
                drop(root);
                observed.set(true);
            })?;
            Err(crate::helpers::throw_error(s, "bootstrap rollback"))
        })
        .unwrap_err();
        assert_eq!(error.message, "bootstrap rollback");
        assert!(released.get());
        assert_eq!(
            parked.evaluate_script("'still parked correctly'").unwrap(),
            "still parked correctly"
        );
        assert_eq!(
            JsRuntime::new(RuntimeLimits::default())
                .unwrap()
                .evaluate_script("'fresh'")
                .unwrap(),
            "fresh"
        );
    }

    #[test]
    fn bootstrap_rejects_a_native_callback_panic_caught_by_js() {
        let error = boot(|s| {
            let callback = new_closure(s, |_, _, _| panic!("bootstrap callback failed"))?;
            let global = s.global();
            crate::helpers::set_method(s, global, "callback", callback)?;
            let result = s.eval(
                "try { callback(); false } catch { true }",
                "<bootstrap test>",
            )?;
            assert!(result.is_true(), "JS did not catch the callback exception");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind, DiagnosticKind::Engine);
        assert_eq!(error.message, "internal native callback panic");
    }
}
