use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    marker::PhantomData,
    mem::ManuallyDrop,
    rc::Rc,
};

use ibex_vm::Vm;

use crate::{
    Diagnostic, DiagnosticKind, JsResult, MIN_STACK_LIMIT_BYTES, PendingException,
    js::{self, Function, Global, Local, Scope},
    panic_boundary::catch_and_absorb,
    runtime::RuntimeInner,
};

type Retired = VecDeque<Box<RuntimeInner>>;

thread_local! {
    static BUSY: Cell<bool> = const { Cell::new(false) };
    // Keep the queue usable from destructors of thread-local runtimes, too.
    static RETIRED: RefCell<ManuallyDrop<Retired>> = const { RefCell::new(ManuallyDrop::new(VecDeque::new())) };
}

pub(crate) struct ThreadBusyGuard(PhantomData<Rc<()>>);

impl ThreadBusyGuard {
    pub(crate) fn acquire() -> Result<Self, Diagnostic> {
        Self::try_acquire().ok_or_else(|| {
            Diagnostic::new(
                DiagnosticKind::Engine,
                "runtime",
                "nested JsRuntime entry on same thread is forbidden",
            )
        })
    }

    pub(crate) fn try_acquire() -> Option<Self> {
        (!BUSY.replace(true)).then(|| Self(PhantomData))
    }
}

impl Drop for ThreadBusyGuard {
    fn drop(&mut self) {
        // Release the borrow before each teardown; it can enqueue another realm.
        while let Some(retired) = RETIRED.with(|queue| {
            let mut queue = queue.borrow_mut();
            let retired = queue.pop_front();
            if retired.is_none() && queue.capacity() != 0 {
                **queue = VecDeque::new();
            }
            retired
        }) {
            catch_and_absorb(|| drop(retired));
        }
        BUSY.set(false);
    }
}

pub(crate) fn retire(inner: Box<RuntimeInner>) {
    if let Some(_busy) = ThreadBusyGuard::try_acquire() {
        catch_and_absorb(|| drop(inner));
    } else {
        RETIRED.with(|queue| queue.borrow_mut().push_back(inner));
    }
}

const NATIVE_STACK_RESERVE_BYTES: usize = 128 * 1024;
// Charge a conservative logical width for VM-resident frames. Reentrant native
// stack usage has its own entry-relative address check in Ibex.
const STACK_BYTES_PER_FRAME: usize = 256;

