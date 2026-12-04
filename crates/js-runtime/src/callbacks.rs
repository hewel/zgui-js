use std::{
    cell::RefCell,
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use v8::{Function, FunctionCallbackArguments, Global, Local, PinScope, ReturnValue, Value, Weak};

use crate::{
    panic_boundary::{catch_and_absorb, drop_panic_payload},
    v8_helpers::{
        JsResult, PendingException, set_method, throw_error, throw_range_error, throw_type_error,
    },
};

/// Scope-bound native function body stored on its owning isolate.
pub type NativeCallback = dyn for<'s, 'i> Fn(
    &mut PinScope<'s, 'i>,
    FunctionCallbackArguments<'s>,
    ReturnValue<'s, Value>,
);

struct CallbackEntry {
    cb: Rc<NativeCallback>,
    weak: Weak<Function>,
}

const SWEEP_BUDGET: usize = 256;

pub(crate) struct CallbackArena {
    next_id: u32,
    entries: HashMap<u32, CallbackEntry>,
    keys: Vec<u32>,
    gc_epoch: Arc<AtomicU64>,
    last_gc_epoch: u64,
    sweep_cursor: Option<usize>,
    faulted: bool,
}

type Callbacks = RefCell<CallbackArena>;

impl CallbackArena {
    pub(crate) fn install(isolate: &mut v8::Isolate, gc_epoch: Arc<AtomicU64>) {
        isolate.set_slot(RefCell::new(Self {
            next_id: 0,
            entries: HashMap::new(),
            keys: Vec::new(),
            gc_epoch,
            last_gc_epoch: 0,
            sweep_cursor: None,
            faulted: false,
        }));
    }
    pub(crate) fn uninstall(isolate: &mut v8::Isolate) {
        if let Some(arena) = isolate.remove_slot::<Callbacks>() {
            for entry in arena.into_inner().entries.into_values() {
                catch_and_absorb(|| drop(entry));
            }
        }
    }

    pub(crate) fn take_fault(s: &mut PinScope<'_, '_>) -> bool {
        s.get_slot::<Callbacks>()
            .is_some_and(|arena| std::mem::take(&mut arena.borrow_mut().faulted))
    }

    pub(crate) fn sweep(s: &mut PinScope<'_, '_>) {
        let mut removed = Vec::new();
        if let Some(arena) = s.get_slot::<Callbacks>() {
            let mut arena = arena.borrow_mut();
            let epoch = arena.gc_epoch.load(Ordering::Relaxed);
            let mut cursor = if arena.last_gc_epoch != epoch {
                arena.last_gc_epoch = epoch;
                0
            } else if let Some(cursor) = arena.sweep_cursor {
                cursor
            } else {
                return;
            };
            for _ in 0..SWEEP_BUDGET {
                let Some(&id) = arena.keys.get(cursor) else {
                    break;
                };
                if arena.entries[&id].weak.is_empty() {
                    arena.keys.swap_remove(cursor);
                    removed.push(arena.entries.remove(&id).expect("callback key is indexed"));
                } else {
                    cursor += 1;
                }
            }
            arena.sweep_cursor = (cursor < arena.keys.len()).then_some(cursor);
        }
        // Dropping captures can run host code; the arena must no longer be borrowed.
        for entry in removed {
            catch_and_absorb(|| drop(entry));
        }
    }
}

/// Make a V8 function that holds Rust captures until collected or torn down.
/// Do not capture a strong V8 handle to the returned function in its own body.
pub fn new_closure<'s, 'i, F>(s: &mut PinScope<'s, 'i>, f: F) -> JsResult<Local<'s, Function>>
where
    F: for<'a, 'b> Fn(&mut PinScope<'a, 'b>, FunctionCallbackArguments<'a>, ReturnValue<'a, Value>)
        + 'static,
{
    let arena = s.get_slot::<Callbacks>();
    let Some(arena) = arena else {
        return Err(throw_error(s, "native callback arena is unavailable"));
    };
    let id = {
        let mut arena = arena.borrow_mut();
        arena
            .next_id
            .checked_add(1)
            .map(|next| std::mem::replace(&mut arena.next_id, next))
    }
    .ok_or_else(|| throw_range_error(s, "native callback IDs exhausted"))?;
    if id.is_multiple_of(SWEEP_BUDGET as u32) {
        CallbackArena::sweep(s);
    }
    let data = v8::Integer::new_from_unsigned(s, id);
    let function = Function::builder(closure_trampoline)
        .data(data.into())
        .build(s)
        .ok_or(PendingException)?;
    let weak = Weak::new(s, function);
    let mut arena = s
        .get_slot::<Callbacks>()
        .expect("callback arena installed")
        .borrow_mut();
    arena.entries.insert(
        id,
        CallbackEntry {
            cb: Rc::new(f),
            weak,
        },
    );
    arena.keys.push(id);
    Ok(function)
}

fn closure_trampoline<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
    rv: ReturnValue<'s, Value>,
) {
    catch_callback(s, |s| {
        let callback = Local::<v8::Uint32>::try_from(args.data())
            .ok()
            .and_then(|id| {
                let arena = s.get_slot::<Callbacks>()?.borrow();
                arena
                    .entries
                    .get(&id.value())
                    .map(|entry| Rc::clone(&entry.cb))
            });
        if let Some(callback) = callback {
            callback(s, args, rv);
        } else {
            throw_error(s, "native callback is unavailable");
        }
    });
}

