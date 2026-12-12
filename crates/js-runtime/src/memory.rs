use ibex_vm::Vm;

use crate::{Diagnostic, DiagnosticKind};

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

pub(crate) fn oom(phase: &'static str) -> Diagnostic {
    Diagnostic::new(DiagnosticKind::Engine, phase, "out of memory")
}

pub(crate) fn buffer_quota(phase: &'static str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Engine,
        phase,
        "out of memory: ArrayBuffer allocation limit exceeded",
    )
}