pub(crate) fn stack_frames(bytes: usize) -> usize {
    bytes / STACK_BYTES_PER_FRAME
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn stack_low() -> Result<usize, Diagnostic> {
    let mut attrs = std::mem::MaybeUninit::uninit();
    let mut base = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: pthread_self refers to this thread and all out pointers are valid.
    // attrs is queried and destroyed only if initialization succeeds.
    let status = unsafe {
        let status = libc::pthread_getattr_np(libc::pthread_self(), attrs.as_mut_ptr());
        if status == 0 {
            let status = libc::pthread_attr_getstack(attrs.as_ptr(), &mut base, &mut size);
            libc::pthread_attr_destroy(attrs.as_mut_ptr());
            status
        } else {
            status
        }
    };
    if status != 0 || base.is_null() || size <= NATIVE_STACK_RESERVE_BYTES + MIN_STACK_LIMIT_BYTES {
        return Err(Diagnostic::new(
            DiagnosticKind::InvalidLimits,
            "configuration",
            "could not determine usable native thread stack bounds",
        ));
    }
    Ok(base as usize + NATIVE_STACK_RESERVE_BYTES)
}

pub(crate) fn entry_stack_bytes(low: usize, budget: usize, sp: usize) -> Result<usize, Diagnostic> {
    let available = sp.saturating_sub(low);
    if available < MIN_STACK_LIMIT_BYTES {
        return Err(Diagnostic::new(
            DiagnosticKind::Engine,
            "runtime",
            "insufficient native stack",
        ));
    }
    Ok(budget.min(available))
}

pub(crate) struct Finalizers {
    run: Global<Function>,
    scanned_major_gc: u64,
}

impl Finalizers {
    pub(crate) fn install(s: &mut Scope<'_, '_>) -> JsResult<Self> {
        let value = s.eval(FINALIZATION_REGISTRY, "<FinalizationRegistry>")?;
        let run =
            Local::<Function>::try_from(value).expect("finalization bootstrap returns a function");
        Ok(Self {
            run: Global::new(s, run),
            scanned_major_gc: s.vm.heap.major_gcs,
        })
    }

    pub(crate) fn may_have_work(&self, vm: &Vm) -> bool {
        self.scanned_major_gc != vm.heap.major_gcs
    }

    pub(crate) fn run_one(&mut self, s: &mut Scope<'_, '_>) -> JsResult<bool> {
        let major_gc = s.vm.heap.major_gcs;
        let run = Local::new(s, &self.run);
        let receiver = js::undefined(s);
        let ran = run
            .call(s, receiver.into(), &[])
            .ok_or(PendingException)?
            .is_true();
        if !ran {
            self.scanned_major_gc = major_gc;
        }
        Ok(ran)
    }
}

// Registry records are ephemeron values of their registry. Neither the registry nor the
// targets or unregister tokens stay live just because the host will poll for cleanup.
const FINALIZATION_REGISTRY: &str = r#"
(() => {
    'use strict';
    const apply = Reflect.apply;
    delete globalThis.print;
    delete globalThis.__ibex_now_ms;
    const define = Object.defineProperty;
    const WeakRefCtor = WeakRef;
    const deref = WeakRefCtor.prototype.deref;
    const get = WeakMap.prototype.get;
    const set = WeakMap.prototype.set;
    const add = Set.prototype.add;
    const remove = Set.prototype.delete;
    const forEach = Set.prototype.forEach;
    const size = Object.getOwnPropertyDescriptor(Set.prototype, 'size').get;
    const TypeErrorCtor = TypeError;
    const records = new WeakMap();
    const active = new Set();
    const read = (registry) => {
        const record = apply(get, records, [registry]);
        if (!record) throw new TypeErrorCtor('Invalid FinalizationRegistry receiver');
        return record;
    };
    class FinalizationRegistry {
        constructor(callback) {
            if (typeof callback !== 'function') throw new TypeErrorCtor('cleanup callback must be callable');
            apply(set, records, [this, { callback, cells: new Set(), reference: new WeakRefCtor(this) }]);
        }
        register(target, held, token = undefined) {
            const record = read(this);
            if (target === held) throw new TypeErrorCtor('target and holdings must differ');
            const targetRef = new WeakRefCtor(target);
            const tokenRef = token === undefined ? undefined : new WeakRefCtor(token);
            apply(add, record.cells, [{ target: targetRef, held, token: tokenRef }]);
            apply(add, active, [record.reference]);
        }
        unregister(token) {
            const record = read(this);
            new WeakRefCtor(token); // Validate objects and non-registered symbols alike.
            let removed = false;
            apply(forEach, record.cells, [(cell) => {
                if (cell.token !== undefined && apply(deref, cell.token, []) === token) {
                    apply(remove, record.cells, [cell]);
                    removed = true;
                }
            }]);
            if (apply(size, record.cells, []) === 0) apply(remove, active, [record.reference]);
            return removed;
        }
    }
    define(FinalizationRegistry.prototype, Symbol.toStringTag, { value: 'FinalizationRegistry', configurable: true });
    define(globalThis, 'FinalizationRegistry', { value: FinalizationRegistry, writable: true, configurable: true });
    return () => {
        let ready;
        let callback;
        apply(forEach, active, [(reference) => {
            if (ready !== undefined) return;
            const registry = apply(deref, reference, []);
            if (registry === undefined) {
                apply(remove, active, [reference]);
                return;
            }
            const record = read(registry);
            apply(forEach, record.cells, [(cell) => {
                if (ready === undefined && apply(deref, cell.target, []) === undefined) {
                    ready = cell;
                    callback = record.callback;
                    apply(remove, record.cells, [cell]);
                }
            }]);
            if (apply(size, record.cells, []) === 0) apply(remove, active, [reference]);
        }]);
        if (ready === undefined) return false;
        apply(callback, undefined, [ready.held]);
        return true;
    };
})()
"#;