pub(crate) fn catch_callback<'s, T>(
    s: &mut PinScope<'s, '_>,
    f: impl FnOnce(&mut PinScope<'s, '_>) -> T,
) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(|| f(s))) {
        Ok(result) => Some(result),
        Err(payload) => {
            drop_panic_payload(payload);
            if let Some(arena) = s.get_slot::<Callbacks>() {
                arena.borrow_mut().faulted = true;
            }
            throw_error(s, "internal native callback panic");
            None
        }
    }
}

#[derive(Default)]
pub(crate) struct TeardownRegistry(Vec<Box<dyn FnOnce()>>);

impl TeardownRegistry {
    pub(crate) fn run(isolate: &mut v8::Isolate) {
        if let Some(mut hooks) = isolate.remove_slot::<Self>() {
            while let Some(hook) = hooks.0.pop() {
                catch_and_absorb(hook);
            }
        }
    }
}

/// Register native-only cleanup. Hooks run LIFO with the isolate entered,
/// after the watchdog stops but before the runtime releases any V8 roots.
pub fn register_teardown_hook(
    s: &mut PinScope<'_, '_>,
    hook: impl FnOnce() + 'static,
) -> JsResult<()> {
    let Some(registry) = s.get_slot_mut::<TeardownRegistry>() else {
        return Err(throw_error(s, "runtime teardown registry is closed"));
    };
    registry.0.push(Box::new(hook));
    Ok(())
}

#[derive(Default)]
pub(crate) struct TrackedSlots(Vec<fn(&mut v8::OwnedIsolate)>);

impl TrackedSlots {
    pub(crate) fn uninstall(raw: &mut v8::OwnedIsolate) {
        if let Some(registry) = raw.remove_slot::<Self>() {
            for clean in registry.0.into_iter().rev() {
                catch_and_absorb(|| clean(raw));
            }
        }
    }
}

/// Install a new isolate slot. Its value is dropped while the isolate is still
/// entered, before `OwnedIsolate` disposes any V8 handles.
///
/// Returns a JS exception if teardown has started or the slot already exists.
pub fn set_tracked_slot<T: 'static>(s: &mut PinScope<'_, '_>, value: T) -> JsResult<()> {
    if s.get_slot::<T>().is_some() {
        return Err(throw_error(s, "isolate slot already installed"));
    }
    let Some(registry) = s.get_slot_mut::<TrackedSlots>() else {
        return Err(throw_error(s, "runtime tracked slot registry is closed"));
    };
    registry.0.push(|raw| drop(raw.remove_slot::<T>()));
    s.set_slot(value);
    Ok(())
}

pub(crate) struct MicrotaskErrors {
    cap: usize,
    errors: Vec<Global<Value>>,
}

