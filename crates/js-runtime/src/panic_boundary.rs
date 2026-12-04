use std::{
    any::Any,
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
};

pub(crate) fn drop_panic_payload(payload: Box<dyn Any + Send>) {
    if let Err(nested) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // The replacement payload may have its own panicking destructor.
        mem::forget(nested);
    }
}

pub(crate) fn catch_and_absorb(f: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        drop_panic_payload(payload);
    }
}
