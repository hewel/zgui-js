//! Fuel-safe zero-frame fast paths for common bundler interop getters invoked via
//! `descriptor::invoke_getter`:
//! 1. Bun `__toESM` (`BoundFn(__accessProp)`):
//!    `[LoadThis r_t, GetByVal r_o r_t r0, Ret r_o]` (8B)
//! 2. Bun `__exportCjs` (`upval_box[idx]` / live mutable export binding):
//!    - `[GetUpval r_b uv, GetByIdx r_o r_b idx, Ret r_o]` (9B, IBC v2 fused index)
//!    - `[GetUpval r_b uv, LoadZero r_z, GetByVal r_o r_b r_z, Ret r_o]` (11B)
//!    - `[GetUpval r_c uv, LoadCell r_o r_c, Ret r_o]` (8B, live mutable `() => $export`)
//!
//! Every hit charges deterministic runtime fuel (`Vm::charge_runtime_fuel(1)`) and only
//! short-circuits non-recursive own-data / dense-array-slot / initialized-cell reads;
//! proxies, prototype lookups, nested/circular accessors, sparse arrays, TDZ cells,
//! profiler hooks, and OOM states fall back to `Vm::call_value` for exact ECMAScript semantics.
//! Because no JS call frame is pushed, hits at the exact `max_frames` boundary succeed
//! without throwing `RangeError` (non-recursive leaf reads only).

use crate::builtins::BuiltinId;
use crate::callbacks::BoundCallback;
use crate::object::{array_get, array_has, read_own_slot};
use crate::shape::PROP_ACCESSOR;
use crate::string::{is_all_ascii, string_parts};
use crate::vm::Vm;
use ibex_bc::{FUNC_FLAG_ASYNC, FUNC_FLAG_CLASS_CTOR, FUNC_FLAG_GENERATOR, Opcode};
use ibex_heap::{
    CellHeader, CellKind, ClosureCell, FLAG_ARRAY_HAS_INDEX_PROPS, NativeFnCell, UpvalCell,
};
use ibex_value::{HeapPtr32, SmallValue, Value};

const NON_SIMPLE_GETTER_FLAGS: u16 = FUNC_FLAG_CLASS_CTOR | FUNC_FLAG_ASYNC | FUNC_FLAG_GENERATOR;

/// Verify `(mod_id, fn_id)` if needed and return `(num_params, code_len, code_ptr)` when
/// eligible for zero-frame getter specialization (non-constructor, non-async, non-generator).
#[inline]
fn verified_simple_code(vm: &mut Vm, mod_id: u32, fn_id: u32) -> Option<(u16, u32, *const u8)> {
    let (flags, num_params, code_len) = {
        let m = vm.modules.get(mod_id as usize)?;
        let fm = m.func_metas.get(fn_id as usize)?;
        (fm.flags, fm.num_params, fm.code_len)
    };
    if (flags & NON_SIMPLE_GETTER_FLAGS) != 0 {
        return None;
    }
    let code_ptr = vm.ensure_verified_in(mod_id, fn_id).ok()?;
    Some((num_params, code_len, code_ptr))
}

#[inline]
fn read_closure_upval(vm: &Vm, cl_ptr: HeapPtr32, cl_hdr: CellHeader, uv_idx: u8) -> Option<Value> {
    if (uv_idx as usize) >= (cl_hdr.aux() as usize) {
        return None;
    }
    let sv = unsafe {
        let slots = vm
            .heap
            .ptr_to_raw(cl_ptr)
            .add(core::mem::size_of::<ClosureCell>()) as *const SmallValue;
        *slots.add(uv_idx as usize)
    };
    Some(vm.unpack_small_value(sv))
}

