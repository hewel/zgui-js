use std::{
    any::Any,
    cell::Cell,
    fmt,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use v8::{Context, Function, Global, Local, Object, PinScope, PromiseState};

use crate::{
    CheckpointReport, Diagnostic, DiagnosticKind, JsResult, MIN_MEMORY_LIMIT_BYTES,
    PendingException, RejectionDrain, RejectionPolicy, RuntimeLimits, SmokeResult,
    VerifiedModuleProvider,
    brands::BrandRegistry,
    buffer_accounting::{self, QuotaErrorRegistry, ResizableBufferTracker},
    callbacks::{CallbackArena, MicrotaskErrors, TeardownRegistry, TrackedSlots},
    code_cache::{self, Container},
    ensure_v8_initialized,
    isolate_owner::{self, ParkedIsolate, ThreadBusyGuard},
    memory::{BoundedArrayBufferAllocator, HeapGuard},
    modules::{self, Input, ModuleRegistry},
    panic_boundary::catch_and_absorb,
    rejections,
    v8_helpers::{self, get_prop, string_value, throw_type_error},
    watchdog::{Arm, Execution, FireReason, Watchdog},
    web_globals::{self, WebGlobalsSlot},
};

/// Owner-thread V8 isolate. Each entry is scoped; dropping another runtime during
/// an entry defers its destruction until this isolate has exited.
pub struct JsRuntime {
    inner: Option<Box<RuntimeInner>>,
}

pub(crate) struct RuntimeInner {
    limits: RuntimeLimits,
    cancel: Arc<AtomicBool>,
    enclosing_deadline: Option<Rc<Cell<Instant>>>,
    max_entry_duration: Duration,
    track_peak_memory: bool,
    peak_memory_bytes: u64,
    sampled_memory_bytes: u64,
    checkpoint_due: bool,
    rejections_dirty: Rc<Cell<bool>>,
    stack_low: usize,
    allocator: Arc<BoundedArrayBufferAllocator>,
    watchdog: Option<Watchdog>,
    heap: Option<Arc<HeapGuard>>,
    pending_providers: Vec<Rc<dyn VerifiedModuleProvider>>,
    retained_guards: Vec<Box<dyn Any>>,
    context: Option<Global<Context>>,
    isolate: ParkedIsolate,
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
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_context(f)
    }
    pub fn with_cleanup_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_cleanup_context(f)
    }
    pub fn with_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.0.with_module(f)
    }
    pub fn run_microtasks(&mut self, budget: Duration) -> Result<bool, Diagnostic> {
        self.0.run_microtasks(budget)
    }
    pub fn checkpoint_due(&self) -> bool {
        self.0.checkpoint_due()
    }
    pub fn evaluate_script(&mut self, source: &str) -> Result<String, Diagnostic> {
        self.0.evaluate_script(source)
    }
}

/// Own the already-entered isolate during fallible bootstrap, including unwinding.
struct Bootstrap {
    raw: Option<v8::OwnedIsolate>,
    heap: Option<Arc<HeapGuard>>,
    context: Option<Global<Context>>,
}

impl Drop for Bootstrap {
    fn drop(&mut self) {
        if let Some(mut raw) = self.raw.take() {
            dispose_entered(&mut raw, self.context.take(), self.heap.take(), Vec::new());
        }
    }
}

fn dispose_entered(
    raw: &mut v8::OwnedIsolate,
    context: Option<Global<Context>>,
    heap: Option<Arc<HeapGuard>>,
    pending_providers: Vec<Rc<dyn VerifiedModuleProvider>>,
) {
    if let Some(heap) = heap {
        heap.uninstall(raw);
    }
    raw.cancel_terminate_execution();
    TeardownRegistry::run(raw);
    TrackedSlots::uninstall(raw);
    for provider in pending_providers {
        catch_and_absorb(|| drop(provider));
    }
    catch_and_absorb(|| drop(context));
    catch_and_absorb(|| CallbackArena::uninstall(raw));
    catch_and_absorb(|| BrandRegistry::uninstall(raw));
    catch_and_absorb(|| drop(raw.remove_slot::<ModuleRegistry>()));
    rejections::uninstall(raw);
    catch_and_absorb(|| drop(raw.remove_slot::<MicrotaskErrors>()));
    catch_and_absorb(|| drop(raw.remove_slot::<WebGlobalsSlot>()));
    catch_and_absorb(|| ResizableBufferTracker::uninstall(raw));
    drop(raw.remove_slot::<QuotaErrorRegistry>());
}

