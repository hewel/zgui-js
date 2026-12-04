use std::{
    cell::Cell,
    io,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering, fence},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// The public cancellation flag can change without notifying the watchdog.
const CANCEL_POLL_NS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FireReason {
    Timeout,
    Cancelled,
    Formatting,
}

#[derive(Default)]
struct State {
    stop: bool,
    cancelled: bool,
}

struct Shared {
    epoch: Instant,
    active_generation: AtomicU64,
    active_deadline_ns: AtomicU64,
    fired_generation: AtomicU64,
    watchdog_wake_at_ns: AtomicU64,
    cancel_observable: AtomicBool,
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("watchdog state mutex poisoned")
    }

    fn timestamp(&self, instant: Instant) -> u64 {
        u64::try_from(instant.saturating_duration_since(self.epoch).as_nanos())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    fn publish_wake(&self, deadline: u64) {
        self.watchdog_wake_at_ns.store(deadline, Ordering::Release);
        // Paired with arm's fence: either arm sees this wake time or we
        // see the new deadline before sleeping, including indefinite sleep.
        fence(Ordering::SeqCst);
    }

    fn needs_wake(&self, deadline: u64) -> bool {
        let wake_at = self.watchdog_wake_at_ns.load(Ordering::Acquire);
        wake_at == 0 || deadline < wake_at
    }

    fn deadline(&self) -> u64 {
        self.active_deadline_ns.load(Ordering::Acquire)
    }

    fn generation(&self) -> u64 {
        self.active_generation.load(Ordering::Acquire)
    }
}

pub(crate) struct Watchdog {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    pub(crate) fn new(
        handle: v8::IsolateHandle,
        cancel: Arc<AtomicBool>,
        cancel_observable: bool,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            epoch: Instant::now(),
            active_generation: AtomicU64::new(0),
            active_deadline_ns: AtomicU64::new(0),
            fired_generation: AtomicU64::new(0),
            watchdog_wake_at_ns: AtomicU64::new(0),
            cancel_observable: AtomicBool::new(cancel_observable),
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("zgui-v8-watchdog".into())
            .spawn(move || watch(&worker, &handle, &cancel))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub(crate) fn observe_cancel(&self) {
        let shared = &self.shared;
        if !shared.cancel_observable.load(Ordering::Acquire) {
            // Serialize the first export with the worker's decision to sleep.
            let _state = shared.lock();
            shared.cancel_observable.store(true, Ordering::Release);
            shared.wake.notify_one();
        }
    }

    pub(crate) fn arm(&self, deadline: Instant, timeout: FireReason) -> Arm<'_> {
        let shared = &self.shared;
        let generation = shared.generation().wrapping_add(1).max(1);
        let deadline = shared.timestamp(deadline);
        shared
            .active_generation
            .store(generation, Ordering::Release);
        shared.active_deadline_ns.store(deadline, Ordering::Release);
        fence(Ordering::SeqCst);
        if shared.needs_wake(deadline) {
            let _state = shared.lock();
            if shared.needs_wake(deadline) {
                shared.wake.notify_one();
            }
        }
        Arm {
            shared,
            generation,
            timeout: Cell::new(timeout),
        }
    }
}

