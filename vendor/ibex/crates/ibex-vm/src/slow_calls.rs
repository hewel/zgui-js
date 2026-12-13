//! Slow-path closure, cell, native call, construct, and builtin FFI entry points.

use super::*;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_new_closure(
    state: *mut VmState,
    fn_id: u32,
    num_upvals: u32,
) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let Ok(ptr) = vm.alloc_gc(closure_size(num_upvals as u16)) else {
        vm.state.status = DISPATCH_OOM;
        return Value::UNDEFINED.raw();
    };
    let fproto = vm.roots.intrinsics.function_proto;
    unsafe {
        let raw = vm.heap.ptr_to_raw(ptr);
        let cl = raw as *mut ClosureCell;
        (*cl).header = CellHeader::new(CellKind::Closure, 0, num_upvals as u16, fn_id);
        (*cl).proto = fproto;
        (*cl).instance_shape = 0;
        (*cl).props = HeapPtr32::NULL;
        (*cl).module_id = vm.active_module;
        let uvs = core::slice::from_raw_parts_mut(
            raw.add(core::mem::size_of::<ClosureCell>()) as *mut SmallValue,
            num_upvals as usize,
        );
        uvs.fill(SmallValue::UNDEFINED);
    }
    Value::from_object(ptr).raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_new_closure1(
    state: *mut VmState,
    fn_id: u32,
    uv0_raw: u64,
) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let mut scope = vm.root_scope();
    let h_uv0 = scope.root(Value(uv0_raw));
    let Ok(ptr) = scope.vm().alloc_gc(closure_size(1)) else {
        scope.vm().state.status = DISPATCH_OOM;
        return Value::UNDEFINED.raw();
    };
    let fproto = scope.vm_ref().roots.intrinsics.function_proto;
    let active_mod = scope.vm_ref().active_module;
    unsafe {
        let raw = scope.vm_ref().heap.ptr_to_raw(ptr);
        let cl = raw as *mut ClosureCell;
        (*cl).header = CellHeader::new(CellKind::Closure, 0, 1, fn_id);
        (*cl).proto = fproto;
        (*cl).instance_shape = 0;
        (*cl).props = HeapPtr32::NULL;
        (*cl).module_id = active_mod;
        *(raw.add(core::mem::size_of::<ClosureCell>()) as *mut SmallValue) = SmallValue::UNDEFINED;
    }
    let h_cl = scope.root(Value::from_object(ptr));
    let uv0_live = scope.get(h_uv0);
    let sv_live = match scope.vm().pack_small_value(uv0_live) {
        Ok(s) => s,
        Err(_) => {
            scope.vm().state.status = DISPATCH_OOM;
            return Value::UNDEFINED.raw();
        }
    };
    let ptr_live = scope.get_ptr(h_cl);
    unsafe {
        let raw = scope.vm_ref().heap.ptr_to_raw(ptr_live);
        *(raw.add(core::mem::size_of::<ClosureCell>()) as *mut SmallValue) = sv_live;
    }
    scope.vm().heap.write_barrier_sv(ptr_live, sv_live);
    Value::from_object(ptr_live).raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_new_cell(state: *mut VmState, init_raw: u64) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let mut scope = vm.root_scope();
    let h_init = scope.root(Value(init_raw));
    let Ok(ptr) = scope.vm().alloc_gc(core::mem::size_of::<UpvalCell>()) else {
        scope.vm().state.status = DISPATCH_OOM;
        return Value::UNDEFINED.raw();
    };
    unsafe {
        let cell = scope.vm_ref().heap.ptr_to_raw(ptr) as *mut UpvalCell;
        (*cell).header = CellHeader::new(CellKind::UpvalCell, 0, 0, 0);
        (*cell).value = SmallValue::UNDEFINED;
        (*cell).pad = 0;
    }
    let h_cell = scope.root(Value::from_cell(ptr));
    let init_live = scope.get(h_init);
    let sv_live = match scope.vm().pack_small_value(init_live) {
        Ok(s) => s,
        Err(_) => {
            scope.vm().state.status = DISPATCH_OOM;
            return Value::UNDEFINED.raw();
        }
    };
    let ptr_live = scope.get_ptr(h_cell);
    unsafe {
        let cell = scope.vm_ref().heap.ptr_to_raw(ptr_live) as *mut UpvalCell;
        (*cell).value = sv_live;
    }
    scope.vm().heap.write_barrier_sv(ptr_live, sv_live);
    Value::from_cell(ptr_live).raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_store_cell(
    state: *mut VmState,
    cell_raw: u64,
    val_raw: u64,
) -> i32 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let cell_v = Value(cell_raw);
    let val_v = Value(val_raw);
    let Some(_ptr) = cell_v.as_ptr() else {
        return 0;
    };
    let mut scope = vm.root_scope();
    let h_cell = scope.root(cell_v);
    let _h_val = scope.root(val_v);
    let Ok(sv) = scope.vm().pack_small_value(val_v) else {
        scope.vm().state.status = DISPATCH_OOM;
        return 1;
    };
    let ptr_live = scope.get_ptr(h_cell);
    unsafe {
        let cell = scope.vm_ref().heap.ptr_to_raw(ptr_live) as *mut UpvalCell;
        (*cell).value = sv;
    }
    scope.vm().heap.write_barrier_sv(ptr_live, sv);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_box_double(state: *mut VmState, val: f64) -> u32 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    match vm.pack_small_value(Value::from_f64(val)) {
        Ok(sv) => sv.0,
        Err(_) => {
            vm.state.status = DISPATCH_OOM;
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_verify_fn(state: *mut VmState, fn_id: u32) -> *const u8 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    match vm.ensure_verified(fn_id) {
        Ok(ptr) => ptr,
        Err(_) => {
            vm.state.status = DISPATCH_VERIFY_ERR;
            core::ptr::null()
        }
    }
}

/// @ref LLP 0005.001#tier-1--rootscope-scope-branded-handlescope-and-from-space-poisoning — RootScope on native call slow paths
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_call_native(
    state: *mut VmState,
    callee_raw: u64,
    this_raw: u64,
    args_ptr: *const u64,
    argc: u32,
) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    vm.slow_call_cnt += 1;
    let mut scope = vm.root_scope();
    let h_callee = scope.root(Value(callee_raw));
    let h_this = scope.root(Value(this_raw));
    let n = argc as usize;
    let h_args = if n > 0 && !args_ptr.is_null() {
        let slice = unsafe { core::slice::from_raw_parts(args_ptr as *const Value, n) };
        scope.root_slice(slice)
    } else {
        scope.root_slice(&[])
    };

    let live_callee = scope.get(h_callee);
    let live_this = scope.get(h_this);
    let mut stack_args = [Value::UNDEFINED; 8];
    let mut heap_args: Option<crate::root::VmScratch<Value>> = None;
    let live_args: &[Value] = if n <= 8 {
        for (i, slot) in stack_args.iter_mut().enumerate().take(n) {
            *slot = scope.slice_get(h_args, i);
        }
        &stack_args[..n]
    } else {
        match scope.try_slice_to_scratch(h_args) {
            Ok(s) => {
                heap_args = Some(s);
                heap_args.as_ref().unwrap().as_slice()
            }
            Err(_) => {
                scope.vm().state.status = DISPATCH_OOM;
                return Value::UNDEFINED.raw();
            }
        }
    };
    let res = if live_callee.is_object() {
        let ptr = live_callee.as_ptr().unwrap();
        let hdr = unsafe { *(scope.vm_ref().heap.ptr_to_raw(ptr) as *const CellHeader) };
        match hdr.kind() {
            Some(CellKind::NativeFn) => {
                let (extra, aux, bound_cap, name_str) = unsafe {
                    let nf = &*(scope.vm_ref().heap.ptr_to_raw(ptr) as *const NativeFnCell);
                    (nf.header.extra, nf.header.aux(), nf.bound_cap, nf.name_str)
                };
                let bid = BuiltinId::from_u32(extra);
                scope.vm().slow_stats.record_native_call(extra);
                if bid.requires_new() {
                    Err(scope
                        .vm()
                        .make_type_error("Class constructor cannot be invoked without 'new'"))
                } else {
                    scope
                        .vm()
                        .dispatch_native(bid, aux, name_str, live_this, live_args, bound_cap)
                }
            }
            Some(CellKind::Proxy) => {
                crate::collections::proxy_apply(scope.vm(), ptr, live_this, live_args)
            }
            Some(CellKind::Closure) => scope.vm().call_value(live_callee, live_this, live_args),
            Some(CellKind::Object) if ptr == scope.vm_ref().roots.intrinsics.function_proto => Ok(Value::UNDEFINED),
            _ => Err(scope.vm().make_type_error("value is not a function")),
        }
    } else {
        Err(scope.vm().make_type_error("value is not a function"))
    };
    if let Some(s) = heap_args {
        s.release(&mut scope.vm().heap);
    }
    match res {
        Ok(v) => v.raw(),
        Err(exc) => {
            let vm = scope.vm();
            if vm.overdraw_exceeded || vm.timed_out || vm.state.status == DISPATCH_BUDGET {
                vm.state.status = DISPATCH_BUDGET;
            } else if vm.state.status != DISPATCH_OOM {
                set_throw(vm, exc);
            }
            Value::UNDEFINED.raw()
        }
    }
}

