//! ES2024 WeakRef builtins keep observed targets alive until the host ends the job.
//! Native weak handles bypass AddToKeptObjects.

use crate::vm::Vm;
use ibex_heap::{CellHeader, CellKind, WeakRefCell};
use ibex_value::{HeapPtr32, SmallValue, Value};

/// `new WeakRef(target)`: accepts any Object or non-registered Symbol per ES2024.
pub(crate) fn builtin_weakref_ctor(vm: &mut Vm, args: &[Value]) -> Result<Value, Value> {
    let target = args.first().copied().unwrap_or(Value::UNDEFINED);
    let (reference, live_target) = alloc_reference(vm, target)?;
    vm.keep_object(live_target);
    Ok(reference)
}

// Allocation can move the target, so return its relocated value too.
fn alloc_reference(vm: &mut Vm, target: Value) -> Result<(Value, Value), Value> {
    let valid = if target.is_object() {
        true
    } else if let Some(sym) = target.as_symbol() {
        !vm.symbols.registered.contains(&sym.0)
    } else {
        false
    };
    if !valid {
        return Err(vm.make_type_error("Invalid value used as weak reference target"));
    }

    let r_target = vm.push_root(target);
    let ptr = match vm.alloc_gc(core::mem::size_of::<WeakRefCell>()) {
        Ok(p) => p,
        Err(_) => {
            vm.pop_roots(r_target);
            return Err(vm.make_range_error("Out of memory"));
        }
    };
    let live_target = vm.root_at(r_target);
    vm.pop_roots(r_target);

    let sv = if let Some(tp) = live_target.as_ptr() {
        SmallValue::from_object(tp)
    } else if let Some(sym) = live_target.as_symbol() {
        SmallValue::from_symbol(sym)
    } else {
        SmallValue::UNDEFINED
    };

    let proto = vm.roots.intrinsics.weakref_proto;
    unsafe {
        let wr = vm.heap.ptr_to_raw(ptr) as *mut WeakRefCell;
        (*wr).header = CellHeader::new(CellKind::WeakRef, 0, 0, 0);
        (*wr).proto = proto;
        (*wr).target = sv;
        (*wr).props = HeapPtr32::NULL;
        (*wr).pad = 0;
    }
    Ok((Value::from_object(ptr), live_target))
}

/// `WeakRef.prototype.deref()`: returns the target object/symbol or `undefined` if cleared.
pub(crate) fn builtin_weakref_deref(vm: &mut Vm, this: Value) -> Result<Value, Value> {
    let Some(ptr) = this.as_ptr().filter(|_| this.is_object()) else {
        return Err(vm.make_type_error("WeakRef.prototype.deref requires a WeakRef receiver"));
    };
    let (is_wr, target_sv) = unsafe {
        let wr = &*(vm.heap.ptr_to_raw(ptr) as *const WeakRefCell);
        (wr.header.kind() == Some(CellKind::WeakRef), wr.target)
    };
    if !is_wr {
        return Err(vm.make_type_error("WeakRef.prototype.deref requires a WeakRef receiver"));
    }
    let target = vm.unpack_small_value(target_sv);
    if !target.is_undefined() {
        vm.keep_object(target);
    }
    Ok(target)
}

impl Vm {
    fn keep_object(&mut self, target: Value) {
        let kept = &mut self.roots.kept_objects;
        if kept.last() == Some(&target) {
            return;
        }
        let capacity = kept.capacity();
        kept.push(target);
        if kept.capacity() != capacity {
            let _ = self.sync_kernel_aux_bytes();
        }
    }

    /// Allocate a host weak handle without retaining its target for the job.
    pub fn alloc_weak_ref(&mut self, target: Value) -> Result<Value, Value> {
        alloc_reference(self, target).map(|(reference, _)| reference)
    }

    /// Read the target of a `WeakRef` without throwing (`None` if not a WeakRef or already cleared).
    pub fn deref_weak_ref(&self, wr: Value) -> Option<Value> {
        let ptr = wr.as_ptr().filter(|_| wr.is_object())?;
        let cell = unsafe { &*(self.heap.ptr_to_raw(ptr) as *const WeakRefCell) };
        if cell.header.kind() != Some(CellKind::WeakRef) {
            return None;
        }
        let target = self.unpack_small_value(cell.target);
        if target.is_undefined() {
            None
        } else {
            Some(target)
        }
    }
}
