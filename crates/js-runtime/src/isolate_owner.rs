use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    marker::PhantomData,
    mem::ManuallyDrop,
    rc::Rc,
};

use crate::{Diagnostic, DiagnosticKind, panic_boundary::catch_and_absorb, runtime::RuntimeInner};

#[derive(Debug)]
pub(crate) struct ParkedIsolate(Option<v8::OwnedIsolate>);

impl ParkedIsolate {
    #[allow(unsafe_code)]
    pub(crate) fn park(raw: v8::OwnedIsolate) -> Self {
        // SAFETY: Isolate::new entered this isolate on this thread; no scopes are open.
        unsafe { raw.exit() };
        Self(Some(raw))
    }

    pub(crate) fn enter(&mut self) -> Entered<'_> {
        let raw = self
            .0
            .as_mut()
            .expect("runtime isolate has not been disposed");
        enter(raw);
        Entered { raw }
    }

    pub(crate) fn take_entered(&mut self) -> Option<v8::OwnedIsolate> {
        let mut raw = self.0.take()?;
        enter(&mut raw);
        Some(raw)
    }
}

impl Drop for ParkedIsolate {
    fn drop(&mut self) {
        drop(self.take_entered());
    }
}

#[allow(unsafe_code)]
fn enter(raw: &mut v8::OwnedIsolate) {
    // SAFETY: The isolate was parked on this same owner thread. The owner guard
    // prevents nested entries; either Entered or OwnedIsolate will balance enter.
    unsafe { raw.enter() };
}

pub(crate) struct Entered<'a> {
    pub(crate) raw: &'a mut v8::OwnedIsolate,
}

impl Drop for Entered<'_> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: The entry's scopes are gone and this isolate is still current.
        unsafe { self.raw.exit() };
    }
}

type Retired = VecDeque<Box<RuntimeInner>>;

thread_local! {
    static BUSY: Cell<bool> = const { Cell::new(false) };
    // Runtime TLS destructors may retire more runtimes. Keep this TLS usable
    // during thread exit and release any queue allocation in the guard instead.
    static RETIRED: RefCell<ManuallyDrop<Retired>> = const {
        RefCell::new(ManuallyDrop::new(VecDeque::new()))
    };
}

pub(crate) struct ThreadBusyGuard {
    _owner_thread: PhantomData<Rc<()>>,
}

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
        (!BUSY.replace(true)).then(|| Self {
            _owner_thread: PhantomData,
        })
    }
}

impl Drop for ThreadBusyGuard {
    fn drop(&mut self) {
        // Pop before dropping: teardown can enqueue other runtimes.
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
const MIN_ENTRY_STACK_BYTES: usize = 32 * 1024;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn stack_low() -> Result<usize, Diagnostic> {
    let mut attrs = std::mem::MaybeUninit::uninit();
    let mut base = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: pthread_self refers to this thread; all out pointers are writable,
    // and attrs is queried and destroyed only if initialization succeeds.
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
    if status != 0 || base.is_null() || size <= NATIVE_STACK_RESERVE_BYTES + MIN_ENTRY_STACK_BYTES {
        return Err(Diagnostic::new(
            DiagnosticKind::InvalidLimits,
            "configuration",
            "could not determine usable native thread stack bounds",
        ));
    }
    Ok(base as usize + NATIVE_STACK_RESERVE_BYTES)
}

pub(crate) fn entry_stack_limit(low: usize, budget: usize, sp: usize) -> Result<usize, Diagnostic> {
    if sp <= low + MIN_ENTRY_STACK_BYTES {
        return Err(Diagnostic::new(
            DiagnosticKind::Engine,
            "runtime",
            "insufficient native stack",
        ));
    }
    Ok(sp.saturating_sub(budget).max(low))
}

#[allow(unsafe_code)]
unsafe extern "C" {
    pub(crate) fn v8__Isolate__GetCurrent() -> *mut std::ffi::c_void;
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
pub(crate) fn set_stack_limit(_: &mut v8::OwnedIsolate, limit: usize) {
    unsafe extern "C" {
        #[link_name = "_ZN2v87Isolate13SetStackLimitEm"]
        fn v8_isolate_set_stack_limit(isolate: *mut std::ffi::c_void, stack_limit: usize);
    }
    // SAFETY: In pinned V8 158.0.0, the 64-bit Unix Itanium C++ ABI passes
    // this non-virtual member's receiver before its uintptr_t argument. The
    // borrowed isolate is current, and limit is inside this thread's stack.
    unsafe { v8_isolate_set_stack_limit(v8__Isolate__GetCurrent(), limit) };
}
