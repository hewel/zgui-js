use std::{
    cell::Cell,
    collections::HashMap,
    num::NonZeroI32,
    rc::Rc,
    sync::{Arc, LazyLock},
};

use v8::{
    ArrayBuffer, Function, FunctionCallbackArguments, Local, Object, PinScope, SharedArrayBuffer,
    Value, Weak,
};

use crate::{
    memory::BoundedArrayBufferAllocator,
    v8_helpers::{JsResult, PendingException, alloc_string, throw_type_error},
    web_globals::{binding, installer},
};

#[derive(Default)]
pub(crate) struct QuotaErrorRegistry {
    errors: HashMap<i32, Vec<Weak<Object>>>,
    registrations_since_sweep: u8,
}

impl QuotaErrorRegistry {
    pub(crate) fn contains(s: &PinScope<'_, '_>, value: Local<'_, Value>) -> bool {
        let Some(registry) = s.get_slot::<Self>().filter(|r| !r.errors.is_empty()) else {
            return false;
        };
        let Ok(object) = Local::<Object>::try_from(value) else {
            return false;
        };
        registry
            .errors
            .get(&object.get_identity_hash().get())
            .is_some_and(|bucket| bucket.iter().any(|error| error == &object))
    }

    fn register(s: &mut PinScope<'_, '_>, value: Local<'_, Value>) {
        let Ok(object) = Local::<Object>::try_from(value) else {
            return;
        };
        let hash = object.get_identity_hash().get();
        let weak = Weak::new(s, object);
        if let Some(registry) = s.get_slot_mut::<Self>() {
            registry.registrations_since_sweep += 1;
            if registry.registrations_since_sweep == 64 {
                registry.registrations_since_sweep = 0;
                registry.errors.retain(|_, bucket| {
                    bucket.retain(|error| !error.is_empty());
                    !bucket.is_empty()
                });
            }
            registry.errors.entry(hash).or_default().push(weak);
        }
    }
}

fn take_unclaimed_denial(s: &v8::Isolate) -> bool {
    s.get_slot::<ResizableBufferTracker>()
        .is_some_and(|tracker| tracker.allocator.take_unclaimed_denial())
}

pub(crate) fn throw_quota_error(s: &mut PinScope<'_, '_>) -> PendingException {
    take_unclaimed_denial(s);
    if !s.is_execution_terminating()
        && let Ok(message) = alloc_string(s, "Array buffer allocation failed")
    {
        let error = v8::Exception::range_error(s, message);
        QuotaErrorRegistry::register(s, error);
        s.throw_exception(error);
    }
    PendingException
}

#[allow(unsafe_code)]
static PAGE_SIZE: LazyLock<usize> = LazyLock::new(|| {
    // SAFETY: sysconf with _SC_PAGESIZE takes no further arguments.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size)
        .ok()
        .filter(|&size| size != 0)
        .unwrap_or(4096)
});

fn committed_bytes(byte_len: usize) -> usize {
    let page = *PAGE_SIZE;
    byte_len.div_ceil(page).saturating_mul(page)
}

fn reserved_bytes(max_byte_len: usize) -> usize {
    committed_bytes(max_byte_len.max(1))
}

// A reservation refunds on either a JS exception or watchdog termination (which
// does not necessarily run JS finally blocks). The tracker takes it on success.
struct Charge {
    allocator: Arc<BoundedArrayBufferAllocator>,
    bytes: Cell<usize>,
}

impl Charge {
    fn reconcile(&self, committed: usize) {
        let previous = self.bytes.replace(committed);
        if let Some(released) = previous.checked_sub(committed) {
            self.allocator.release_external(released);
        }
    }

    fn release(&self) {
        self.allocator.release_external(self.bytes.replace(0));
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.release();
    }
}

struct Buffer {
    weak: Weak<Object>,
    charge: Rc<Charge>,
}

/// Tracks committed pages until the buffer detaches or its JS wrapper dies.
/// `v8_helpers` does not let hosts extract page-backed stores, so the wrapper
/// owns the sole V8 `BackingStore` reference used by these buffers.
pub(crate) struct ResizableBufferTracker {
    allocator: Arc<BoundedArrayBufferAllocator>,
    buffers: HashMap<NonZeroI32, Vec<Buffer>>,
}