#[derive(Clone, Copy)]
enum Entry {
    Module,
    Dirty,
    Checkpoint,
    Drain,
    Native,
}

fn entry_deadline(now: Instant, budget: Duration, outer: Option<&Cell<Instant>>) -> Instant {
    let end = now.checked_add(budget);
    match (end, outer.map(Cell::get)) {
        (Some(end), Some(outer)) => end.min(outer),
        (Some(end), None) => end,
        (None, Some(outer)) => outer,
        (None, None) => now,
    }
}

fn termination(
    phase: &'static str,
    poisoned: bool,
    reason: Option<FireReason>,
    terminated: bool,
) -> Option<Diagnostic> {
    if poisoned {
        Some(Diagnostic::new(
            DiagnosticKind::Engine,
            phase,
            "out of memory",
        ))
    } else {
        match reason {
            Some(FireReason::Cancelled) => Some(Diagnostic::new(
                DiagnosticKind::Interrupted,
                phase,
                "execution interrupted: cancelled",
            )),
            Some(FireReason::Timeout) => Some(Diagnostic::new(
                DiagnosticKind::Interrupted,
                phase,
                "execution interrupted: timeout",
            )),
            Some(FireReason::Formatting) => None,
            None if terminated => Some(Diagnostic::new(
                DiagnosticKind::Interrupted,
                phase,
                "execution interrupted",
            )),
            None => None,
        }
    }
}

fn initialize_params(
    limits: &RuntimeLimits,
    allocator: &Arc<BoundedArrayBufferAllocator>,
    stack_limit: usize,
) -> v8::CreateParams {
    let params = v8::CreateParams::default()
        .allow_atomics_wait(false)
        .heap_limits(0, limits.memory_limit_bytes / 3)
        .array_buffer_allocator(BoundedArrayBufferAllocator::v8_allocator(allocator));
    // V8 also copies the heap budget into a virtual code reservation. Above its
    // 64 MiB code-range minimum, V8 requires that size to already be page aligned.
    // Align only that reservation (covers 4, 16 and 64 KiB Linux pages).
    let code_range = params.code_range_size_in_bytes() & !(64 * 1024 - 1);
    let params = params.set_code_range_size_in_bytes(code_range);
    #[allow(unsafe_code)]
    // SAFETY: The pointer is a downward stack limit, not dereferenced; the owner
    // computed it within this thread's usable stack above the native reserve.
    unsafe {
        params.set_stack_limit(stack_limit as *mut u32)
    }
}

extern "C" fn deny_wasm_codegen(_: Local<'_, Context>, _: Local<'_, v8::String>) -> bool {
    false
}

impl JsRuntime {
    /// Construct a runtime with its own cancellation flag.
    pub fn new(limits: RuntimeLimits) -> Result<Self, Diagnostic> {
        Self::bootstrap(limits, None, web_globals::install)
    }

