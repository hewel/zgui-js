//! ES2024 §20.1.2.1 `Object.assign` slow-path source copy helpers for exotic and boxed sources.

use crate::object_es2024::aux_props_of;
use crate::vm::Vm;
use ibex_heap::{ArrayCell, CellKind, ObjectCell, TypedArrayCell};
use ibex_value::{HeapPtr32, Value};

fn snapshot_props_own_keys(vm: &Vm, props: HeapPtr32) -> Vec<u32> {
    if props.is_null() {
        return Vec::new();
    }
    let sh = unsafe { (*(vm.heap.ptr_to_raw(props) as *const ObjectCell)).header.extra };
    let raw_keys = crate::descriptor::order_own_prop_keys(
        &vm.roots.atoms,
        vm.shapes.own_keys_in_order(sh),
    );
    let (mut str_keys, mut sym_keys) = (Vec::with_capacity(raw_keys.len()), Vec::new());
    for (atom, _) in raw_keys {
        if vm.roots.atoms.is_internal_atom(atom) {
            continue;
        }
        if vm.roots.atoms.symbol_for_atom(atom).is_some() {
            sym_keys.push(atom);
        } else {
            str_keys.push(atom);
        }
    }
    str_keys.extend(sym_keys);
    str_keys
}

fn assign_snapshotted_props<'s>(
    scope: &mut crate::root::RootScope<'_>,
    h_tgt: crate::root::Handle<'s>,
    h_srcs: crate::root::HandleSlice<'s>,
    si: usize,
    keys: &[u32],
) -> Result<(), Value> {
    for &atom in keys {
        let src_v = scope.slice_get(h_srcs, si);
        let props_live = aux_props_of(scope.vm_ref(), src_v.as_ptr().unwrap());
        if props_live.is_null() {
            break;
        }
        let cur_shape = unsafe {
            (*(scope.vm_ref().heap.ptr_to_raw(props_live) as *const ObjectCell)).header.extra
        };
        let Some(desc) = scope.vm_ref().shapes.lookup(cur_shape, atom) else {
            continue;
        };
        if (desc.attrs & crate::shape::PROP_ENUMERABLE) == 0 {
            continue;
        }
        let v = crate::descriptor::read_own_prop_value(scope.vm(), src_v, props_live, desc)?;
        let tgt_live = scope.get(h_tgt);
        crate::object::put_prop_with_ic(scope.vm(), tgt_live, atom, v, None)?;
    }
    Ok(())
}

