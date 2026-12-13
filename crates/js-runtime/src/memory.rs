use std::rc::Weak;

use ibex_vm::{Vm, VmError};

use crate::{Diagnostic, DiagnosticKind, JsResult, MemoryFailure, PendingException, State};

/// Disjoint parts of the VM charge. `total_charged_bytes` is the sum of the
/// other five fields; `managed_heap_bytes` includes all remaining heap and
/// auxiliary allocations after subtracting buffers, code, tables and caches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JsMemoryBreakdown {
    pub total_charged_bytes: u64,
    pub managed_heap_bytes: u64,
    pub array_buffer_bytes: u64,
    pub bytecode_bytes: u64,
    pub module_metadata_bytes: u64,
    pub inline_cache_bytes: u64,
}

pub(crate) fn breakdown(vm: &Vm) -> JsMemoryBreakdown {
    let total_charged_bytes = usage(vm) as u64;
    let array_buffer_bytes = buffer_bytes(vm) as u64;
    let bytecode_bytes = vm.module_bytecode_bytes() as u64;
    let module_metadata_bytes = vm.module_metadata_bytes() as u64;
    let inline_cache_bytes = vm.module_pic_bytes() as u64;
    JsMemoryBreakdown {
        total_charged_bytes,
        managed_heap_bytes: total_charged_bytes
            - array_buffer_bytes
            - bytecode_bytes
            - module_metadata_bytes
            - inline_cache_bytes,
        array_buffer_bytes,
        bytecode_bytes,
        module_metadata_bytes,
        inline_cache_bytes,
    }
}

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