/// Estimate inline slot capacity for a constructor by counting distinct `PutById` property
/// atoms written to `this` (from `LoadThis` and `Mov` aliases) in its bytecode.
/// Returns `0` when no direct `this.<prop> = ...` stores exist; otherwise an even cap in `2..=32`.
fn estimate_ctor_inline_cap(code: &[u8]) -> u16 {
    let mut this_regs = [0u64; 4];
    let mut atoms = [0u16; 32];
    let mut n_atoms = 0usize;
    let mut pc = 0usize;
    while pc < code.len() {
        let Ok(inst) = ibex_bc::decode_inst(code, pc) else {
            break;
        };
        let op = inst.op;
        match op {
            ibex_bc::DecodedOp::LoadThis(dst) => {
                this_regs[(dst >> 6) as usize] |= 1u64 << (dst & 63);
            }
            ibex_bc::DecodedOp::Mov { dst, src } => {
                let is_this = (this_regs[(src >> 6) as usize] & (1u64 << (src & 63))) != 0;
                if is_this {
                    this_regs[(dst >> 6) as usize] |= 1u64 << (dst & 63);
                } else {
                    this_regs[(dst >> 6) as usize] &= !(1u64 << (dst & 63));
                }
            }
            ibex_bc::DecodedOp::PutById { obj, atom, .. } => {
                if (this_regs[(obj >> 6) as usize] & (1u64 << (obj & 63))) != 0
                    && !atoms[..n_atoms].contains(&atom)
                    && n_atoms < atoms.len()
                {
                    atoms[n_atoms] = atom;
                    n_atoms += 1;
                }
            }
            ibex_bc::DecodedOp::GetUpvals { dst, count, .. } => {
                for r in dst..dst.saturating_add(count) {
                    this_regs[(r >> 6) as usize] &= !(1u64 << (r & 63));
                }
            }
            _ => {
                if let Some(opcode) = ibex_bc::Opcode::from_u8(code[pc]) {
                    for operand in opcode.spec().operands {
                        if matches!(
                            operand.kind,
                            ibex_bc::OperandKind::RegDst | ibex_bc::OperandKind::RegInOut
                        ) {
                            let r = code[pc + operand.byte_offset as usize];
                            this_regs[(r >> 6) as usize] &= !(1u64 << (r & 63));
                        }
                    }
                }
            }
        }
        pc += inst.len;
    }
    if n_atoms == 0 {
        0
    } else {
        (((n_atoms as u16) + 1) & !1).clamp(2, 32)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_construct(
    state: *mut VmState,
    callee_raw: u64,
    args_ptr: *const u64,
    argc: u32,
) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let mut scope = vm.root_scope();
    let h_callee = scope.root(Value(callee_raw));
    let n = argc as usize;
    let h_args = if n > 0 && !args_ptr.is_null() {
        let slice = unsafe { core::slice::from_raw_parts(args_ptr as *const Value, n) };
        scope.root_slice(slice)
    } else {
        scope.root_slice(&[])
    };
    let live_callee = scope.get(h_callee);
    if !live_callee.is_object() {
        let err = scope.vm().make_type_error("constructor is not a function");
        set_throw(scope.vm(), err);
        return Value::UNDEFINED.raw();
    }
    let ptr = live_callee.as_ptr().unwrap();
    let hdr = unsafe { *(scope.vm_ref().heap.ptr_to_raw(ptr) as *const CellHeader) };
    scope.vm().slow_stats.record_construct(hdr);
    if hdr.kind() == Some(CellKind::Proxy) {
        let Ok(live_args) = scope.try_slice_to_scratch(h_args) else {
            scope.vm().state.status = DISPATCH_OOM;
            return Value::UNDEFINED.raw();
        };
        let nt = scope.get(h_callee);
        let out = crate::proxy::proxy_construct(scope.vm(), ptr, live_args.as_slice(), nt);
        live_args.release(&mut scope.vm().heap);
        return match out {
            Ok(v) => v.raw(),
            Err(exc) => {
                let vm = scope.vm();
                if vm.overdraw_exceeded || vm.timed_out || vm.state.status == DISPATCH_BUDGET {
                    vm.state.status = DISPATCH_BUDGET;
                } else if vm.state.status != DISPATCH_OOM {
                    set_throw(vm, exc);
                }
                Value::UNDEFINED.raw()
            }
        };
    }
    if hdr.kind() == Some(CellKind::NativeFn) {
        let (extra, aux, bound_cap, name_str) = unsafe {
            let nf = &*(scope.vm_ref().heap.ptr_to_raw(ptr) as *const NativeFnCell);
            (nf.header.extra, nf.header.aux(), nf.bound_cap, nf.name_str)
        };
        let bid = BuiltinId::from_u32(extra);
        if !bid.is_constructor(bound_cap) || matches!(bid, BuiltinId::BigIntCtor | BuiltinId::SymbolCtor) {
            let err = scope.vm().make_type_error("value is not a constructor");
            set_throw(scope.vm(), err);
            return Value::UNDEFINED.raw();
        }
        let mut stack_args = [Value::UNDEFINED; 8];
        let mut heap_args: Option<crate::root::VmScratch<Value>> = None;
        let live_args: &[Value] = if n <= 8 {
            for (i, slot) in stack_args.iter_mut().enumerate().take(n) {
                *slot = scope.slice_get(h_args, i);
            }
            &stack_args[..n]
        } else {
            match scope.try_slice_to_scratch(h_args) {
                Ok(s) => {
                    heap_args = Some(s);
                    heap_args.as_ref().unwrap().as_slice()
                }
                Err(_) => {
                    scope.vm().state.status = DISPATCH_OOM;
                    return Value::UNDEFINED.raw();
                }
            }
        };
        if bid == BuiltinId::StringCtor && live_args.first().is_some_and(|v| v.is_symbol()) {
            if let Some(s) = heap_args {
                s.release(&mut scope.vm().heap);
            }
            let err = scope
                .vm()
                .make_type_error("Cannot convert a Symbol value to a string");
            set_throw(scope.vm(), err);
            return Value::UNDEFINED.raw();
        }
        let res = if matches!(bid, BuiltinId::BigIntCtor | BuiltinId::SymbolCtor) {
            Err(scope.vm().make_type_error("BigInt or Symbol is not a constructor"))
        } else if bid == BuiltinId::RegExpCtor {
            let p = live_args.first().copied().unwrap_or(Value::UNDEFINED);
            let f = live_args.get(1).copied().unwrap_or(Value::UNDEFINED);
            scope.vm().construct_regexp_hook(p, f)
        } else if bid == BuiltinId::DateCtor {
            scope.vm().construct_date_hook(live_args)
        } else if bid == BuiltinId::BoundCallback {
            if let Some(crate::vm::BoundCallback::BoundFn {
                target,
                preset_args,
                ..
            }) = scope
                .vm_ref()
                .roots
                .bound_callbacks
                .get(bound_cap as usize)
                .cloned()
            {
                let mut combined = preset_args;
                combined.extend_from_slice(live_args);
                crate::es2024_wave2::construct_value(scope.vm(), target, &combined)
            } else {
                Err(scope.vm().make_type_error("value is not a constructor"))
            }
        } else if bid == BuiltinId::InvokeExternalNative {
            let callee_nt = scope.get(h_callee);
            let nt_root = scope.vm().push_root(callee_nt);
            let saved_ct = scope.vm_ref().construct_targets.len();
            scope.vm().construct_targets.push((0, nt_root));
            let r = scope
                .vm()
                .dispatch_native(bid, aux, name_str, Value::UNDEFINED, live_args, bound_cap);
            scope.vm().construct_targets.truncate(saved_ct);
            scope.vm().pop_roots(nt_root);
            r
        } else {
            scope
                .vm()
                .dispatch_native(bid, aux, name_str, Value::UNDEFINED, live_args, bound_cap)
        };
        let res = match res {
            Ok(v)
                if matches!(
                    bid,
                    BuiltinId::NumberCtor | BuiltinId::BooleanCtor | BuiltinId::StringCtor
                ) && !v.is_object() =>
            {
                crate::es2024_ops::box_primitive(scope.vm(), v)
            }
            other => other,
        };
        if let Some(s) = heap_args {
            s.release(&mut scope.vm().heap);
        }
        return settle_slow_call(scope.vm(), res);
    }
    if hdr.kind() == Some(CellKind::Closure) {
        let callee_v = scope.get(h_callee);
        if !crate::es2024_ops::is_constructor(scope.vm_ref(), callee_v) {
            let err = scope.vm().make_type_error("value is not a constructor");
            set_throw(scope.vm(), err);
            return Value::UNDEFINED.raw();
        }
        let proto_atom = scope.vm_ref().wk.prototype;
        let proto_val = get_prop_by_atom(scope.vm(), callee_v, proto_atom);
        let proto = if proto_val.is_object() {
            proto_val.as_ptr().unwrap()
        } else {
            scope.vm_ref().roots.intrinsics.object_proto
        };
        let proto_is_plain_obj = proto_val.is_object()
            && unsafe {
                (*(scope.vm_ref().heap.ptr_to_raw(proto) as *const CellHeader)).kind()
                    == Some(CellKind::Object)
            };
        let (cl_mod, cl_fn_id) = unsafe {
            let cl_ptr = scope.get(h_callee).as_ptr().unwrap();
            let cl = &*(scope.vm_ref().heap.ptr_to_raw(cl_ptr) as *const ClosureCell);
            (cl.module_id as usize, cl.header.extra as usize)
        };
        let cached_cap = scope
            .vm_ref()
            .modules
            .get(cl_mod)
            .and_then(|m| m.funcs.get(cl_fn_id))
            .map_or(0, |fm| fm.ctor_inline_cap);
        let static_est = if cached_cap != 0 {
            0
        } else {
            scope
                .vm_ref()
                .modules
                .get(cl_mod)
                .and_then(|m| {
                    let view = m.view();
                    m.func_metas
                        .get(cl_fn_id)
                        .and_then(|meta| view.function_code(meta))
                        .map(estimate_ctor_inline_cap)
                })
                .unwrap_or(0)
        };
        let init_cap = if cached_cap != 0 {
            cached_cap
        } else {
            static_est.max(12)
        };
        let Ok(inst) = alloc_object_with_proto(scope.vm(), proto, init_cap) else {
            scope.vm().state.status = DISPATCH_OOM;
            return Value::UNDEFINED.raw();
        };
        if proto_is_plain_obj {
            let root_sh =
                unsafe { (*(scope.vm_ref().heap.ptr_to_raw(inst) as *const CellHeader)).extra };
            let cl_live = scope.get(h_callee).as_ptr().unwrap();
            scope
                .vm()
                .cache_ctor_proto_shape(cl_live, proto_atom, root_sh);
        }
        let inst_v = Value::from_object(inst);
        let h_inst = scope.root(inst_v);
        let callee_live = scope.get(h_callee);
        let mut stack_args = [Value::UNDEFINED; 8];
        let mut heap_args: Option<crate::root::VmScratch<Value>> = None;
        let live_args: &[Value] = if n <= 8 {
            for (i, slot) in stack_args.iter_mut().enumerate().take(n) {
                *slot = scope.slice_get(h_args, i);
            }
            &stack_args[..n]
        } else {
            match scope.try_slice_to_scratch(h_args) {
                Ok(s) => {
                    heap_args = Some(s);
                    heap_args.as_ref().unwrap().as_slice()
                }
                Err(_) => {
                    scope.vm().state.status = DISPATCH_OOM;
                    return Value::UNDEFINED.raw();
                }
            }
        };
        let expected_fp = unsafe { scope.vm_ref().state.fp.add(1) as usize };
        let nt_root = scope.vm().push_root(callee_live);
        scope.vm().construct_targets.push((expected_fp, nt_root));
        let res = scope.vm().construct_closure(callee_live, inst_v, live_args);
        if let Some(s) = heap_args {
            s.release(&mut scope.vm().heap);
        }
        scope.vm().construct_targets.pop();
        scope.vm().pop_roots(nt_root);
        let inst_live = scope.get(h_inst);
        if let Ok(ret_v) = res {
            let used_inst = !ret_v.is_object() || ret_v == inst_live;
            // Monotonic high-water cap in `4..=32` (even); empty constructors keep 12 inline slots
            // because prototype-carrier constructors often receive properties afterward.
            let best_cap = if used_inst {
                let final_sh = unsafe {
                    (*(scope.vm_ref().heap.ptr_to_raw(inst_live.as_ptr().unwrap())
                        as *const ibex_heap::ObjectCell))
                        .header
                        .extra
                };
                let observed = scope.vm_ref().shapes.get(final_sh).prop_count;
                let raw_cap = observed.max(u32::from(static_est));
                if raw_cap == 0 {
                    Some(12u16)
                } else {
                    let cap = raw_cap.clamp(4, 32);
                    Some(((cap + 1) & !1).min(32) as u16)
                }
            } else if static_est != 0 {
                Some(static_est.clamp(4, 32))
            } else {
                None
            };
            if let Some(best_cap) = best_cap
                && let Some(m) = scope.vm().modules.get_mut(cl_mod)
                && let Some(fm) = m.funcs.get_mut(cl_fn_id)
                && (fm.ctor_inline_cap == 0 || best_cap > fm.ctor_inline_cap)
            {
                fm.ctor_inline_cap = best_cap;
            }
        }
        let mapped = res.map(|v| if v.is_object() { v } else { inst_live });
        return settle_slow_call(scope.vm(), mapped);
    }
    let err = scope.vm().make_type_error("constructor is not a function");
    set_throw(scope.vm(), err);
    Value::UNDEFINED.raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_call_builtin(
    state: *mut VmState,
    builtin_id: u32,
    args_ptr: *const u64,
    argc: u32,
) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    vm.slow_stats.record_builtin_call(builtin_id);
    let mut scope = vm.root_scope();
    let n = argc as usize;
    let h_args = if n > 0 && !args_ptr.is_null() {
        let slice = unsafe { core::slice::from_raw_parts(args_ptr as *const Value, n) };
        scope.root_slice(slice)
    } else {
        scope.root_slice(&[])
    };
    let mut stack_args = [Value::UNDEFINED; 8];
    let mut heap_args: Option<crate::root::VmScratch<Value>> = None;
    let live_args: &[Value] = if n <= 8 {
        for (i, slot) in stack_args.iter_mut().enumerate().take(n) {
            *slot = scope.slice_get(h_args, i);
        }
        &stack_args[..n]
    } else {
        match scope.try_slice_to_scratch(h_args) {
            Ok(s) => {
                heap_args = Some(s);
                heap_args.as_ref().unwrap().as_slice()
            }
            Err(_) => {
                scope.vm().state.status = DISPATCH_OOM;
                return Value::UNDEFINED.raw();
            }
        }
    };
    let bid = BuiltinId::from_u32(builtin_id);
    if !u16::try_from(builtin_id)
        .ok()
        .zip(u8::try_from(argc).ok())
        .is_some_and(|(b, a)| ibex_bc::is_allowed_call_builtin(b, a))
    {
        if let Some(s) = heap_args {
            s.release(&mut scope.vm().heap);
        }
        let err = scope.vm().make_type_error("forbidden internal builtin");
        set_throw(scope.vm(), err);
        return Value::UNDEFINED.raw();
    }
    let res = scope
        .vm()
        .dispatch_native(bid, 0, HeapPtr32::NULL, Value::UNDEFINED, live_args, 0);
    if let Some(s) = heap_args {
        s.release(&mut scope.vm().heap);
    }
    settle_slow_call(scope.vm(), res)
}

/// Unwind call frames looking for a matching `ExceptionHandler` in `[entry_fp ..= fp]`.
/// If found: updates `state->fp`, stores `exc` into `handler.exc_reg`, sets `state->status = DISPATCH_OK`,
/// and returns the handler's bytecode IP. If uncaught: sets `state->exception = exc`, `state->status = DISPATCH_THROW`,
/// and returns NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_throw(state: *mut VmState, exc_raw: u64) -> *const u8 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    let exc = Value(exc_raw);
    let mut fp = vm.state.fp;
    let entry_fp = vm.state.entry_fp;
    let mut throw_ip = vm.state.cur_ip;

    loop {
        let frame = unsafe { &*fp };
        let fn_id = frame.fn_id;
        let code_base = unsafe { (*vm.state.funcs.add(fn_id as usize)).code };
        if !code_base.is_null() && !throw_ip.is_null() && throw_ip >= code_base {
            let pc = (throw_ip as usize - code_base as usize) as u32;
            if let Some(h) = vm.lookup_exception_handler(fn_id, pc) {
                // Capture immutable throw-site VM frames BEFORE unwinding to catch handlers
                // for object exceptions (preserving real frames across async catch -> Promise
                // rejection, while avoiding primitive throw-loop amplification or stale matches).
                if exc.is_object()
                    && (vm.last_throw_frames.is_empty()
                        || vm.roots.last_throw_exc.raw() != exc.raw())
                {
                    vm.capture_throw_frames(exc);
                }
                vm.state.fp = fp;
                vm.state.status = DISPATCH_OK;
                unsafe {
                    *frame.regs.add(h.exc_reg as usize) = exc.raw();
                    return code_base.add(h.handler_pc as usize);
                }
            }
        }
        if fp == entry_fp {
            vm.sync_heap_from_state();
            vm.capture_throw_frames(exc);
            vm.state.exception = exc;
            vm.state.status = DISPATCH_THROW;
            return core::ptr::null();
        }
        // Unwind to caller frame: use exact calling instruction byte length (`call_len`),
        // falling back to 1 byte inside the calling instruction for AOT/OSR frames (`call_len == 0`).
        let back = if frame.call_len > 0 {
            frame.call_len as usize
        } else {
            1
        };
        throw_ip = if !frame.saved_ip.is_null() && (frame.saved_ip as usize) >= back {
            unsafe { frame.saved_ip.sub(back) }
        } else {
            core::ptr::null()
        };
        fp = unsafe { fp.sub(1) };
    }
}