/// ES2024 `Object.assign` source copy for `Object` (including boxed `String`), `Array`,
/// `TypedArray`, and exotic cells carrying `aux_props` (`Closure`, `Map`, `Set`, `WeakMap`, etc.).
pub(crate) fn assign_non_proxy_source<'s>(
    scope: &mut crate::root::RootScope<'_>,
    h_tgt: crate::root::Handle<'s>,
    h_srcs: crate::root::HandleSlice<'s>,
    si: usize,
    kind: Option<CellKind>,
) -> Result<(), Value> {
    match kind {
        Some(CellKind::Object) => {
            let sv = scope.slice_get(h_srcs, si);
            if let Some((_, range)) = crate::es2024_ops::boxed_string_indices(scope.vm_ref(), sv) {
                let slen = range.end;
                let props_keys: Vec<u32> = snapshot_props_own_keys(scope.vm_ref(), sv.as_ptr().unwrap())
                    .into_iter()
                    .filter(|&a| {
                        crate::descriptor::parse_array_index_str(
                            scope.vm_ref().roots.atoms.get_str(a),
                        )
                        .is_none_or(|idx| u64::from(idx) >= slen)
                    })
                    .collect();
                for i in range {
                    let src_v = scope.slice_get(h_srcs, si);
                    let Some((sptr, cur_range)) =
                        crate::es2024_ops::boxed_string_indices(scope.vm_ref(), src_v)
                    else {
                        break;
                    };
                    if !cur_range.contains(&i) {
                        break;
                    }
                    let ch = crate::es2024_ops::boxed_string_get_index(scope.vm(), sptr, i as usize)?;
                    let atom = scope.vm().roots.atoms.intern(&i.to_string());
                    let tgt_live = scope.get(h_tgt);
                    crate::object::put_prop_with_ic(scope.vm(), tgt_live, atom, ch, None)?;
                }
                return assign_snapshotted_props(scope, h_tgt, h_srcs, si, &props_keys);
            }
            let tv = scope.get(h_tgt);
            let r_t = scope.vm().push_root(tv);
            let r_s = scope.vm().push_root(sv);
            let handled = crate::object_fast::fast_object_assign_object(scope.vm(), r_t, r_s)
                .inspect_err(|_| scope.vm().pop_roots(r_t))?;
            scope.vm().pop_roots(r_t);
            if handled {
                return Ok(());
            }
            let sp_now = scope.slice_get(h_srcs, si).as_ptr().unwrap();
            let keys = snapshot_props_own_keys(scope.vm_ref(), sp_now);
            assign_snapshotted_props(scope, h_tgt, h_srcs, si, &keys)
        }
        Some(CellKind::Array) => {
            let sp = scope.slice_get(h_srcs, si).as_ptr().unwrap();
            let props_init = aux_props_of(scope.vm_ref(), sp);
            let props_all = snapshot_props_own_keys(scope.vm_ref(), props_init);
            let mut idx_keys: Vec<u32> = Vec::new();
            let mut tail_keys: Vec<u32> = Vec::new();
            let len = crate::array::array_len(scope.vm_ref(), sp);
            let dense_len = unsafe {
                let arr = &*(scope.vm_ref().heap.ptr_to_raw(sp) as *const ArrayCell);
                if arr.storage.is_null() {
                    0usize
                } else {
                    let st_raw = scope.vm_ref().heap.ptr_to_raw(arr.storage);
                    let sl = if arr.header.aux() == 0 {
                        (*(st_raw as *const ibex_heap::DoubleArrayCell)).len as usize
                    } else {
                        (*(st_raw as *const ibex_heap::SmallValueArrayCell)).len as usize
                    };
                    len.min(sl)
                }
            };
            for i in 0..dense_len {
                if crate::array::array_get_dense(scope.vm_ref(), sp, i).is_some() {
                    idx_keys.push(i as u32);
                }
            }
            for atom in props_all {
                if scope.vm_ref().roots.atoms.symbol_for_atom(atom).is_none()
                    && let Some(idx) = crate::descriptor::parse_array_index_str(
                        scope.vm_ref().roots.atoms.get_str(atom),
                    )
                {
                    idx_keys.push(idx);
                } else {
                    tail_keys.push(atom);
                }
            }
            idx_keys.sort_unstable();
            idx_keys.dedup();
            for idx in idx_keys {
                let src_v = scope.slice_get(h_srcs, si);
                let src_live = src_v.as_ptr().unwrap();
                let atom = scope.vm().roots.atoms.intern(&idx.to_string());
                let props_live = aux_props_of(scope.vm_ref(), src_live);
                let prop_desc = if !props_live.is_null() {
                    let sh = unsafe {
                        (*(scope.vm_ref().heap.ptr_to_raw(props_live) as *const ObjectCell))
                            .header
                            .extra
                    };
                    scope.vm_ref().shapes.lookup(sh, atom)
                } else {
                    None
                };
                let val = if let Some(desc) = prop_desc {
                    if (desc.attrs & crate::shape::PROP_ENUMERABLE) == 0 {
                        continue;
                    }
                    crate::descriptor::read_own_prop_value(scope.vm(), src_v, props_live, desc)?
                } else if let Some(v) =
                    crate::array::array_get_dense(scope.vm_ref(), src_live, idx as usize)
                {
                    v
                } else {
                    continue;
                };
                let tgt_live = scope.get(h_tgt);
                crate::object::put_prop_with_ic(scope.vm(), tgt_live, atom, val, None)?;
            }
            assign_snapshotted_props(scope, h_tgt, h_srcs, si, &tail_keys)
        }
        Some(CellKind::TypedArray) => {
            let sp = scope.slice_get(h_srcs, si).as_ptr().unwrap();
            let props_keys =
                snapshot_props_own_keys(scope.vm_ref(), aux_props_of(scope.vm_ref(), sp));
            let init_len = scope
                .vm_ref()
                .subsystems
                .typed_array
                .map(|h| unsafe {
                    (h.effective_len)(
                        scope.vm_ref(),
                        &*(scope.vm_ref().heap.ptr_to_raw(sp) as *const TypedArrayCell),
                    )
                })
                .unwrap_or(0);
            for i in 0..init_len {
                let src_live = scope.slice_get(h_srcs, si).as_ptr().unwrap();
                let cur_len = scope
                    .vm_ref()
                    .subsystems
                    .typed_array
                    .map(|h| unsafe {
                        (h.effective_len)(
                            scope.vm_ref(),
                            &*(scope.vm_ref().heap.ptr_to_raw(src_live) as *const TypedArrayCell),
                        )
                    })
                    .unwrap_or(0);
                if i >= cur_len {
                    break;
                }
                let v = scope.vm().ta_get_val(src_live, i)?;
                let atom = scope.vm().roots.atoms.intern(&i.to_string());
                let tgt_live = scope.get(h_tgt);
                crate::object::put_prop_with_ic(scope.vm(), tgt_live, atom, v, None)?;
            }
            assign_snapshotted_props(scope, h_tgt, h_srcs, si, &props_keys)
        }
        _ => {
            let sp = scope.slice_get(h_srcs, si).as_ptr().unwrap();
            let keys = snapshot_props_own_keys(scope.vm_ref(), aux_props_of(scope.vm_ref(), sp));
            assign_snapshotted_props(scope, h_tgt, h_srcs, si, &keys)
        }
    }
}

