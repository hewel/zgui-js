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

pub(crate) fn native_stack_floor(low: usize, budget: usize, sp: usize) -> Result<usize, Diagnostic> {
    let available = sp.saturating_sub(low);
    if available < MIN_STACK_LIMIT_BYTES {
        return Err(Diagnostic::new(
            DiagnosticKind::Engine,
            "runtime",
            "insufficient native stack",
        ));
    }
    Ok(sp - budget.min(available))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalizerPoll {
    Done,
    RanCallback,
    MoreScanWork,
}

pub(crate) struct Finalizers {
    run: Global<Function>,
    scanned_major_gc: u64,
    // Collections during a suspended pass can invalidate its already-scanned prefix.
    pass_major_gc: Option<u64>,
}

impl Finalizers {
    pub(crate) fn install(s: &mut Scope<'_, '_>) -> JsResult<Self> {
        let value = s.bootstrap_script(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/finalization_registry.ibc"
        )))?;
        let run =
            Local::<Function>::try_from(value).expect("finalization bootstrap returns a function");
        Ok(Self {
            run: Global::new(s, run),
            scanned_major_gc: s.vm.heap.major_gcs,
            pass_major_gc: None,
        })
    }

    pub(crate) fn may_have_work(&self, vm: &Vm) -> bool {
        self.scanned_major_gc != vm.heap.major_gcs
    }

    pub(crate) fn poll(&mut self, s: &mut Scope<'_, '_>) -> JsResult<FinalizerPoll> {
        let major_gc = *self.pass_major_gc.get_or_insert(s.vm.heap.major_gcs);
        let run = Local::new(s, &self.run);
        let receiver = js::undefined(s);
        let status = run
            .call(s, receiver.into(), &[])
            .ok_or(PendingException)?
            .uint32_value(s)
            .ok_or(PendingException)?;
        Ok(match status {
            0 => {
                self.scanned_major_gc = major_gc;
                self.pass_major_gc = None;
                FinalizerPoll::Done
            }
            1 => FinalizerPoll::RanCallback,
            2 => FinalizerPoll::MoreScanWork,
            _ => unreachable!("invalid finalization bootstrap result"),
        })
    }
}
