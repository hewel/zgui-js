use std::{cell::Cell, collections::VecDeque, ptr};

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
    // A destructor-free slot is still usable from other TLS destructors.
    static ACTIVE_RETIRED: Cell<*mut Retired> = const { Cell::new(ptr::null_mut()) };
}

pub(crate) struct ThreadBusyGuard {
    // Own the boxed queue through its raw pointer while published in TLS.
    retired: *mut Retired,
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
        if !ACTIVE_RETIRED.get().is_null() {
            return None;
        }
        let retired = Box::into_raw(Box::new(VecDeque::new()));
        ACTIVE_RETIRED.set(retired);
        Some(Self { retired })
    }
}

impl Drop for ThreadBusyGuard {
    fn drop(&mut self) {
        struct ResetActive(*mut Retired);
        impl Drop for ResetActive {
            #[allow(unsafe_code)]
            fn drop(&mut self) {
                ACTIVE_RETIRED.set(ptr::null_mut());
                // SAFETY: This guard owns the allocation and TLS no longer exposes it.
                unsafe { drop(Box::from_raw(self.0)) };
            }
        }
        let _reset = ResetActive(self.retired);
        loop {
            // SAFETY: The queue is owned by this thread's guard. The mutable
            // borrow ends before disposal can reenter retire() and append to it.
            #[allow(unsafe_code)]
            let Some(retired) = (unsafe { &mut *self.retired }).pop_front() else {
                break;
            };
            catch_and_absorb(|| drop(retired));
        }
    }
}

pub(crate) fn retire(inner: Box<RuntimeInner>) {
    let active = ACTIVE_RETIRED.get();
    if active.is_null() {
        let _busy = ThreadBusyGuard::acquire().expect("retirement queue is not active");
        catch_and_absorb(|| drop(inner));
    } else {
        // SAFETY: The owner-thread guard keeps this queue live, and does not
        // borrow it across any call that can retire another runtime.
        #[allow(unsafe_code)]
        unsafe {
            (*active).push_back(inner)
        };
    }
}

const NATIVE_STACK_RESERVE_BYTES: usize = 128 * 1024;
const MIN_ENTRY_STACK_BYTES: usize = 32 * 1024;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn stack_low() -> Result<usize, Diagnostic> {
    let mut attrs = std::mem::MaybeUninit::uninit();
    let mut base = ptr::null_mut();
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