/// `Object.prototype.{__defineGetter__,__defineSetter__,__lookupGetter__,__lookupSetter__}`
/// (`op`: 0=defineGetter, 1=defineSetter, 2=lookupGetter, 3=lookupSetter).
pub(crate) fn builtin_object_legacy_accessor_op(
    vm: &mut Vm,
    op: u32,
    this_val: Value,
    args: &[Value],
) -> Result<Value, Value> {
    let p_arg = args.first().copied().unwrap_or(Value::UNDEFINED);
    let fn_arg = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    let mut scope = vm.root_scope();
    let h_this = scope.root(this_val);
    let h_p = scope.root(p_arg);
    let h_fn = scope.root(fn_arg);
    let tv = scope.get(h_this);
    let obj = crate::es2024_ops::to_object(scope.vm(), tv)?;
    let h_obj = scope.root(obj);
    if op < 2 {
        let fv = scope.get(h_fn);
        if !crate::proxy::is_callable(scope.vm_ref(), fv) {
            return Err(scope.vm().make_type_error("Accessor must be a function"));
        }
        let pv = scope.get(h_p);
        let atom = crate::es2024_wave2::to_property_key_atom(scope.vm(), pv)?;
        let key_norm = if let Some(sid) = scope.vm_ref().roots.atoms.symbol_for_atom(atom) {
            Value::from_symbol(sid)
        } else {
            let sp = scope
                .vm()
                .get_atom_str_cell(atom)
                .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
            Value::from_string(sp)
        };
        let h_key = scope.root(key_norm);
        let op_proto = scope.vm_ref().roots.intrinsics.object_proto;
        let desc_obj = crate::object::alloc_object_with_proto(scope.vm(), op_proto, 4)
            .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
        let h_desc = scope.root(Value::from_object(desc_obj));
        let a_acc = scope
            .vm()
            .roots
            .atoms
            .intern(if op == 0 { "get" } else { "set" });
        let a_enum = scope.vm().roots.atoms.intern("enumerable");
        let a_cfg = scope.vm().roots.atoms.intern("configurable");
        let dp = scope.get_ptr(h_desc);
        let fv = scope.get(h_fn);
        crate::object::put_own_prop_unchecked(scope.vm(), dp, a_acc, fv)
            .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
        let dp = scope.get_ptr(h_desc);
        crate::object::put_own_prop_unchecked(scope.vm(), dp, a_enum, Value::TRUE)
            .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
        let dp = scope.get_ptr(h_desc);
        crate::object::put_own_prop_unchecked(scope.vm(), dp, a_cfg, Value::TRUE)
            .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
        let ov = scope.get(h_obj);
        let kv = scope.get(h_key);
        let dv = scope.get(h_desc);
        let _ = crate::descriptor::builtin_define_property(scope.vm(), ov, kv, dv)?;
        return Ok(Value::UNDEFINED);
    }
    let pv = scope.get(h_p);
    let atom = crate::es2024_wave2::to_property_key_atom(scope.vm(), pv)?;
    let key_norm = if let Some(sid) = scope.vm_ref().roots.atoms.symbol_for_atom(atom) {
        Value::from_symbol(sid)
    } else {
        let sp = scope
            .vm()
            .get_atom_str_cell(atom)
            .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
        Value::from_string(sp)
    };
    let h_key = scope.root(key_norm);
    let a_get = scope.vm().roots.atoms.intern("get");
    let a_set = scope.vm().roots.atoms.intern("set");
    let mut cur = scope.get(h_obj);
    let mut depth = 0usize;
    while cur.is_object() && depth < 1024 {
        depth += 1;
        let h_cur = scope.root(cur);
        let kv = scope.get(h_key);
        let desc = crate::descriptor::builtin_get_own_property_descriptor(scope.vm(), cur, kv)?;
        if !desc.is_undefined() {
            let h_desc = scope.root(desc);
            let s_get = scope
                .vm()
                .get_atom_str_cell(a_get)
                .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
            let dv = scope.get(h_desc);
            let has_get = crate::descriptor::has_own_property(
                scope.vm(),
                dv,
                Value::from_string(s_get),
            );
            let s_set = scope
                .vm()
                .get_atom_str_cell(a_set)
                .map_err(|_| scope.vm().make_range_error("Out of memory"))?;
            let dv = scope.get(h_desc);
            let has_set = crate::descriptor::has_own_property(
                scope.vm(),
                dv,
                Value::from_string(s_set),
            );
            if has_get || has_set {
                let target_atom = if op == 2 { a_get } else { a_set };
                let dv = scope.get(h_desc);
                return crate::object::get_prop_result(scope.vm(), dv, target_atom, None);
            }
            return Ok(Value::UNDEFINED);
        }
        let c_live = scope.get(h_cur);
        let next = if crate::proxy::is_proxy(scope.vm_ref(), c_live) {
            crate::proxy::proxy_get_proto(scope.vm(), c_live.as_ptr().unwrap())?
        } else {
            let p = crate::es2024_ops::prototype_of(scope.vm_ref(), c_live);
            if p.is_null() {
                Value::NULL
            } else {
                Value::from_object(p)
            }
        };
        cur = next;
    }
    Ok(Value::UNDEFINED)
}