#[inline]
fn try_bound_access_prop(
    vm: &mut Vm,
    target: Value,
    this_arg: Value,
    key: Value,
) -> Option<Result<Value, Value>> {
    if !target.is_object() || !this_arg.is_object() || !key.is_string() {
        return None;
    }
    let target_ptr = target.as_ptr()?;
    let target_raw = vm.heap.ptr_to_raw(target_ptr);
    let target_hdr = unsafe { *(target_raw as *const CellHeader) };
    if target_hdr.kind() != Some(CellKind::Closure) {
        return None;
    }
    let (fn_id, mod_id) = unsafe {
        let cl = &*(target_raw as *const ClosureCell);
        (cl.header.extra, cl.module_id)
    };
    let (num_params, code_len, code_ptr) = verified_simple_code(vm, mod_id, fn_id)?;
    if num_params < 1 || code_len != 8 {
        return None;
    }
    // Match exact 8-byte pattern:
    //   LoadThis r_this (2B) | GetByVal r_out, r_this, r0 (4B) | Ret r_out (2B)
    let code = unsafe { core::slice::from_raw_parts(code_ptr, 8) };
    let r_this = code[1];
    let r_out = code[3];
    if code[0] != Opcode::LoadThis as u8
        || r_this == 0
        || code[2] != Opcode::GetByVal as u8
        || code[4] != r_this
        || code[5] != 0
        || code[6] != Opcode::Ret as u8
        || code[7] != r_out
    {
        return None;
    }

    let obj_ptr = this_arg.as_ptr()?;
    let obj_hdr = unsafe { *(vm.heap.ptr_to_raw(obj_ptr) as *const CellHeader) };
    if obj_hdr.kind() != Some(CellKind::Object) {
        return None;
    }
    let key_ptr = key.as_ptr()?;
    let atom = {
        let (raw, is_two_byte, _, _) = unsafe { string_parts(&vm.heap, key_ptr) };
        if is_two_byte || !is_all_ascii(raw) {
            return None;
        }
        let s = unsafe { core::str::from_utf8_unchecked(raw) };
        vm.roots.atoms.lookup(s)?
    };
    let desc = vm.shapes.lookup(obj_hdr.extra, atom)?;
    if (desc.attrs & PROP_ACCESSOR) != 0 {
        return None;
    }
    if vm.charge_runtime_fuel(1).is_err() {
        return Some(Err(Value::UNDEFINED));
    }
    Some(Ok(read_own_slot(vm, obj_ptr, desc.slot)))
}

