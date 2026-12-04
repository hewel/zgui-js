use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};

/// Smallest admitted total managed heap and ArrayBuffer reservation.
pub const MIN_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
// Emergency old-space headroom, outside the normal heap + ArrayBuffer partition.
// V8 can admit a large object in young space and then promote it before the
// terminating isolate reaches a JS interrupt check.
const HEAP_TERMINATION_HEADROOM: usize = 8 * 1024 * 1024;

// V8 158 HeapAllocator::RetryCustomAllocate tries two full collections
// with a backing-store retry after each, before the last-resort callback.
// Managed allocations cannot make those intervening allocator calls.
const IDLE: u8 = 0;
const AB_DENIED_0: u8 = 1;
const IN_AB_GC_0: u8 = 2;
const AWAITING_RETRY_1: u8 = 3;
const AB_DENIED_1: u8 = 4;
const IN_AB_GC_1: u8 = 5;
const AWAITING_RETRY_2: u8 = 6;
const AB_DENIED_2: u8 = 7;

pub(crate) struct BoundedArrayBufferAllocator {
    cap: AtomicUsize,
    live: AtomicUsize,
    peak: AtomicUsize,
    retry_state: AtomicU8,
    unclaimed_denials: AtomicUsize,
}

impl BoundedArrayBufferAllocator {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap: cap.into(),
            live: 0.into(),
            peak: 0.into(),
            retry_state: IDLE.into(),
            unclaimed_denials: 0.into(),
        }
    }

    pub(crate) fn live(&self) -> u64 {
        self.live.load(Ordering::Relaxed) as u64
    }
    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed) as u64
    }

    pub(crate) fn reset_entry(&self) {
        self.reset_retry_state();
        self.unclaimed_denials.store(0, Ordering::Release);
    }

    fn reset_retry_state(&self) {
        self.retry_state.store(IDLE, Ordering::Relaxed);
    }

    pub(crate) fn take_unclaimed_denial(&self) -> bool {
        self.reset_retry_state();
        self.unclaimed_denials.swap(0, Ordering::Acquire) != 0
    }

    pub(crate) fn set_cap(&self, cap: usize) {
        self.cap.store(cap, Ordering::Relaxed);
    }

    pub(crate) fn cap(&self) -> usize {
        self.cap.load(Ordering::Relaxed)
    }

    fn record_denial(&self) {
        self.unclaimed_denials.fetch_add(1, Ordering::Relaxed);
        self.retry_state
            .update(Ordering::Relaxed, Ordering::Relaxed, |state| match state {
                AWAITING_RETRY_1 => AB_DENIED_1,
                AWAITING_RETRY_2 | AB_DENIED_2 => AB_DENIED_2,
                _ => AB_DENIED_0,
            });
    }

    fn charge(&self, bytes: usize) -> Option<usize> {
        let cap = self.cap();
        self.live
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                old.checked_add(bytes).filter(|&total| total <= cap)
            })
            .ok()
            .map(|old| old + bytes)
    }

    pub(crate) fn try_charge_external(&self, bytes: usize) -> bool {
        if let Some(live) = self.charge(bytes) {
            self.peak.fetch_max(live, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub(crate) fn release_external(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let _ = self
            .live
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                Some(old.saturating_sub(bytes))
            });
    }

    #[allow(unsafe_code)]
    pub(crate) fn v8_allocator(this: &Arc<Self>) -> v8::UniqueRef<v8::Allocator> {
        static VTABLE: v8::RustAllocatorVtable<BoundedArrayBufferAllocator> =
            v8::RustAllocatorVtable {
                allocate,
                allocate_uninitialized,
                free,
                drop: drop_allocator,
            };
        // SAFETY: The allocator owns one Arc reference until VTABLE.drop; callbacks
        // use the matching type and access only atomic counters and libc allocation.
        unsafe { v8::new_rust_allocator(Arc::into_raw(Arc::clone(this)), &VTABLE) }
    }

    fn allocate(&self, len: usize, malloc: impl FnOnce(usize) -> *mut c_void) -> *mut c_void {
        let size = len.max(1);
        let Some(live) = self.charge(size) else {
            self.record_denial();
            return ptr::null_mut();
        };
        let data = malloc(size);
        if data.is_null() {
            self.release_external(size);
            self.record_denial();
        } else {
            // A successful retry leaves no exception for an outer wrapper to claim.
            self.reset_entry();
            self.peak.fetch_max(live, Ordering::Relaxed);
        }
        data
    }
}

