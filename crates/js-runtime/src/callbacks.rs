use std::{
    cell::Cell,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::{Rc, Weak},
};

use ibex_value::Value as Raw;
use ibex_vm::{Vm, alloc_external_native_method};
use smallvec::SmallVec;

use crate::{
    JsResult, State,
    helpers::{throw_error, throw_range_error},
    js::{Function, FunctionCallbackArguments, Local, ReturnValue, Scope, Value},
    panic_boundary::drop_panic_payload,
};

pub type NativeCallback =
    dyn for<'s, 'i> Fn(&mut Scope<'s, 'i>, FunctionCallbackArguments<'s>, ReturnValue<'s, Value>);
pub(crate) type Callback = Rc<NativeCallback>;

/// Bind a function to a numeric Ibex native operation. Unlike the singleton
/// FnMut HostCap handler, an external native can be called reentrantly by a
/// getter, proxy trap, or a callback that synchronously enters JS again.
pub fn new_closure<'s, F>(s: &mut Scope<'s, '_>, f: F) -> JsResult<Local<'s, Function>>
where
    F: for<'a, 'b> Fn(&mut Scope<'a, 'b>, FunctionCallbackArguments<'a>, ReturnValue<'a, Value>)
        + 'static,
{
    let index = s.state.callbacks.borrow_mut().next(s.vm);
    // Ibex reserves bit 15 to distinguish methods from constructors.
    if index > 0x7fff {
        return Err(throw_range_error(s, "native callback IDs exhausted"));
    }
    let ptr = alloc_external_native_method(s.vm, "", s.state.dispatcher.get(), index as u16)
        .map_err(|_| s.oom())?;
    let function = s.bind(Raw::from_object(ptr));
    let weak = s.weak_root(function)?;
    s.state
        .callbacks
        .borrow_mut()
        .insert(index, weak, Rc::new(f));
    Ok(function)
}

pub(crate) fn dispatch(vm: &mut Vm, this: Raw, args: &[Raw], op: u16) -> Result<Raw, Raw> {
    let state = vm
        .host_seam_registry
        .as_deref()
        .and_then(|r| r.downcast_ref::<Weak<State>>())
        .and_then(Weak::upgrade);
    let Some(state) = state else {
        return Err(vm.make_type_error("closed host runtime"));
    };
    let Some(callback) = state.callbacks.borrow().get(usize::from(op)).cloned() else {
        return Err(vm.make_type_error("native callback is unavailable"));
    };
    // The guest may reenter this dispatcher. Keep each call's rooted inputs
    // and return slot alive until its own root-stack suffix is released.
    let mut inputs = Scope::new(&state, vm);
    let this = inputs.local(this);
    let values: SmallVec<[_; 8]> = args.iter().map(|v| inputs.local(*v)).collect();
    let result = Cell::new(Local::immediate(Raw::UNDEFINED));
    let mut scope = inputs.child();
    let args = FunctionCallbackArguments {
        this,
        values: &values,
    };
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        callback(&mut scope, args, ReturnValue(&result));
    })) {
        drop_panic_payload(payload);
        state.callback_fault.set(true);
        throw_error(&mut scope, "internal native callback panic");
    }
    if let Some(err) = scope.exception() {
        return Err(err.raw(&scope));
    }
    Ok(result.get().raw(&scope))
}

/// Run cleanup LIFO before releasing the native roots of this runtime.
pub fn register_teardown_hook(
    s: &mut Scope<'_, '_>,
    hook: impl FnOnce() + 'static,
) -> JsResult<()> {
    s.state.teardown_hooks.borrow_mut().push(Box::new(hook));
    Ok(())
}

pub fn set_tracked_slot<T: 'static>(s: &mut Scope<'_, '_>, value: T) -> JsResult<()> {
    if s.get_slot::<T>().is_some() {
        return Err(throw_error(s, "isolate slot already installed"));
    }
    s.state.slots.insert(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, RuntimeLimits, helpers::set_prop, js::Array, state::SWEEP_BUDGET};

    #[test]
    fn checkpoint_reclaims_callbacks_in_bounded_passes_only_after_gc() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let dead = Rc::new(false);
        let live = Rc::new(true);
        runtime
            .with_context(|s| {
                let retained = Array::new(s, 300)?;
                for i in 0..900 {
                    let keep = (300..600).contains(&i);
                    let payload = Rc::clone(if keep { &live } else { &dead });
                    let function = new_closure(s, move |_, _, mut rv| rv.set_bool(*payload))?;
                    if keep {
                        assert_eq!(retained.set_index(s, i - 300, function.into()), Some(true));
                    }
                }
                let global = s.global();
                set_prop(s, global, "retained", retained.into())
            })
            .unwrap();
        assert_eq!(Rc::strong_count(&dead), 601);
        runtime
            .with_context(|s| {
                s.low_memory_notification();
                Ok(())
            })
            .unwrap();
        for _ in 0..8 {
            let before = Rc::strong_count(&dead);
            let report = runtime.pump_jobs();
            assert!(report.ran_checkpoint && report.diagnostics.is_empty());
            assert!(before - Rc::strong_count(&dead) <= SWEEP_BUDGET);
            if Rc::strong_count(&dead) == 1 {
                break;
            }
            runtime.with_context(|_| Ok(())).unwrap();
        }
        assert_eq!(Rc::strong_count(&dead), 1);
        assert_eq!(
            runtime
                .evaluate_script("String(retained.every(f => f()))")
                .unwrap(),
            "true"
        );
    }
}