#[inline]
fn try_closure_export_getter(
    vm: &mut Vm,
    cl_ptr: HeapPtr32,
    cl_hdr: CellHeader,
) -> Option<Result<Value, Value>> {
    let (fn_id, mod_id) = unsafe {
        let cl = &*(vm.heap.ptr_to_raw(cl_ptr) as *const ClosureCell);
        (cl.header.extra, cl.module_id)
    };
    let (_num_params, code_len, code_ptr) = verified_simple_code(vm, mod_id, fn_id)?;
    match code_len {
        // 8B: GetUpval r_cell, uv (3B) | LoadCell r_out, r_cell (3B) | Ret r_out (2B)
        8 => {
            let code = unsafe { core::slice::from_raw_parts(code_ptr, 8) };
            let r_cell = code[1];
            let uv_idx = code[2];
            let r_out = code[4];
            if code[0] != Opcode::GetUpval as u8
                || code[3] != Opcode::LoadCell as u8
                || code[5] != r_cell
                || code[6] != Opcode::Ret as u8
                || code[7] != r_out
            {
                return None;
            }
            let cell_val = read_closure_upval(vm, cl_ptr, cl_hdr, uv_idx)?;
            if !cell_val.is_cell() {
                return None;
            }
            let cell_ptr = cell_val.as_ptr()?;
            let cell_raw = vm.heap.ptr_to_raw(cell_ptr);
            let cell_hdr = unsafe { *(cell_raw as *const CellHeader) };
            if cell_hdr.kind() != Some(CellKind::UpvalCell) {
                return None;
            }
            let sv = unsafe { (*(cell_raw as *const UpvalCell)).value };
            // TDZ (uninitialized `let`/`const`) must fall back so ReferenceError is thrown.
            if sv == SmallValue::EMPTY {
                return None;
            }
            if vm.charge_runtime_fuel(1).is_err() {
                return Some(Err(Value::UNDEFINED));
            }
            Some(Ok(vm.unpack_small_value(sv)))
        }
        // 9B: GetUpval r_box, uv (3B) | GetByIdx r_out, r_box, idx (4B) | Ret r_out (2B)
        9 => {
            let code = unsafe { core::slice::from_raw_parts(code_ptr, 9) };
            let r_box = code[1];
            let uv_idx = code[2];
            let r_out = code[4];
            if code[0] != Opcode::GetUpval as u8
                || code[3] != Opcode::GetByIdx as u8
                || code[5] != r_box
                || code[7] != Opcode::Ret as u8
                || code[8] != r_out
            {
                return None;
            }
            read_dense_upval_array_slot(vm, cl_ptr, cl_hdr, uv_idx, usize::from(code[6]))
        }
        // 11B: GetUpval r_box, uv (3B) | LoadZero r_z (2B) | GetByVal r_out, r_box, r_z (4B) | Ret r_out (2B)
        11 => {
            let code = unsafe { core::slice::from_raw_parts(code_ptr, 11) };
            let r_box = code[1];
            let uv_idx = code[2];
            let r_zero = code[4];
            let r_out = code[6];
            if code[0] != Opcode::GetUpval as u8
                || code[3] != Opcode::LoadZero as u8
                || r_box == r_zero
                || code[5] != Opcode::GetByVal as u8
                || code[7] != r_box
                || code[8] != r_zero
                || code[9] != Opcode::Ret as u8
                || code[10] != r_out
            {
                return None;
            }
            read_dense_upval_array_slot(vm, cl_ptr, cl_hdr, uv_idx, 0)
        }
        _ => None,
    }
}

#[inline]
fn read_dense_upval_array_slot(
    vm: &mut Vm,
    cl_ptr: HeapPtr32,
    cl_hdr: CellHeader,
    uv_idx: u8,
    idx: usize,
) -> Option<Result<Value, Value>> {
    let box_val = read_closure_upval(vm, cl_ptr, cl_hdr, uv_idx)?;
    if !box_val.is_object() {
        return None;
    }
    let box_ptr = box_val.as_ptr()?;
    let box_hdr = unsafe { *(vm.heap.ptr_to_raw(box_ptr) as *const CellHeader) };
    if box_hdr.kind() != Some(CellKind::Array)
        || (box_hdr.meta & FLAG_ARRAY_HAS_INDEX_PROPS) != 0
        || !array_has(vm, box_ptr, idx)
    {
        return None;
    }
    if vm.charge_runtime_fuel(1).is_err() {
        return Some(Err(Value::UNDEFINED));
    }
    Some(Ok(array_get(vm, box_ptr, idx)))
}