#[allow(unsafe_code)]
extern "C" fn allocate(stats: &BoundedArrayBufferAllocator, len: usize) -> *mut c_void {
    // SAFETY: libc allocates `size` zeroed bytes or returns null.
    stats.allocate(len, |size| unsafe { libc::calloc(1, size) })
}

#[allow(unsafe_code)]
extern "C" fn allocate_uninitialized(
    stats: &BoundedArrayBufferAllocator,
    len: usize,
) -> *mut c_void {
    // SAFETY: V8 requests uninitialized storage; libc returns `size` bytes or null.
    stats.allocate(len, |size| unsafe { libc::malloc(size) })
}

/// # Safety
/// The allocator must own `data`, and `len` must be the original allocation length.
#[allow(unsafe_code)]
unsafe extern "C" fn free(stats: &BoundedArrayBufferAllocator, data: *mut c_void, len: usize) {
    if !data.is_null() {
        // SAFETY: V8 passes back the pointer allocated with libc and its exact length.
        unsafe { libc::free(data) };
        stats.release_external(len.max(1));
    }
}

/// # Safety
/// V8 calls this once with the Arc reference transferred at allocator creation.
#[allow(unsafe_code)]
unsafe extern "C" fn drop_allocator(stats: *const BoundedArrayBufferAllocator) {
    // SAFETY: This consumes the single reference created with Arc::into_raw.
    drop(unsafe { Arc::from_raw(stats) });
}

pub(crate) struct HeapGuard {
    handle: v8::IsolateHandle,
    oom_triggered: AtomicBool,
    gc_epoch: Arc<AtomicU64>,
    allocator: Arc<BoundedArrayBufferAllocator>,
}

impl HeapGuard {
    pub(crate) fn install(
        isolate: &mut v8::OwnedIsolate,
        allocator: Arc<BoundedArrayBufferAllocator>,
    ) -> Arc<Self> {
        let guard = Arc::new(Self {
            handle: isolate.thread_safe_handle(),
            oom_triggered: false.into(),
            gc_epoch: Arc::new(AtomicU64::new(0)),
            allocator,
        });
        let data = Arc::as_ptr(&guard).cast_mut().cast();
        isolate.add_near_heap_limit_callback(near_heap_limit, data);
        isolate.add_gc_prologue_callback(gc_prologue, data, v8::GCType::kGCTypeMarkSweepCompact);
        isolate.add_gc_epilogue_callback(gc_epilogue, data, v8::GCType::kGCTypeAll);
        guard
    }

    pub(crate) fn poisoned(&self) -> bool {
        self.oom_triggered.load(Ordering::Acquire)
    }

    pub(crate) fn gc_epoch(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.gc_epoch)
    }

    pub(crate) fn uninstall(self: &Arc<Self>, isolate: &mut v8::OwnedIsolate) {
        let data = Arc::as_ptr(self).cast_mut().cast();
        isolate.remove_near_heap_limit_callback(near_heap_limit, 0);
        isolate.remove_gc_prologue_callback(gc_prologue, data);
        isolate.remove_gc_epilogue_callback(gc_epilogue, data);
    }
}

#[allow(unsafe_code)]
unsafe extern "C" fn gc_prologue(
    _: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: V8 filters for full GC; the runtime owns the guard until removal.
    let guard = unsafe { &*data.cast::<HeapGuard>() };
    guard
        .allocator
        .retry_state
        .update(Ordering::Relaxed, Ordering::Relaxed, |state| match state {
            AB_DENIED_0 => IN_AB_GC_0,
            AB_DENIED_1 => IN_AB_GC_1,
            _ => IDLE,
        });
}