/// Materialize a JS Array from incoming frame arguments `[start..argc]`.
/// Reads each argument directly from the GC-rooted `reg_stack` after allocating so GC stress is safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ibex_slow_new_rest_array(state: *mut VmState, start: u32) -> u64 {
    let mut vm_guard = unsafe { vm_from_state(state) };
    let vm: &mut Vm = &mut vm_guard;
    vm.sync_heap_from_state();
    let (reg_base_idx, argc) = unsafe {
        let fp = &*vm.state.fp;
        let base_addr = vm.roots.reg_stack.as_ptr() as usize;
        let idx = (fp.regs as usize - base_addr) / core::mem::size_of::<Value>();
        (idx, fp.argc as usize)
    };
    let start = start as usize;
    let count = argc.saturating_sub(start);
    let arr = match alloc_array(vm, count, ibex_heap::ElementsKind::PackedValues) {
        Ok(p) => p,
        Err(_) => {
            vm.state.status = DISPATCH_OOM;
            vm.sync_state_from_heap();
            return Value::UNDEFINED.raw();
        }
    };
    let root = vm.push_root(Value::from_object(arr));
    for i in 0..count {
        let val = vm.roots.reg_stack[reg_base_idx + start + i];
        if val.is_cell() {
            vm.pop_roots(root);
            vm.state.status = DISPATCH_VERIFY_ERR;
            vm.sync_state_from_heap();
            return Value::UNDEFINED.raw();
        }
        let arr_ptr = vm.root_at(root).as_ptr().unwrap();
        if crate::object::array_push(vm, arr_ptr, val).is_err() {
            vm.pop_roots(root);
            vm.state.status = DISPATCH_OOM;
            vm.sync_state_from_heap();
            return Value::UNDEFINED.raw();
        }
    }
    let out = vm.root_at(root);
    vm.pop_roots(root);
    vm.sync_state_from_heap();
    out.raw()
}
