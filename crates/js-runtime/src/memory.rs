use std::rc::Weak;

use ibex_vm::{Vm, VmError};

use crate::{Diagnostic, DiagnosticKind, JsResult, MemoryFailure, PendingException, State};

/// Smallest supported shared budget for the managed heap and ArrayBuffers.
pub const MIN_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Largest supported shared budget for the managed heap and ArrayBuffers.
pub const MAX_MEMORY_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

pub(crate) fn usage(vm: &Vm) -> usize {
    vm.heap.charged_bytes_with_nursery_ptr(vm.state.nursery_ptr)
}

pub(crate) fn buffer_bytes(vm: &Vm) -> usize {
    vm.heap.buffer_bytes()
}

pub(crate) fn peak_buffer_bytes(vm: &Vm) -> usize {
    vm.heap.peak_buffer_bytes()
}

pub(crate) fn check_budget(vm: &mut Vm, limit: usize) -> bool {
    !vm.memory_exhausted()
        && (usage(vm) <= limit || vm.collect_major().is_ok() && usage(vm) <= limit)
}

// load_entry_closure checks capacity internally, but its error also covers
// closure allocation. Only preflight separately when code might not fit.
pub(crate) fn check_entry_capacity(vm: &mut Vm, bytes: usize) -> JsResult<()> {
    if usage(vm).saturating_add(bytes) > vm.heap.max_heap_bytes {
        check_code_capacity(vm, bytes)?;
    }
    Ok(())
}

pub(crate) fn check_code_capacity(vm: &mut Vm, bytes: usize) -> JsResult<()> {
    if vm.memory_exhausted() {
        return Err(PendingException);
    }
    vm.check_code_capacity(bytes).map_err(|error| {
        // Ibex latches the same heap poison for code and managed allocations.
        // Eval enters through a VM-only callback, including during nested loads.
        if matches!(error, VmError::OutOfMemory)
            && let Some(state) = vm
                .host_seam_registry
                .as_deref()
                .and_then(|registry| registry.downcast_ref::<Weak<State>>())
                .and_then(Weak::upgrade)
        {
            state.code_budget_exceeded.set(true);
        }
        PendingException
    })
}

pub(crate) fn oom(phase: &'static str) -> Diagnostic {
    Diagnostic::new(DiagnosticKind::Engine, phase, "out of memory")
        .with_memory_failure(MemoryFailure::ManagedHeapExhausted)
}

pub(crate) fn fatal_oom(state: &State, phase: &'static str) -> Diagnostic {
    if state.code_budget_exceeded.get() {
        Diagnostic::new(DiagnosticKind::Engine, phase, "out of memory")
            .with_memory_failure(MemoryFailure::CodeBudgetExceeded)
    } else {
        oom(phase)
    }
}

pub(crate) fn buffer_quota(phase: &'static str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Engine,
        phase,
        "out of memory: ArrayBuffer allocation limit exceeded",
    )
    .with_memory_failure(MemoryFailure::BufferQuotaExceeded)
}
