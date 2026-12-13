use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use ibex_vm::Vm;

use crate::{
    Diagnostic, DiagnosticKind, InterruptReason, JsResult, PendingException, js::Scope, memory,
};

pub(crate) fn cancelled(phase: &'static str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Interrupted,
        phase,
        "execution interrupted: cancelled",
    )
    .with_interrupt_reason(InterruptReason::Cancelled)
}

pub(crate) fn timeout(phase: &'static str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Interrupted,
        phase,
        "execution interrupted: timeout",
    )
    .with_interrupt_reason(InterruptReason::Timeout)
}

pub(crate) fn terminated(phase: &'static str) -> Diagnostic {
    Diagnostic::new(DiagnosticKind::Interrupted, phase, "execution interrupted")
        .with_interrupt_reason(InterruptReason::Terminated)
}

pub(crate) fn expired(vm: &Vm) -> bool {
    vm.timed_out()
        || vm
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
}

pub(crate) fn has_time(vm: &Vm) -> bool {
    !vm.budget_exhausted() && !expired(vm)
}

pub(crate) fn interruption(
    s: &Scope<'_, '_>,
    cancel: &AtomicBool,
    phase: &'static str,
    formatting: bool,
) -> Option<Diagnostic> {
    if s.vm.memory_exhausted() {
        Some(memory::fatal_oom(s.state, phase))
    } else if cancel.load(Ordering::Acquire)
        || s.vm.interrupted_abort() && !s.state.terminated.get()
    {
        Some(cancelled(phase))
    } else if s.state.terminated.get() {
        Some(terminated(phase))
    } else if !formatting && expired(s.vm) {
        Some(timeout(phase))
    } else if !formatting && s.vm.budget_exhausted() {
        Some(terminated(phase))
    } else {
        None
    }
}

pub(crate) fn shorten(vm: &mut Vm, budget: Duration) {
    if let Some(end) = Instant::now().checked_add(budget)
        && vm.deadline().is_none_or(|current| end < current)
    {
        vm.set_deadline(Some(end));
    }
}

/// Restore the outer deadline only if this phase ran without exhausting the VM.
pub(crate) fn with_limit<'s, 'i, T>(
    s: &mut Scope<'s, 'i>,
    budget: Duration,
    f: impl FnOnce(&mut Scope<'s, 'i>) -> JsResult<T>,
) -> JsResult<T> {
    let outer = s.vm.deadline();
    shorten(s.vm, budget);
    let result = f(s);
    if s.vm.check_deadline() || s.vm.budget_exhausted() {
        return Err(PendingException);
    }
    s.vm.set_deadline(outer);
    result
}