impl ResizableBufferTracker {
    pub(crate) fn sweep(s: &mut PinScope<'_, '_, ()>) {
        if !s.get_slot::<Self>().is_some_and(|t| !t.buffers.is_empty()) {
            return;
        }
        let mut tracker = s.remove_slot::<Self>().expect("buffer tracker installed");
        tracker.buffers.retain(|_, bucket| {
            bucket.retain(|entry| {
                if entry.weak.is_empty() {
                    entry.charge.release();
                    return false;
                }
                v8::scope!(let scope, s);
                let live = entry.weak.to_local(scope).is_some_and(|object| {
                    Local::<ArrayBuffer>::try_from(object).map_or(true, |ab| !ab.was_detached())
                });
                if !live {
                    entry.charge.release();
                }
                live
            });
            !bucket.is_empty()
        });
        s.set_slot(tracker);
    }

    pub(crate) fn uninstall(raw: &mut v8::OwnedIsolate) {
        // Dropping the entries clears Weak handles and refunds any outstanding charge.
        drop(raw.remove_slot::<Self>());
    }
}

fn tracker(s: &v8::Isolate) -> &ResizableBufferTracker {
    s.get_slot().expect("buffer tracker installed")
}

fn reserve_with_reconcile(s: &mut PinScope<'_, '_>, bytes: usize) -> JsResult<Charge> {
    if !tracker(s).allocator.try_charge_external(bytes) {
        if bytes > tracker(s).allocator.total_budget {
            return Err(throw_quota_error(s));
        }
        ResizableBufferTracker::sweep(s);
        if !tracker(s).allocator.try_charge_external(bytes) {
            // Page-backed allocations bypass V8's ArrayBuffer allocator and
            // its GC retries. Complete sweeping before trying their charge again.
            s.low_memory_notification();
            ResizableBufferTracker::sweep(s);
            sample_heap(s);
            if s.is_execution_terminating() || !tracker(s).allocator.try_charge_external(bytes) {
                return Err(throw_quota_error(s));
            }
        }
    }
    Ok(Charge {
        allocator: Arc::clone(&tracker(s).allocator),
        bytes: Cell::new(bytes),
    })
}

fn remove_detached_entry(s: &mut PinScope<'_, '_>, object: Local<'_, Object>) {
    if tracker(s).buffers.is_empty()
        || !Local::<ArrayBuffer>::try_from(object).is_ok_and(|buffer| buffer.was_detached())
    {
        return;
    }
    let hash = object.get_identity_hash();
    let Some(mut bucket) = s
        .get_slot_mut::<ResizableBufferTracker>()
        .expect("buffer tracker installed")
        .buffers
        .remove(&hash)
    else {
        return;
    };
    bucket.retain(|entry| {
        let keep = entry.weak.to_local(s).is_some_and(|live| live != object);
        if !keep {
            entry.charge.release();
        }
        keep
    });
    if !bucket.is_empty() {
        s.get_slot_mut::<ResizableBufferTracker>()
            .expect("buffer tracker installed")
            .buffers
            .insert(hash, bucket);
    }
}

fn track(s: &mut PinScope<'_, '_>, object: Local<'_, Object>, charge: Charge) {
    let charge = Rc::new(charge);
    // Release at GC even when the next allocation is an implicit fixed backing
    // store (e.g. a typed array) and cannot sweep JS objects before V8 retries.
    let collected = Rc::clone(&charge);
    let weak = Weak::with_finalizer(s, object, Box::new(move |_| collected.release()));
    s.get_slot_mut::<ResizableBufferTracker>()
        .expect("buffer tracker installed")
        .buffers
        .entry(object.get_identity_hash())
        .or_default()
        .push(Buffer { weak, charge });
}

pub(crate) fn sample_heap(s: &mut v8::Isolate) {
    let used = s.get_heap_statistics().used_heap_size();
    tracker(s).allocator.set_managed_used(used);
}

fn length(value: Local<'_, Value>) -> usize {
    // Only bootstrap closures call these bindings, with non-negative numeric indices.
    Local::<v8::Number>::try_from(value)
        .expect("buffer length normalized")
        .value() as usize
}

fn operation<'s>(args: &FunctionCallbackArguments<'s>) -> Local<'s, Function> {
    Local::<Function>::try_from(args.get(0)).expect("private buffer operation")
}