    /// Construct a runtime with a caller-owned, cross-thread cancellation flag.
    pub fn with_cancel_handle(
        limits: RuntimeLimits,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, Diagnostic> {
        Self::bootstrap(limits, Some(cancel), web_globals::install)
    }

    fn bootstrap(
        limits: RuntimeLimits,
        cancel: Option<Arc<AtomicBool>>,
        install: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<()>,
    ) -> Result<Self, Diagnostic> {
        let _owner = ThreadBusyGuard::acquire()?;
        ensure_v8_initialized();
        let now = Instant::now();
        if [
            limits.entry_timeout,
            limits.bootstrap_timeout,
            limits.cleanup_timeout,
            limits.job_timeout,
            limits.diagnostic_timeout,
        ]
        .into_iter()
        .any(|d| d.is_zero() || now.checked_add(d).is_none())
            || limits.max_tracked_rejections == 0
            || limits.max_diagnostic_bytes == 0
            || limits.memory_limit_bytes < MIN_MEMORY_LIMIT_BYTES
            || limits.stack_limit_bytes == 0
        {
            return Err(Diagnostic::new(
                DiagnosticKind::InvalidLimits,
                "configuration",
                "limits and durations must be nonzero and finite; V8 needs at least 16 MiB",
            ));
        }
        const PHASE: &str = "runtime bootstrap";
        let cancel_observable = cancel.is_some();
        let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        if cancel.load(Ordering::Acquire) {
            return Err(Diagnostic::new(
                DiagnosticKind::Interrupted,
                PHASE,
                "execution interrupted: cancelled",
            ));
        }
        let low = isolate_owner::stack_low()?;
        let marker = 0u8;
        let stack_limit = isolate_owner::entry_stack_limit(
            low,
            limits.stack_limit_bytes,
            (&raw const marker) as usize,
        )?;
        let heap_budget = limits.memory_limit_bytes / 3;
        let allocator = Arc::new(BoundedArrayBufferAllocator::new(
            limits.memory_limit_bytes - heap_budget,
        ));
        let params = initialize_params(&limits, &allocator, stack_limit);
        let mut bootstrap = Bootstrap {
            raw: Some(v8::Isolate::new(params)),
            heap: None,
            context: None,
        };
        let raw = bootstrap
            .raw
            .as_mut()
            .expect("bootstrap owns entered isolate");
        let initial = raw.get_heap_statistics();
        // V8 rounds generations up to page sizes and engine minima.
        let effective_heap_limit = initial.heap_size_limit();
        if effective_heap_limit >= limits.memory_limit_bytes {
            return Err(Diagnostic::new(
                DiagnosticKind::InvalidLimits,
                PHASE,
                "V8 rounded heap limit leaves no room for ArrayBuffers",
            ));
        }
        allocator.set_cap(limits.memory_limit_bytes - effective_heap_limit);
        let watchdog = Watchdog::new(
            raw.thread_safe_handle(),
            Arc::clone(&cancel),
            cancel_observable,
        )
        .map_err(|err| {
            Diagnostic::new(
                DiagnosticKind::Engine,
                PHASE,
                format!("could not spawn watchdog: {err}"),
            )
        })?;
        bootstrap.heap = Some(HeapGuard::install(raw, Arc::clone(&allocator)));
        let heap = bootstrap.heap.as_ref().expect("heap callback registered");
        raw.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        raw.set_allow_wasm_code_generation_callback(deny_wasm_codegen);
        raw.set_promise_reject_callback(rejections::on_promise_reject);
        raw.set_host_import_module_dynamically_callback(modules::dynamic_import);
        raw.set_host_initialize_import_meta_object_callback(modules::import_meta);
        CallbackArena::install(raw, heap.gc_epoch());
        raw.set_slot(TeardownRegistry::default());
        raw.set_slot(TrackedSlots::default());
        BrandRegistry::install(raw, heap.gc_epoch());
        raw.set_slot(ModuleRegistry::default());
        let rejections_dirty = rejections::install(raw, limits.max_tracked_rejections);
        raw.set_slot(QuotaErrorRegistry::default());
        raw.set_slot(WebGlobalsSlot::default());
        let end = Instant::now() + limits.bootstrap_timeout;
        let mut execution = Execution::new(raw, watchdog.arm(end, FireReason::Timeout));
        let result = {
            v8::scope!(let hs, &mut *execution.raw);
            let context = Context::new(hs, Default::default());
            let scope = &mut v8::ContextScope::new(hs, context);
            v8::tc_scope!(let tc, scope);
            let result = MicrotaskErrors::install(tc, limits.max_tracked_rejections)
                .and_then(|()| buffer_accounting::install(tc, Arc::clone(&allocator)))
                .and_then(|()| install(tc));
            let result = if let Some(diag) = termination(
                PHASE,
                heap.poisoned(),
                execution.arm.fired(),
                tc.has_terminated(),
            ) {
                Err(diag)
            } else if result.is_err() {
                execution.arm.begin_formatting(limits.diagnostic_timeout);
                Err(tc.exception().map_or_else(
                    || {
                        Diagnostic::new(
                            DiagnosticKind::Engine,
                            PHASE,
                            "could not install web globals",
                        )
                    },
                    |value| {
                        let message = tc.message();
                        rejections::caught_diagnostic(
                            tc,
                            PHASE,
                            value,
                            message,
                            limits.max_diagnostic_bytes,
                        )
                    },
                ))
            } else {
                Ok(())
            };
            if CallbackArena::take_fault(tc) {
                Err(Diagnostic::new(
                    DiagnosticKind::Engine,
                    PHASE,
                    "internal native callback panic",
                ))
            } else {
                result.map(|()| bootstrap.context = Some(Global::new(tc, context)))
            }
        };
        let fired = execution.finish();
        if let Some(diag) = termination(PHASE, heap.poisoned(), fired, false) {
            return Err(diag);
        }
        result?;
        drop(execution);
        let heap = bootstrap.heap.take();
        let isolate = ParkedIsolate::park(
            bootstrap
                .raw
                .take()
                .expect("bootstrap owns entered isolate"),
        );
        Ok(Self {
            inner: Some(Box::new(RuntimeInner {
                limits,
                cancel,
                enclosing_deadline: None,
                max_entry_duration: Duration::ZERO,
                track_peak_memory: false,
                peak_memory_bytes: 0,
                sampled_memory_bytes: initial.used_heap_size() as u64,
                checkpoint_due: false,
                rejections_dirty,
                stack_low: low,
                allocator,
                watchdog: Some(watchdog),
                heap,
                pending_providers: Vec::new(),
                retained_guards: Vec::new(),
                context: bootstrap.context.take(),
                isolate,
            })),
        })
    }

    fn inner(&self) -> &RuntimeInner {
        self.inner.as_deref().expect("runtime owns an isolate")
    }
    fn inner_mut(&mut self) -> &mut RuntimeInner {
        self.inner.as_deref_mut().expect("runtime owns an isolate")
    }

    /// Retain a V8-free resource lease until after isolate disposal. Never pass
    /// V8 handles here; use [`crate::set_tracked_slot`] for isolate-owned roots.
    pub fn attach_lifetime_guard<T: 'static>(&mut self, guard: T) {
        self.inner_mut().retained_guards.push(Box::new(guard));
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        let inner = self.inner();
        inner
            .watchdog
            .as_ref()
            .expect("watchdog installed")
            .observe_cancel();
        Arc::clone(&inner.cancel)
    }
    pub fn is_cancelled(&self) -> bool {
        self.inner().cancel.load(Ordering::Acquire)
    }
    pub fn limits(&self) -> &RuntimeLimits {
        &self.inner().limits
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
        // The provider can be selected independently of a JS entry and its deadline.
        // No access to another isolate is needed until this runtime next enters.
        // Retain superseded requests so their handles also drop while entered.
        self.inner_mut().pending_providers.push(provider);
    }

