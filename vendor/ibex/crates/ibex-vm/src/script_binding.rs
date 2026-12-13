//! Realm-owned global lexical bindings for separately compiled script entries.

use ibex_bc::script_binding::{
    CHECK_LEXICAL, CHECK_VAR, DECLARE_CONST, DECLARE_MUTABLE, DECLARE_VAR, DELETE, GET,
    GET_IF_PRESENT, HAS, INIT, SET, SET_STRICT,
};
use ibex_heap::{CellHeader, CellKind};
use ibex_value::Value;

use crate::{
    Vm,
    host::HostRoot,
    object::{get_prop_result, has_prop_by_atom, put_own_prop_with_attrs, put_prop_with_ic},
    shape::{PROP_CONFIGURABLE, PROP_ENUMERABLE, PROP_WRITABLE},
};

pub(crate) enum Binding {
    Var,
    Lexical {
        writable: bool,
        root: Option<HostRoot>,
    },
}

pub(crate) fn dispatch(vm: &mut Vm, args: &[Value]) -> Result<Value, Value> {
    let mode = args.first().and_then(|v| v.as_f64()).unwrap_or(-1.0);
    let op = mode as u8;
    if f64::from(op) != mode {
        return Err(vm.make_type_error("invalid script binding operation"));
    }
    let Some(key) = args
        .get(1)
        .filter(|v| v.is_string())
        .and_then(|v| v.as_ptr())
    else {
        return Err(vm.make_type_error("invalid script binding name"));
    };
    // SAFETY: Dispatch supplies a live string cell. Interning borrows ASCII bytes directly.
    let atom = unsafe { vm.roots.atoms.intern_heap_string(&vm.heap, key) };
    vm.sync_atom_aux_bytes().map_err(|_| Value::UNDEFINED)?;
    let global = vm.roots.intrinsics.global_obj;
    let global_value = Value::from_object(global);
    let binding = vm.script_bindings.get(&atom);
    let lexical = matches!(binding, Some(Binding::Lexical { .. }));
    let own_global = || {
        // SAFETY: The global object root is always a live ordinary object.
        let hdr = unsafe { &*(vm.heap.ptr_to_raw(global) as *const CellHeader) };
        debug_assert_eq!(hdr.kind(), Some(CellKind::Object));
        vm.shapes.lookup(hdr.extra, atom)
    };
    match op {
        CHECK_VAR | CHECK_LEXICAL => {
            let conflict = if op == CHECK_VAR {
                lexical
            } else {
                binding.is_some()
                    || own_global().is_some_and(|desc| desc.attrs & PROP_CONFIGURABLE == 0)
            };
            if conflict {
                return Err(redeclaration(vm, atom));
            }
            Ok(Value::UNDEFINED)
        }
        DECLARE_MUTABLE | DECLARE_CONST | DECLARE_VAR => {
            if binding.is_some() {
                if op == DECLARE_VAR && !lexical {
                    return Ok(Value::UNDEFINED);
                }
                return Err(redeclaration(vm, atom));
            }
            let create_property = op == DECLARE_VAR && own_global().is_none();
            vm.script_bindings
                .try_reserve(1)
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            if create_property {
                put_own_prop_with_attrs(
                    vm,
                    global,
                    atom,
                    Value::UNDEFINED,
                    PROP_WRITABLE | PROP_ENUMERABLE,
                )
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            }
            let binding = if op == DECLARE_VAR {
                Binding::Var
            } else {
                Binding::Lexical {
                    writable: op == DECLARE_MUTABLE,
                    root: None,
                }
            };
            vm.script_bindings.insert(atom, binding);
            vm.sync_kernel_aux_bytes().map_err(|_| Value::UNDEFINED)?;
            Ok(Value::UNDEFINED)
        }
        GET | GET_IF_PRESENT => {
            if let Some(Binding::Lexical { root, .. }) = binding {
                return root
                    .as_ref()
                    .and_then(|root| vm.read_host_root(root))
                    .ok_or_else(|| tdz(vm, atom));
            }
            if op == GET && !has_prop_by_atom(vm, global_value, atom) {
                return Err(unbound(vm, atom));
            }
            get_prop_result(vm, global_value, atom, None)
        }
        INIT | SET | SET_STRICT => {
            let Some(&value) = args.get(2) else {
                return Err(vm.make_type_error("missing script binding value"));
            };
            if let Some(Binding::Lexical { writable, root }) = binding {
                match (op, root) {
                    (INIT, None) => {
                        let root = vm.pin_host_root(value, 0);
                        let Some(Binding::Lexical { root: slot, .. }) =
                            vm.script_bindings.get_mut(&atom)
                        else {
                            unreachable!("lexical binding declared in realm");
                        };
                        *slot = Some(root);
                        vm.sync_kernel_aux_bytes().map_err(|_| Value::UNDEFINED)?;
                    }
                    (INIT, Some(_)) => {
                        return Err(vm.make_type_error("script binding already initialized"));
                    }
                    (_, None) => return Err(tdz(vm, atom)),
                    (_, Some(root)) if *writable => {
                        vm.roots.host_roots[root.index as usize].value = value
                    }
                    (_, Some(_)) => {
                        return Err(vm.make_type_error("Assignment to constant variable."));
                    }
                }
            } else if op == INIT {
                return Err(vm.make_reference_error("script binding not declared"));
            } else {
                if op == SET_STRICT && !has_prop_by_atom(vm, global_value, atom) {
                    return Err(unbound(vm, atom));
                }
                put_prop_with_ic(vm, global_value, atom, value, None)?;
            }
            Ok(value)
        }
        HAS => Ok(Value::from_bool(
            lexical || has_prop_by_atom(vm, global_value, atom),
        )),
        DELETE => Ok(Value::from_bool(
            binding.is_none() && crate::es2024_ops::delete_by_atom(vm, global_value, atom)?,
        )),
        _ => Err(vm.make_type_error("invalid script binding operation")),
    }
}

fn tdz(vm: &mut Vm, atom: u32) -> Value {
    let message = format!(
        "Cannot access '{}' before initialization",
        vm.roots.atoms.get_str(atom)
    );
    vm.make_reference_error(&message)
}

fn unbound(vm: &mut Vm, atom: u32) -> Value {
    let message = format!("{} is not defined", vm.roots.atoms.get_str(atom));
    vm.make_reference_error(&message)
}

fn redeclaration(vm: &mut Vm, atom: u32) -> Value {
    let message = format!(
        "Identifier '{}' has already been declared",
        vm.roots.atoms.get_str(atom)
    );
    vm.make_syntax_error(&message)
}