/// Attempt a fuel-safe zero-frame getter read for recognized bundler interop getter shapes.
/// Returns `None` whenever the full `Vm::call_value` path is required.
#[inline]
pub(crate) fn try_invoke_getter_fast(vm: &mut Vm, getter: Value) -> Option<Result<Value, Value>> {
    if !getter.is_object() || vm.profiler.is_some() || vm.memory_exhausted() {
        return None;
    }
    let ptr = getter.as_ptr()?;
    let raw = vm.heap.ptr_to_raw(ptr);
    let hdr = unsafe { *(raw as *const CellHeader) };
    match hdr.kind() {
        Some(CellKind::NativeFn) => {
            let (extra, cb_id) = unsafe {
                let nf = &*(raw as *const NativeFnCell);
                (nf.header.extra, nf.bound_cap as usize)
            };
            if extra != BuiltinId::BoundCallback as u32 {
                return None;
            }
            let (target, this_arg, key) = match vm.roots.bound_callbacks.get(cb_id)? {
                BoundCallback::BoundFn {
                    target,
                    this_arg,
                    preset_args,
                } if preset_args.len() == 1 => (*target, *this_arg, preset_args[0]),
                _ => return None,
            };
            try_bound_access_prop(vm, target, this_arg, key)
        }
        Some(CellKind::Closure) => try_closure_export_getter(vm, ptr, hdr),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::{VmConfig, VmError};

    fn run_js_with_cfg(src: &str, cfg: VmConfig) -> Result<(Vm, Value), VmError> {
        let ibc = ibex_compile::compile_source(src, &ibex_compile::CompileOptions::default())
            .expect("compile_source failed");
        let mut vm = Vm::new(cfg).expect("Vm::new failed");
        vm.run_module(ibc)?;
        let a = vm.roots.atoms.intern("__out");
        let g = Value::from_object(vm.roots.intrinsics.global_obj);
        let res = crate::object::get_prop_by_atom(&mut vm, g, a);
        Ok((vm, res))
    }

    fn run_js(src: &str, fuel_budget: u64) -> Result<(Vm, Value), VmError> {
        run_js_with_cfg(
            src,
            VmConfig {
                lockdown: false,
                fuel_budget,
                ..VmConfig::default()
            },
        )
    }

    #[test]
    fn to_esm_bound_access_prop_fast_path_and_live_updates() {
        let src = r#"
            function __accessProp(key) { return this[key]; }
            const mod = { count: 41, label: "ok" };
            const ns = {};
            const gCount = __accessProp.bind(mod, "count");
            Object.defineProperty(ns, "count", { get: gCount, enumerable: true });
            Object.defineProperty(ns, "label", { get: __accessProp.bind(mod, "label"), enumerable: true });
            let sum = ns.count;
            mod.count = 100;
            sum += ns.count;
            globalThis.__out = [ns.label + ":" + sum, gCount];
        "#;
        let (mut vm, pair) = run_js(src, u64::MAX).expect("should succeed");
        let arr_ptr = pair.as_ptr().unwrap();
        let out = crate::object::array_get(&vm, arr_ptr, 0);
        let getter = crate::object::array_get(&vm, arr_ptr, 1);
        assert_eq!(vm.format_value(out), "ok:141");
        assert!(vm.fuel_spent() > 0);
        // Directly assert the zero-frame fast path recognizes the compiled getter and charges 1 fuel.
        let fuel_before = vm.fuel_spent();
        let fast = try_invoke_getter_fast(&mut vm, getter)
            .expect("expected __toESM BoundFn(__accessProp) to hit zero-frame fast path")
            .expect("fast getter read should succeed");
        assert_eq!(fast.as_f64(), Some(100.0));
        assert_eq!(vm.fuel_spent(), fuel_before + 1);
    }

    #[test]
    fn export_cjs_upval_box_and_live_cell_fast_paths() {
        // 1. upval_box[0] (`[GetUpval, GetByIdx, Ret]`)
        let src = r#"
            function makeGetter(box) {
                return function() { return box[0]; };
            }
            const box = [10];
            const ns = {};
            const gDef = makeGetter(box);
            Object.defineProperty(ns, "default", { get: gDef, enumerable: true });
            const a = ns.default;
            box[0] = 32;
            const b = ns.default;
            globalThis.__out = [a + b, gDef];
        "#;
        let (mut vm, pair) = run_js(src, u64::MAX).expect("should succeed");
        let arr_ptr = pair.as_ptr().unwrap();
        let sum = crate::object::array_get(&vm, arr_ptr, 0);
        let getter = crate::object::array_get(&vm, arr_ptr, 1);
        assert_eq!(sum.as_f64(), Some(42.0));
        let fuel_before = vm.fuel_spent();
        let fast = try_invoke_getter_fast(&mut vm, getter)
            .expect("expected upval_box[0] to hit zero-frame fast path")
            .expect("fast getter read should succeed");
        assert_eq!(fast.as_f64(), Some(32.0));
        assert_eq!(vm.fuel_spent(), fuel_before + 1);

        // 2. Live mutable binding (`() => $export`, `[GetUpval, LoadCell, Ret]`)
        let cell_src = r#"
            function makeLive() {
                let val = 5;
                const ns = {};
                const g = () => val;
                Object.defineProperty(ns, "v", { get: g, enumerable: true });
                const first = ns.v;
                val = 99;
                const second = ns.v;
                return [first + second, g];
            }
            globalThis.__out = makeLive();
        "#;
        let (mut vm, pair) = run_js(cell_src, u64::MAX).expect("live cell");
        let arr_ptr = pair.as_ptr().unwrap();
        assert_eq!(
            crate::object::array_get(&vm, arr_ptr, 0).as_f64(),
            Some(104.0)
        );
        let g_cell = crate::object::array_get(&vm, arr_ptr, 1);
        let fuel_before = vm.fuel_spent();
        let fast = try_invoke_getter_fast(&mut vm, g_cell)
            .expect("expected () => mutableExport to hit zero-frame fast path")
            .expect("fast cell getter should succeed");
        assert_eq!(fast.as_f64(), Some(99.0));
        assert_eq!(vm.fuel_spent(), fuel_before + 1);

        // 3. Explicit 11-byte `[GetUpval, LoadZero, GetByVal, Ret]` bytecode pattern
        let mut mb = ibex_bc::ModuleBuilder::new();
        let s_box0 = mb.intern_string("box0");
        let s_entry = mb.intern_string("<entry>");
        let mut fe = ibex_bc::Emitter::new();
        fe.emit_u8_u8(Opcode::GetUpval, 0, 0);
        fe.emit_u8(Opcode::LoadZero, 1);
        fe.emit_u8_u8_u8(Opcode::GetByVal, 0, 0, 1);
        fe.emit_u8(Opcode::Ret, 0);
        let getter_fn = mb.add_function(ibex_bc::FuncBuild {
            name_str: s_box0,
            num_regs: 2,
            num_params: 0,
            num_ics: 0,
            num_upvalues: 1,
            flags: 0,
            code: fe.finish(),
            handlers: vec![],
        });
        let mut entry = ibex_bc::Emitter::new();
        entry.emit_u8_u16(Opcode::NewArray, 0, 1);
        entry.emit_u8_i8(Opcode::LoadI8, 1, 77);
        entry.emit_u8_u8(Opcode::ArrayPush, 0, 1);
        entry.emit_u8_u16_u8(Opcode::NewClosure1, 2, getter_fn, 0);
        entry.emit_u8(Opcode::Ret, 2);
        let entry_fn = mb.add_function(ibex_bc::FuncBuild {
            name_str: s_entry,
            num_regs: 3,
            num_params: 0,
            num_ics: 0,
            num_upvalues: 0,
            flags: 0,
            code: entry.finish(),
            handlers: vec![],
        });
        mb.set_entry(u32::from(entry_fn));
        let ibc = mb.finish();
        let mut vm = Vm::new(VmConfig::default()).unwrap();
        let cl = vm.run_module(ibc).unwrap();
        let fuel_before = vm.fuel_spent();
        let fast = try_invoke_getter_fast(&mut vm, cl)
            .expect("expected 11-byte [GetUpval, LoadZero, GetByVal, Ret] fast path")
            .expect("fast 11B getter should succeed");
        assert_eq!(fast.as_f64(), Some(77.0));
        assert_eq!(vm.fuel_spent(), fuel_before + 1);
    }

    #[test]
    fn getter_fast_paths_enforce_fuel_budget_and_halt_deterministically() {
        let to_esm_src = r#"
            function __accessProp(key) { return this[key]; }
            const mod = { x: 1 };
            const ns = {};
            Object.defineProperty(ns, "x", { get: __accessProp.bind(mod, "x"), enumerable: true });
            let acc = 0;
            for (let i = 0; i < 10000; i++) acc += ns.x;
            globalThis.__out = acc;
        "#;
        let err = run_js(to_esm_src, 200)
            .err()
            .expect("must exceed fuel budget");
        assert!(matches!(err, VmError::BudgetExceeded), "got {err:?}");

        let export_cjs_src = r#"
            function makeGetter(box) {
                return function() { return box[0]; };
            }
            const box = [1];
            const ns = {};
            Object.defineProperty(ns, "default", { get: makeGetter(box), enumerable: true });
            let acc = 0;
            for (let i = 0; i < 10000; i++) acc += ns.default;
            globalThis.__out = acc;
        "#;
        let err = run_js(export_cjs_src, 200)
            .err()
            .expect("must exceed fuel budget");
        assert!(matches!(err, VmError::BudgetExceeded), "got {err:?}");

        // Direct invoke_getter under zero remaining fuel must refuse with DISPATCH_BUDGET.
        let setup_src = r#"
            function __accessProp(key) { return this[key]; }
            const mod = { x: 7 };
            const ns = {};
            Object.defineProperty(ns, "x", { get: __accessProp.bind(mod, "x"), enumerable: true });
            globalThis.__out = ns;
        "#;
        let (mut vm, ns) = run_js(setup_src, u64::MAX).expect("setup");
        let atom = vm.roots.atoms.intern("x");
        vm.set_fuel_budget(0);
        let res = crate::object::get_prop_result(&mut vm, ns, atom, None);
        assert!(res.is_err());
        assert_eq!(vm.state.status, crate::abi::DISPATCH_BUDGET);
    }

    #[test]
    fn getter_fast_paths_fall_back_for_circular_proxy_prototype_and_sparse_cases() {
        // 1. Circular bound getter must throw RangeError (never overflow native stack).
        let circular = r#"
            function __accessProp(key) { return this[key]; }
            const o = {};
            Object.defineProperty(o, "x", { get: __accessProp.bind(o, "x") });
            let caught = "";
            try { o.x; } catch (e) { caught = e.name; }
            globalThis.__out = caught;
        "#;
        let (mut vm, val) = run_js_with_cfg(
            circular,
            VmConfig {
                lockdown: false,
                max_frames: 32,
                ..VmConfig::default()
            },
        )
        .expect("circular");
        assert_eq!(vm.format_value(val), "RangeError");

        // 2. Inherited prototype property & Proxy target on __toESM.
        let proto_and_proxy = r#"
            function __accessProp(key) { return this[key]; }
            const proto = { inherited: 12 };
            const child = Object.create(proto);
            const prox = new Proxy({ p: 30 }, { get(t, k) { return t[k] + 5; } });
            const ns = {};
            Object.defineProperty(ns, "a", { get: __accessProp.bind(child, "inherited") });
            Object.defineProperty(ns, "b", { get: __accessProp.bind(prox, "p") });
            globalThis.__out = ns.a + ns.b;
        "#;
        let (_vm, val) = run_js(proto_and_proxy, u64::MAX).expect("proto & proxy");
        assert_eq!(val.as_f64(), Some(47.0));

        // 3. Sparse array & custom index-0 getter on __exportCjs.
        let sparse_and_accessor = r#"
            function makeGetter(box) { return function() { return box[0]; }; }
            const arrWithGetter = [];
            let calls = 0;
            Object.defineProperty(arrWithGetter, 0, { get() { calls++; return 88; } });
            const ns = {};
            Object.defineProperty(ns, "g", { get: makeGetter(arrWithGetter) });
            const v = ns.g;
            globalThis.__out = v * 10 + calls;
        "#;
        let (_vm, val) = run_js(sparse_and_accessor, u64::MAX).expect("sparse/accessor");
        assert_eq!(val.as_f64(), Some(881.0));

        // 4. Array hole falls back so Array.prototype[0] is observed.
        let hole_proto = r#"
            function makeGetter(box) { return function() { return box[0]; }; }
            const box = new Array(1);
            Array.prototype[0] = 55;
            try {
                const ns = {};
                Object.defineProperty(ns, "h", { get: makeGetter(box) });
                globalThis.__out = ns.h;
            } finally {
                delete Array.prototype[0];
            }
        "#;
        let (_vm, val) = run_js(hole_proto, u64::MAX).expect("hole with prototype");
        assert_eq!(val.as_f64(), Some(55.0));

        // 5. TDZ live binding getter falls back so ReferenceError is thrown.
        let tdz_src = r#"
            let caught = "";
            {
                const ns = {};
                Object.defineProperty(ns, "v", { get: () => lateVal });
                try { ns.v; } catch (e) { caught = e.name; }
                let lateVal = 123;
                void lateVal;
            }
            globalThis.__out = caught;
        "#;
        let (mut vm, val) = run_js(tdz_src, u64::MAX).expect("tdz");
        assert_eq!(vm.format_value(val), "ReferenceError");

        // 6. Hand-assembled 0-param `[LoadThis r1; GetByVal r2, r1, r0; Ret r2]` must NOT
        //    use the bound preset arg because `num_params == 0` leaves r0 as undefined.
        let mut mb = ibex_bc::ModuleBuilder::new();
        let s_zero = mb.intern_string("zero_param");
        let s_entry = mb.intern_string("<entry>");
        let mut fe = ibex_bc::Emitter::new();
        fe.emit_u8(Opcode::LoadThis, 1);
        fe.emit_u8_u8_u8(Opcode::GetByVal, 2, 1, 0);
        fe.emit_u8(Opcode::Ret, 2);
        let zero_fn = mb.add_function(ibex_bc::FuncBuild {
            name_str: s_zero,
            num_regs: 3,
            num_params: 0,
            num_ics: 0,
            num_upvalues: 0,
            flags: 0,
            code: fe.finish(),
            handlers: vec![],
        });
        let mut entry = ibex_bc::Emitter::new();
        entry.emit_u8_u16(Opcode::NewClosure0, 0, zero_fn);
        entry.emit_u8(Opcode::Ret, 0);
        let entry_fn = mb.add_function(ibex_bc::FuncBuild {
            name_str: s_entry,
            num_regs: 1,
            num_params: 0,
            num_ics: 0,
            num_upvalues: 0,
            flags: 0,
            code: entry.finish(),
            handlers: vec![],
        });
        mb.set_entry(u32::from(entry_fn));
        let mut vm = Vm::new(VmConfig::default()).unwrap();
        let target_fn = vm.run_module(mb.finish()).unwrap();
        let proto = vm.roots.intrinsics.object_proto;
        let obj_ptr = crate::object::alloc_object_with_proto(&mut vm, proto, 4).unwrap();
        let key_x = vm.roots.atoms.intern("x");
        let key_str = Value::from_string(vm.alloc_str("x").unwrap());
        crate::object::put_own_prop_unchecked(&mut vm, obj_ptr, key_x, Value::from_i32(99))
            .unwrap();
        let obj = Value::from_object(obj_ptr);
        assert!(
            try_bound_access_prop(&mut vm, target_fn, obj, key_str).is_none(),
            "0-param function must not hit bound __accessProp fast path"
        );

        // 7. `memory_exhausted` bails out of fast path.
        let (mut vm, pair) = run_js(
            r#"
            function __accessProp(key) { return this[key]; }
            const mod = { x: 7 };
            globalThis.__out = [__accessProp.bind(mod, "x")];
            "#,
            u64::MAX,
        )
        .expect("oom bailout setup");
        let arr_ptr = pair.as_ptr().unwrap();
        let getter = crate::object::array_get(&vm, arr_ptr, 0);
        vm.roots.atoms.oom = true;
        assert!(try_invoke_getter_fast(&mut vm, getter).is_none());
    }
}