    /// Enter with the normal synchronous deadline. Results must not borrow the scope.
    pub fn with_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter(
            "context entry",
            self.limits().entry_timeout,
            Entry::Dirty,
            |s, _, _| f(s),
        )
    }

    /// Enter for explicit JS cleanup under its independent timeout.
    pub fn with_cleanup_context<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter(
            "cleanup",
            self.limits().cleanup_timeout,
            Entry::Dirty,
            |s, _, _| f(s),
        )
    }

    /// Operate on the namespace of the last successfully loaded application module.
    pub fn with_module<T>(
        &mut self,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>, Local<'s, Object>) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        self.enter(
            "module export",
            self.limits().entry_timeout,
            Entry::Dirty,
            |s, _, _| {
                let registry = s
                    .get_slot::<ModuleRegistry>()
                    .expect("module registry installed");
                let Some(root) = registry.root.as_ref() else {
                    return Ok(Err(Diagnostic::new(
                        DiagnosticKind::Engine,
                        "module",
                        "no application module loaded",
                    )));
                };
                let root = Local::new(s, root);
                f(s, root).map(Ok)
            },
        )?
    }

    /// Evaluate a script whose completion value must be a JS string.
    pub fn evaluate_script(&mut self, source: &str) -> Result<String, Diagnostic> {
        self.enter(
            "script",
            self.limits().entry_timeout,
            Entry::Dirty,
            |s, _, _| {
                let result = v8_helpers::eval(s, source)?;
                string_value(s, result)
            },
        )
    }

    pub fn load_module(&mut self, name: &str, source: &str) -> Result<(), Diagnostic> {
        self.load(name, Input::Source(source), false).map(|_| ())
    }

    /// Load a cache from a trusted package after manifest, ABI and digest verification.
    pub fn load_bytecode_module(&mut self, bytes: &[u8]) -> Result<(), Diagnostic> {
        let container = decode(bytes)?;
        self.load(container.name, Input::Bytecode(container), false)
            .map(|_| ())
    }

    /// Load trusted bytecode with distinct authority and display names.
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
                "ZGV8 logical origin does not match the expected origin",
            ));
        }
        self.load(canonical_name, Input::Bytecode(container), false)
            .map(|_| ())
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
            |s, _, _| modules::preflight_compile_module(s, canonical_name, source),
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
            |s, _, _| code_cache::compile(s, name, source, link),
        )
    }

    fn load(
        &mut self,
        name: &str,
        input: Input<'_>,
        smoke: bool,
    ) -> Result<Option<String>, Diagnostic> {
        let entry_timeout = self.limits().entry_timeout;
        let diagnostic_timeout = self.limits().diagnostic_timeout;
        let max = self.limits().max_diagnostic_bytes;
        let running_smoke = Cell::new(false);
        self.enter("module evaluation", self.limits().bootstrap_timeout, Entry::Module, |s, arm, dirty| {
            let module = modules::prepare(s, name, input)?;
            let evaluation = {
                let _budget = arm.limit_execution(entry_timeout);
                modules::evaluate(s, module)?
            };
            if evaluation.state() == PromiseState::Pending {
                *dirty = false;
                s.perform_microtask_checkpoint();
                ResizableBufferTracker::sweep(s);
                drop_on_termination(s, arm)?;
                if let Some(error) = MicrotaskErrors::take(s).first() {
                    let value = Local::new(s, error);
                    *dirty = true;
                    arm.begin_formatting(diagnostic_timeout);
                    return Ok(Err(rejections::diagnostic(s, "pending job", value, max)));
                }
            }
            match evaluation.state() {
                PromiseState::Rejected => {
                    let reason = evaluation.result(s);
                    s.throw_exception(reason);
                    Err(PendingException)
                }
                PromiseState::Pending => Ok(Err(Diagnostic::new(DiagnosticKind::PendingModule, "module settlement", "module Promise remains pending without runnable jobs; host I/O is unsupported"))),
                PromiseState::Fulfilled => {
                    let root = modules::namespace(s, module)?;
                    if smoke {
                        running_smoke.set(true);
                        *dirty = true;
                        let _budget = arm.limit_execution(entry_timeout);
                        let function = Local::<Function>::try_from(get_prop(s, root, "runSmoke")?)
                            .map_err(|_| throw_type_error(s, "module must export a runSmoke function"))?;
                        let receiver = v8::undefined(s);
                        let result = function.call(s, receiver.into(), &[]).ok_or(PendingException)?;
                        string_value(s, result).map(|text| Ok(Some(text)))
                    } else {
                        let root = Global::new(s, root);
                        s.get_slot_mut::<ModuleRegistry>().expect("module registry installed").pending_root = Some(root);
                        Ok(Ok(None))
                    }
                }
            }
        }).map_err(|mut diag| {
            if running_smoke.get() {
                diag.phase = "runSmoke";
            }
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
        let format = self.limits().diagnostic_timeout;
        let max = self.limits().max_diagnostic_bytes;
        let mut ran_checkpoint = false;
        let diagnostics = self.enter("pending job", budget, Entry::Checkpoint, |s, arm, dirty| {
            ran_checkpoint = true;
            s.perform_microtask_checkpoint();
            ResizableBufferTracker::sweep(s);
            let errors = MicrotaskErrors::take(s);
            if s.is_execution_terminating() || arm.fired().is_some() {
                return Err(PendingException);
            }
            CallbackArena::sweep(s);
            BrandRegistry::sweep(s);
            if !errors.is_empty() {
                arm.begin_formatting(format);
                *dirty = true;
            }
            Ok(errors
                .into_iter()
                .take(if all_errors { usize::MAX } else { 1 })
                .map(|error| {
                    v8::scope!(let s, s);
                    let error = Local::new(s, error);
                    rejections::diagnostic(s, "pending job", error, max)
                })
                .collect())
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
        const PHASE: &str = "promise rejection";
        if !self.inner().rejections_dirty.get() {
            self.check_health(PHASE)?;
            return Ok(RejectionDrain::default());
        }
        let cap = self.limits().max_tracked_rejections;
        let max = self.limits().max_diagnostic_bytes;
        let end = entry_deadline(
            Instant::now(),
            self.limits().diagnostic_timeout,
            self.inner().enclosing_deadline.as_deref(),
        );
        self.enter(
            PHASE,
            self.limits().diagnostic_timeout,
            Entry::Drain,
            |s, _, dirty| {
                let format = Instant::now() < end;
                *dirty |= format;
                Ok(rejections::drain(s, cap, max, policy, format))
            },
        )?
    }

    pub fn memory_limit_bytes(&self) -> usize {
        self.limits().memory_limit_bytes
    }

    /// Backing-store budget remaining after V8's rounded managed heap limit.
    pub fn array_buffer_limit_bytes(&self) -> usize {
        self.inner().allocator.cap()
    }

    /// Samples V8 heap and backing-store usage without requesting garbage collection.
    pub fn memory_usage_bytes(&mut self) -> u64 {
        let inner = self.inner_mut();
        if let Some(_owner) = ThreadBusyGuard::try_acquire() {
            let entered = inner.isolate.enter();
            inner.sampled_memory_bytes = entered.raw.get_heap_statistics().used_heap_size() as u64;
            v8::scope!(let scope, entered.raw);
            ResizableBufferTracker::sweep(scope);
        }
        inner.sampled_memory_bytes + inner.allocator.live()
    }

    /// Collects garbage and samples memory on the owner thread without running
    /// pending microtasks or changing the recorded peak. Returns `None` during
    /// another runtime entry on this thread.
    pub fn collect_memory_usage_bytes(&mut self) -> Option<u64> {
        let _owner = ThreadBusyGuard::try_acquire()?;
        let inner = self.inner_mut();
        let entered = inner.isolate.enter();
        entered.raw.low_memory_notification();
        {
            v8::scope!(let scope, entered.raw);
            ResizableBufferTracker::sweep(scope);
        }
        inner.sampled_memory_bytes = entered.raw.get_heap_statistics().used_heap_size() as u64;
        Some(inner.sampled_memory_bytes + inner.allocator.live())
    }

    pub fn set_track_peak_memory(&mut self, enabled: bool) {
        self.inner_mut().track_peak_memory = enabled;
    }
    pub fn peak_memory_usage_bytes(&self) -> u64 {
        self.inner().peak_memory_bytes
    }
    pub fn array_buffer_live_bytes(&mut self) -> u64 {
        let inner = self.inner_mut();
        if let Some(_owner) = ThreadBusyGuard::try_acquire() {
            let entered = inner.isolate.enter();
            v8::scope!(let scope, entered.raw);
            ResizableBufferTracker::sweep(scope);
        }
        inner.allocator.live()
    }
    pub fn array_buffer_peak_bytes(&self) -> u64 {
        self.inner().allocator.peak()
    }
    pub fn stack_limit_bytes(&self) -> usize {
        self.limits().stack_limit_bytes
    }
    pub fn max_entry_duration(&self) -> Duration {
        self.inner().max_entry_duration
    }
    pub fn reset_max_entry_duration(&mut self) {
        self.inner_mut().max_entry_duration = Duration::ZERO;
    }

    fn check_health(&self, phase: &'static str) -> Result<(), Diagnostic> {
        let heap = self
            .inner()
            .heap
            .as_ref()
            .expect("heap callback registered");
        let cancelled = self.is_cancelled().then_some(FireReason::Cancelled);
        match termination(phase, heap.poisoned(), cancelled, false) {
            Some(diag) => Err(diag),
            None => Ok(()),
        }
    }

    fn enter<T>(
        &mut self,
        phase: &'static str,
        budget: Duration,
        entry: Entry,
        f: impl for<'s, 'i> FnOnce(&mut PinScope<'s, 'i>, &Arm<'_>, &mut bool) -> JsResult<T>,
    ) -> Result<T, Diagnostic> {
        let _owner = ThreadBusyGuard::acquire()?;
        self.inner().allocator.reset_entry();
        self.check_health(phase)?;
        let inner = self.inner_mut();
        let heap = inner.heap.as_ref().expect("heap callback registered");
        let start = Instant::now();
        let end = entry_deadline(start, budget, inner.enclosing_deadline.as_deref());
        if end <= start && !matches!(entry, Entry::Drain) {
            return Err(Diagnostic::new(
                DiagnosticKind::BudgetExceeded,
                phase,
                "entry deadline exceeded",
            ));
        }
        let marker = 0u8;
        let stack_limit = isolate_owner::entry_stack_limit(
            inner.stack_low,
            inner.limits.stack_limit_bytes,
            (&raw const marker) as usize,
        )?;
        let entered = inner.isolate.enter();
        isolate_owner::set_stack_limit(entered.raw, stack_limit);
        if !inner.pending_providers.is_empty() {
            let mut pending = std::mem::take(&mut inner.pending_providers);
            let changes = pending.len();
            let provider = pending.pop().expect("pending provider exists");
            let previous = entered
                .raw
                .get_slot_mut::<ModuleRegistry>()
                .expect("module registry installed")
                .replace_provider(provider, changes);
            catch_and_absorb(|| drop(previous));
            for superseded in pending {
                catch_and_absorb(|| drop(superseded));
            }
        }
        let reason = if matches!(entry, Entry::Drain) {
            FireReason::Formatting
        } else {
            FireReason::Timeout
        };
        let mut execution = Execution::new(
            entered.raw,
            inner
                .watchdog
                .as_ref()
                .expect("watchdog installed")
                .arm(end, reason),
        );
        match entry {
            Entry::Dirty | Entry::Module => inner.checkpoint_due = true,
            Entry::Checkpoint => inner.checkpoint_due = false,
            _ => {}
        }
        let result = {
            v8::scope!(let hs, &mut *execution.raw);
            let context = Local::new(
                hs,
                inner.context.as_ref().expect("runtime context installed"),
            );
            let scope = &mut v8::ContextScope::new(hs, context);
            v8::tc_scope!(let tc, scope);
            let result = f(tc, &execution.arm, &mut inner.checkpoint_due);
            let result = if let Some(diag) = termination(
                phase,
                heap.poisoned(),
                execution.arm.fired(),
                tc.has_terminated(),
            ) {
                drop(MicrotaskErrors::take(tc));
                Err(diag)
            } else {
                result.map_err(|_| {
                    if let Some(value) = tc.exception() {
                        inner.checkpoint_due = true;
                        let message = tc.message();
                        execution
                            .arm
                            .begin_formatting(inner.limits.diagnostic_timeout);
                        rejections::caught_diagnostic(
                            tc,
                            phase,
                            value,
                            message,
                            inner.limits.max_diagnostic_bytes,
                        )
                    } else {
                        Diagnostic::new(
                            DiagnosticKind::Engine,
                            phase,
                            "V8 returned no result and no exception",
                        )
                    }
                })
            };
            if CallbackArena::take_fault(tc) {
                Err(Diagnostic::new(
                    DiagnosticKind::Engine,
                    phase,
                    "internal native callback panic",
                ))
            } else {
                result
            }
        };
        let fired = execution.finish();
        let interruption = termination(phase, heap.poisoned(), fired, false);
        if matches!(entry, Entry::Module) {
            let modules = execution
                .raw
                .get_slot_mut::<ModuleRegistry>()
                .expect("module registry installed");
            let pending = modules.pending_root.take();
            if interruption.is_none()
                && result.is_ok()
                && let Some(root) = pending
            {
                modules.root = Some(root);
            }
        }
        if inner.track_peak_memory {
            inner.sampled_memory_bytes =
                execution.raw.get_heap_statistics().used_heap_size() as u64;
            v8::scope!(let scope, &mut *execution.raw);
            ResizableBufferTracker::sweep(scope);
            inner.peak_memory_bytes = inner
                .peak_memory_bytes
                .max(inner.sampled_memory_bytes + inner.allocator.live());
        }
        inner.max_entry_duration = inner.max_entry_duration.max(start.elapsed());
        if let Some(diag) = interruption {
            Err(diag)
        } else {
            result
        }
    }
}

fn drop_on_termination(s: &mut PinScope<'_, '_>, arm: &Arm<'_>) -> JsResult<()> {
    if s.is_execution_terminating() || arm.fired().is_some() {
        drop(MicrotaskErrors::take(s));
        Err(PendingException)
    } else {
        Ok(())
    }
}
fn decode(bytes: &[u8]) -> Result<Container<'_>, Diagnostic> {
    ensure_v8_initialized();
    Container::decode(bytes)
        .map_err(|err| Diagnostic::new(DiagnosticKind::Engine, "module evaluation", err))
}

impl Drop for JsRuntime {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            isolate_owner::retire(inner);
        }
    }
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        drop(self.watchdog.take());
        if let Some(mut raw) = self.isolate.take_entered() {
            dispose_entered(
                &mut raw,
                self.context.take(),
                self.heap.take(),
                std::mem::take(&mut self.pending_providers),
            );
            drop(raw);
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

    #[test]
    fn failed_bootstrap_releases_entered_roots_and_allows_another_runtime() {
        let mut parked = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let released = Rc::new(Cell::new(false));
        let observed = Rc::clone(&released);
        let error = JsRuntime::bootstrap(RuntimeLimits::default(), None, |s| {
            let callback = new_closure(s, |_, _, _| {})?;
            let root = Global::new(s, callback);
            register_teardown_hook(s, move || {
                drop(root);
                observed.set(true);
            })?;
            Err(v8_helpers::throw_error(s, "bootstrap rollback"))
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
        let error = JsRuntime::bootstrap(RuntimeLimits::default(), None, |s| {
            let callback = new_closure(s, |_, _, _| panic!("bootstrap callback failed"))?;
            let global = s.get_current_context().global(s);
            v8_helpers::set_method(s, global, "callback", callback)?;
            let result = v8_helpers::eval(s, "try { callback(); false } catch { true }")?;
            assert!(result.is_true(), "JS did not catch the callback exception");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind, DiagnosticKind::Engine);
        assert_eq!(error.message, "internal native callback panic");
    }
}