fn construct<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let invoke = operation(&args);
    let recv = v8::undefined(s);
    let len = args.get(2);
    let max = args.get(3);
    sample_heap(s);
    let charge = if max.is_undefined() {
        None
    } else {
        if reserved_bytes(length(max)) > tracker(s).allocator.total_budget {
            return Err(throw_quota_error(s));
        }
        Some(reserve_with_reconcile(s, committed_bytes(length(len)))?)
    };
    let result = invoke
        .call(s, recv.into(), &[args.get(1), len, max])
        .ok_or(PendingException)?;
    if let Some(charge) = charge {
        track(
            s,
            Local::try_from(result).expect("ArrayBuffer constructor returns an object"),
            charge,
        );
    }
    Ok(result)
}

fn resize<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let receiver = args.get(1);
    let new_length = args.get(2);
    let raw = operation(&args);
    let ab = Local::<ArrayBuffer>::try_from(receiver).ok();
    // ToNumber can detach the receiver. Refund it and let V8 report the error.
    if let Some(buffer) = ab.filter(|buffer| buffer.was_detached()) {
        remove_detached_entry(s, buffer.into());
        return raw.call(s, receiver, &[new_length]).ok_or(PendingException);
    }
    let object =
        Local::<Object>::try_from(receiver).expect("resizable buffer checked in bootstrap");
    let charge = tracker(s)
        .buffers
        .get(&object.get_identity_hash())
        .and_then(|bucket| {
            bucket
                .iter()
                .find(|entry| entry.weak.to_local(s) == Some(object))
                .map(|entry| Rc::clone(&entry.charge))
        });
    let Some(charge) = charge else {
        return Err(throw_type_error(
            s,
            "resizable buffer is not owned by this runtime",
        ));
    };
    let old = charge.bytes.get();
    let requested = committed_bytes(length(new_length));
    let extra = requested.saturating_sub(old);
    let delta = if extra == 0 {
        None
    } else {
        sample_heap(s);
        Some(reserve_with_reconcile(s, extra)?)
    };
    let result = raw.call(s, receiver, &[new_length]);
    // Reconcile from the buffer even on termination, in case V8 already resized it.
    let actual = committed_bytes(ab.map_or_else(
        || {
            Local::<SharedArrayBuffer>::try_from(receiver)
                .expect("growable shared buffer")
                .byte_length()
        },
        |buffer| buffer.byte_length(),
    ));
    let reserved = old + delta.as_ref().map_or(0, |delta| delta.bytes.replace(0));
    charge.bytes.set(reserved);
    charge.reconcile(actual);
    result.ok_or(PendingException)
}

fn transfer<'s>(
    s: &mut PinScope<'s, '_>,
    args: FunctionCallbackArguments<'s>,
) -> JsResult<Local<'s, Value>> {
    let raw = operation(&args);
    let receiver = args.get(1);
    let len = args.get(2);
    sample_heap(s);
    let charge = if args.get(3).is_true() {
        // V8 allocates the destination before detaching a resizable source.
        Some(reserve_with_reconcile(s, committed_bytes(length(len)))?)
    } else {
        None
    };
    let result = raw.call(s, receiver, &[len]);
    if let Ok(object) = Local::<Object>::try_from(receiver) {
        remove_detached_entry(s, object);
    }
    let result = result.ok_or(PendingException)?;
    if let Some(charge) = charge {
        let buffer =
            Local::<ArrayBuffer>::try_from(result).expect("transfer returns an ArrayBuffer");
        if buffer.is_resizable_by_user_javascript() {
            charge.reconcile(committed_bytes(buffer.byte_length()));
            track(s, buffer.into(), charge);
        }
    }
    Ok(result)
}

pub(crate) fn install(
    s: &mut PinScope<'_, '_>,
    allocator: Arc<BoundedArrayBufferAllocator>,
) -> JsResult<()> {
    let claim_quota_error = binding(s, |s, args| {
        if take_unclaimed_denial(s) {
            QuotaErrorRegistry::register(s, args.get(0));
        }
        Ok(v8::undefined(s).into())
    })?;
    let sample = binding(s, |s, _| {
        sample_heap(s);
        Ok(v8::undefined(s).into())
    })?;
    s.set_slot(ResizableBufferTracker {
        allocator,
        buffers: HashMap::new(),
    });
    let construct = binding(s, construct)?;
    let resize = binding(s, resize)?;
    let transfer = binding(s, transfer)?;
    installer(
        s,
        include_str!("buffer_accounting.js"),
        &[
            construct.into(),
            resize.into(),
            transfer.into(),
            claim_quota_error.into(),
            sample.into(),
        ],
    )?;
    Ok(())
}