impl MicrotaskErrors {
    pub(crate) fn install(s: &mut PinScope<'_, '_>, cap: usize) -> JsResult<()> {
        s.set_slot(Self {
            cap,
            errors: Vec::new(),
        });
        let queue = Function::new(s, queue_microtask).ok_or(PendingException)?;
        let global = s.get_current_context().global(s);
        set_method(s, global, "queueMicrotask", queue)
    }

    pub(crate) fn take(s: &mut PinScope<'_, '_>) -> Vec<Global<Value>> {
        s.get_slot_mut::<Self>()
            .map_or_else(Vec::new, |slot| std::mem::take(&mut slot.errors))
    }
}

fn queue_microtask(
    s: &mut PinScope<'_, '_>,
    args: FunctionCallbackArguments<'_>,
    _: ReturnValue<'_, Value>,
) {
    let Ok(callback) = Local::<Function>::try_from(args.get(0)) else {
        throw_type_error(s, "queueMicrotask requires a function");
        return;
    };
    if let Some(wrapped) = Function::builder(run_microtask)
        .data(callback.into())
        .build(s)
    {
        s.enqueue_microtask(wrapped);
    }
}

fn run_microtask(
    s: &mut PinScope<'_, '_>,
    args: FunctionCallbackArguments<'_>,
    _: ReturnValue<'_, Value>,
) {
    let Ok(callback) = Local::<Function>::try_from(args.data()) else {
        return;
    };
    v8::tc_scope!(let tc, s);
    let recv = v8::undefined(tc);
    if callback.call(tc, recv.into(), &[]).is_some() {
        return;
    }
    if tc.has_terminated() {
        tc.rethrow();
        return;
    }
    if let Some(error) = tc.exception()
        && tc
            .get_slot::<MicrotaskErrors>()
            .is_some_and(|slot| slot.errors.len() < slot.cap)
    {
        let error = Global::new(tc, error);
        if let Some(slot) = tc.get_slot_mut::<MicrotaskErrors>() {
            slot.errors.push(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, RuntimeLimits, v8_helpers::set_prop};

    #[test]
    fn checkpoint_reclaims_callbacks_in_bounded_passes_only_after_gc() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let dead = Rc::new(false);
        let live = Rc::new(true);
        runtime
            .with_context(|s| {
                let retained = v8::Array::new(s, 300);
                let initial = s.get_slot::<Callbacks>().unwrap().borrow().keys.len();
                for i in 0..900 {
                    let keep = (300..600).contains(&i);
                    let payload = Rc::clone(if keep { &live } else { &dead });
                    let function = new_closure(s, move |_, _, mut rv| rv.set_bool(*payload))?;
                    if keep {
                        assert_eq!(retained.set_index(s, i - 300, function.into()), Some(true));
                    }
                }
                // Keep bootstrap callbacks out of the all-dead first slice.
                s.get_slot::<Callbacks>().unwrap().borrow_mut().keys[..initial + 300]
                    .rotate_left(initial);
                let global = s.get_current_context().global(s);
                set_prop(s, global, "retained", retained.into())
            })
            .unwrap();
        let epoch = runtime
            .with_context(|s| {
                s.low_memory_notification();
                let arena = s.get_slot::<Callbacks>().unwrap().borrow();
                Ok(arena.gc_epoch.load(Ordering::Relaxed))
            })
            .unwrap();
        let mut remaining = 600;
        assert_eq!(Rc::strong_count(&dead), remaining + 1);
        for pass in 0..6 {
            let report = runtime.pump_jobs();
            assert!(report.ran_checkpoint && report.diagnostics.is_empty());
            let after = Rc::strong_count(&dead) - 1;
            assert!((after..=after + SWEEP_BUDGET).contains(&remaining));
            if pass == 0 {
                assert_eq!(after, remaining - SWEEP_BUDGET);
            }
            remaining = after;
            runtime
                .with_context(|s| {
                    let arena = s.get_slot::<Callbacks>().unwrap().borrow();
                    assert_eq!(arena.gc_epoch.load(Ordering::Relaxed), epoch);
                    if pass >= 3 {
                        assert_eq!(remaining, 0);
                        assert_eq!(arena.sweep_cursor, None, "restarted a pass without GC");
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            runtime
                .evaluate_script("String(retained.every(f => f()))")
                .unwrap(),
            "true"
        );
    }
}