#[allow(unsafe_code)]
unsafe extern "C" fn gc_epilogue(
    _: v8::UnsafeRawIsolatePtr,
    gc_type: v8::GCType,
    _: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: The runtime owns the guard until the callback is removed.
    let guard = unsafe { &*data.cast::<HeapGuard>() };
    guard.gc_epoch.fetch_add(1, Ordering::Relaxed);
    if gc_type != v8::GCType::kGCTypeMarkSweepCompact {
        return;
    }
    guard
        .allocator
        .retry_state
        .update(Ordering::Relaxed, Ordering::Relaxed, |state| match state {
            IN_AB_GC_0 => AWAITING_RETRY_1,
            IN_AB_GC_1 => AWAITING_RETRY_2,
            _ => IDLE,
        });
}

/// # Safety
/// `data` points to the live HeapGuard registered for the duration of this callback.
#[allow(unsafe_code)]
unsafe extern "C" fn near_heap_limit(data: *mut c_void, current: usize, _: usize) -> usize {
    // SAFETY: The Arc keeps the guard stable until the runtime removes the callback.
    let guard = unsafe { &*data.cast::<HeapGuard>() };
    if guard.poisoned()
        || matches!(
            guard.allocator.retry_state.swap(IDLE, Ordering::Relaxed),
            AB_DENIED_0 | AB_DENIED_1 | AB_DENIED_2
        )
    {
        // Ineffective GC can skip retries. Exempt one check, not later checks
        // of the managed heap during last-resort collection.
        return current;
    }
    guard.oom_triggered.store(true, Ordering::Release);
    guard.handle.terminate_execution();
    current.saturating_add(HEAP_TERMINATION_HEADROOM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(unsafe_code)]
    fn allocator_charges_zero_and_refunds_free_and_failed_malloc() {
        let stats = BoundedArrayBufferAllocator::new(4);
        let empty = allocate(&stats, 0);
        assert!(!empty.is_null());
        assert_eq!(stats.live(), 1);
        assert!(allocate(&stats, 4).is_null());
        assert!(stats.allocate(3, |_| ptr::null_mut()).is_null());
        assert_eq!(stats.live(), 1);
        // SAFETY: `empty` was just allocated by this allocator with length zero.
        unsafe { free(&stats, empty, 0) };
        let full = allocate_uninitialized(&stats, 4);
        assert!(!full.is_null());
        // SAFETY: `full` was just allocated by this allocator with length four.
        unsafe { free(&stats, full, 4) };
        assert_eq!((stats.live(), stats.peak()), (0, 4));
    }

    #[test]
    #[allow(unsafe_code)]
    fn last_resort_exempts_only_one_check_at_any_buffer_retry_stage() {
        crate::platform::ensure_v8_initialized();
        for state in [AB_DENIED_0, AB_DENIED_1, AB_DENIED_2] {
            let mut isolate = v8::Isolate::new(v8::CreateParams::default());
            let stats = Arc::new(BoundedArrayBufferAllocator::new(4));
            let guard = HeapGuard::install(&mut isolate, Arc::clone(&stats));
            let data = Arc::as_ptr(&guard).cast_mut().cast();
            stats.retry_state.store(state, Ordering::Relaxed);
            let limit = 16 * 1024 * 1024;
            // SAFETY: `guard` is live and registered with this isolate.
            unsafe {
                assert_eq!(near_heap_limit(data, limit, limit), limit);
                assert!(!guard.poisoned());
                assert_eq!(
                    near_heap_limit(data, limit, limit),
                    limit + HEAP_TERMINATION_HEADROOM
                );
            }
            assert!(guard.poisoned());
            guard.uninstall(&mut isolate);
        }
    }
}