fn watch(shared: &Shared, handle: &v8::IsolateHandle, cancel: &AtomicBool) {
    let mut state = shared.lock();
    while !state.stop {
        let deadline = shared.deadline();
        let generation = shared.generation();
        let fired = shared.fired_generation.load(Ordering::Relaxed);
        if deadline == 0 || generation == fired {
            shared.publish_wake(0);
            if shared.deadline() == 0 || shared.generation() == fired {
                state = shared
                    .wake
                    .wait(state)
                    .expect("watchdog state mutex poisoned");
            }
            continue;
        }

        let now = shared.timestamp(Instant::now());
        let cancel_observable = shared.cancel_observable.load(Ordering::Acquire);
        let cancelled = cancel_observable && cancel.load(Ordering::Acquire);
        if cancelled || now >= deadline {
            // Claim before validating. Either disarm sees the claim and
            // waits for termination, or this recheck sees its cleared
            // deadline (or the next arm's generation, even at the same deadline).
            shared.fired_generation.store(generation, Ordering::Release);
            fence(Ordering::SeqCst);
            if shared.deadline() == deadline && shared.generation() == generation {
                state.cancelled = cancelled;
                handle.terminate_execution();
            } else {
                shared.fired_generation.store(0, Ordering::Release);
            }
            continue;
        }

        let wake_at = if cancel_observable {
            deadline.min(now.saturating_add(CANCEL_POLL_NS))
        } else {
            deadline
        };
        shared.publish_wake(wake_at);
        if shared.deadline() >= wake_at {
            let remaining = wake_at.saturating_sub(shared.timestamp(Instant::now()));
            if remaining != 0 {
                (state, _) = shared
                    .wake
                    .wait_timeout(state, Duration::from_nanos(remaining))
                    .expect("watchdog state mutex poisoned");
            }
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) struct Arm<'a> {
    shared: &'a Shared,
    generation: u64,
    timeout: Cell<FireReason>,
}

impl Arm<'_> {
    pub(crate) fn fired(&self) -> Option<FireReason> {
        self.claimed_state().map(|state| self.fire_reason(&state))
    }

    fn claimed_state(&self) -> Option<MutexGuard<'_, State>> {
        if !self.is_claimed() {
            return None;
        }
        let state = self.shared.lock();
        self.is_claimed().then_some(state)
    }

    fn fire_reason(&self, state: &State) -> FireReason {
        if state.cancelled {
            FireReason::Cancelled
        } else {
            self.timeout.get()
        }
    }

    fn is_claimed(&self) -> bool {
        self.shared.fired_generation.load(Ordering::Acquire) == self.generation
    }

    pub(crate) fn begin_formatting(&self, limit: Duration) {
        let _state = self.shared.lock();
        if !self.is_claimed() {
            self.timeout.set(FireReason::Formatting);
            self.shorten(limit);
        }
    }

    fn disarm(&self) -> Option<FireReason> {
        self.shared.active_deadline_ns.store(0, Ordering::Release);
        // Pairs with the fence after the watchdog's claim.
        fence(Ordering::SeqCst);
        let state = self.claimed_state()?;
        let reason = self.fire_reason(&state);
        self.shared.fired_generation.store(0, Ordering::Release);
        Some(reason)
    }

    pub(crate) fn limit_execution(&self, limit: Duration) -> ExecutionLimit<'_> {
        let _state = self.shared.lock();
        ExecutionLimit {
            arm: self,
            previous: if self.is_claimed() {
                None
            } else {
                self.shorten(limit)
            },
        }
    }

    // Called with the mutex held: the worker cannot publish a new wake time.
    fn shorten(&self, limit: Duration) -> Option<u64> {
        let end = Instant::now().checked_add(limit)?;
        let deadline = self.shared.timestamp(end);
        let previous = self.shared.deadline();
        if deadline >= previous {
            return None;
        }
        self.shared
            .active_deadline_ns
            .store(deadline, Ordering::Release);
        if self.shared.needs_wake(deadline) {
            self.shared.wake.notify_one();
        }
        Some(previous)
    }
}

pub(crate) struct ExecutionLimit<'a> {
    arm: &'a Arm<'a>,
    previous: Option<u64>,
}

impl Drop for ExecutionLimit<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous {
            let _state = self.arm.shared.lock();
            if !self.arm.is_claimed() {
                // Extending the deadline cannot require an earlier wake.
                self.arm
                    .shared
                    .active_deadline_ns
                    .store(previous, Ordering::Release);
            }
        }
    }
}

/// Clears V8's termination state after the last scope unwinds, including Rust panics.
pub(crate) struct Execution<'a> {
    pub(crate) raw: &'a mut v8::OwnedIsolate,
    pub(crate) arm: Arm<'a>,
    finished: bool,
}

impl<'a> Execution<'a> {
    pub(crate) fn new(raw: &'a mut v8::OwnedIsolate, arm: Arm<'a>) -> Self {
        Self {
            raw,
            arm,
            finished: false,
        }
    }

    pub(crate) fn finish(&mut self) -> Option<FireReason> {
        self.finished = true;
        let fired = self.arm.disarm();
        // On a race the termination interrupt may still be queued, not yet visible
        // through is_execution_terminating(). Cancel even if no TryCatch saw it.
        if fired.is_some() || self.raw.is_execution_terminating() {
            self.raw.cancel_terminate_execution();
        }
        fired
    }
}

impl Drop for Execution<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledged_fire_does_not_interrupt_the_wrapped_generation() {
        crate::ensure_v8_initialized();
        let isolate = v8::Isolate::new(v8::CreateParams::default());
        let watchdog = Watchdog::new(
            isolate.thread_safe_handle(),
            Arc::new(AtomicBool::new(false)),
            false,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let arm = watchdog.arm(deadline, FireReason::Timeout);
        {
            let _state = watchdog.shared.lock();
            // Seed the state immediately after a timeout claim.
            watchdog
                .shared
                .fired_generation
                .store(arm.generation, Ordering::Release);
        }
        assert_eq!(arm.disarm(), Some(FireReason::Timeout));
        watchdog
            .shared
            .active_generation
            .store(u64::MAX, Ordering::Release);
        let wrapped = watchdog.arm(deadline, FireReason::Timeout);
        assert_eq!(wrapped.fired(), None);
        assert_eq!(wrapped.disarm(), None);
    }
}
