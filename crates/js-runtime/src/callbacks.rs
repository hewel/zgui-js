use std::{
    cell::Cell,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::{Rc, Weak},
};

use ibex_value::Value as Raw;
use ibex_vm::{Vm, alloc_external_native_method};

use crate::{
    JsResult, State,
    helpers::{throw_error, throw_range_error},
    js::{CallbackValues, Function, FunctionCallbackArguments, Local, ReturnValue, Scope, Value},
    panic_boundary::drop_panic_payload,
};

pub type NativeCallback =
    dyn for<'s, 'i> Fn(&mut Scope<'s, 'i>, FunctionCallbackArguments<'s>, ReturnValue<'s, Value>);
pub(crate) type Callback = Rc<NativeCallback>;

// Ibex reserves bit 15 to distinguish methods from constructors.
pub(crate) const CALLBACK_LIMIT: usize = 1 << 15;

/// Snapshot of the runtime's native callback IDs, without forcing GC or a sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallbackMetrics {
    /// Occupied IDs, including collected callbacks not yet swept.
    pub active: usize,
    /// Total slots allocated, including reusable IDs.
    pub allocated: usize,
    /// Slots immediately available for reuse.
    pub free: usize,
    /// Peak occupied IDs since runtime creation.
    pub high_water: usize,
    /// Maximum number of simultaneous callback IDs.
    pub limit: usize,
}

/// Bind a function to a numeric Ibex native operation. Unlike the singleton
/// FnMut HostCap handler, an external native can be called reentrantly by a
/// getter, proxy trap, or a callback that synchronously enters JS again.
pub fn new_closure<'s, F>(s: &mut Scope<'s, '_>, f: F) -> JsResult<Local<'s, Function>>
where
    F: for<'a, 'b> Fn(&mut Scope<'a, 'b>, FunctionCallbackArguments<'a>, ReturnValue<'a, Value>)
        + 'static,
{
    let mut index = s.state.callbacks.borrow_mut().next(s.vm);
    if index >= CALLBACK_LIMIT {
        let mut callbacks = s.state.callbacks.borrow_mut();
        callbacks.sweep_all(s.vm);
        index = callbacks.next(s.vm);
    }
    if index >= CALLBACK_LIMIT {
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
    let undefined = Local::immediate(Raw::UNDEFINED);
    // An immediate-only argument slice is stable across moving collections.
    // Mixed slices need rooted locals before the callback can re-enter JS.
    let mut stack;
    let rooted;
    let values = if args.iter().any(|v| v.is_pointer()) {
        stack = [undefined; 8];
        rooted = crate::js::map_arguments(args, &mut stack, |v| inputs.local(v));
        CallbackValues::Rooted(&rooted)
    } else {
        CallbackValues::Immediate(args)
    };
    let result = Cell::new(undefined);
    let mut scope = inputs.child();
    let args = FunctionCallbackArguments { this, values };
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
    fn reentrant_closure_keeps_receiver_and_extra_arguments_alive_across_gc() {
        let mut rt = JsRuntime::new(RuntimeLimits::default()).unwrap();
        rt.with_context(|s| {
            let collect = new_closure(s, |s, args, mut rv| {
                // Explicit collections are idle-only. Force the next object allocation
                // through the same nursery evacuation that can happen mid-callback.
                let before = s.vm.heap.minor_gcs;
                let stress = std::mem::replace(&mut s.vm.heap.gc_stress, true);
                crate::js::Object::new(s).unwrap();
                s.vm.heap.gc_stress = stress;
                assert!(s.vm.heap.minor_gcs > before);
                rv.set(args.get(args.length() - 1));
            })?;
            let bounce = new_closure(s, |s, args, mut rv| {
                let callback = Local::<Function>::try_from(args.get(0)).unwrap();
                let rest = (2..args.length()).map(|i| args.get(i)).collect::<Vec<_>>();
                if let Some(v) = callback.call(s, args.get(1), &rest) {
                    rv.set(v);
                }
            })?;
            let global = s.global();
            set_prop(s, global, "collectNow", collect.into())?;
            set_prop(s, global, "bounce", bounce.into())
        })
        .unwrap();
        assert_eq!(
            rt.evaluate_script(
                "function read(first, ...rest) {
                   const n = collectNow(1, 2, 3);
                   const last = collectNow(n, {name: rest.at(-1).name});
                   return this.name + first.name + last.name + n;
                 }
                 bounce(read, {name:'a'}, {name:'b'}, 2, 3, 4, 5, 6, 7, 8, {name:'c'})"
            )
            .unwrap(),
            "abc3"
        );
        assert_eq!(
            rt.evaluate_script(
                "let rejected = false;
                 try { bounce(class C {}, {}); } catch (e) { rejected = e instanceof TypeError; }
                 String(rejected)"
            )
            .unwrap(),
            "true"
        );
    }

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
