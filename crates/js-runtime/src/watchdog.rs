use std::{
    io,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CANCEL_POLL: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FireReason {
    Timeout,
    Cancelled,
    Formatting,
}

enum Status {
    Idle,
    Armed {
        deadline: Instant,
        timeout: FireReason,
    },
    Fired(FireReason),
    Stop,
}

struct State {
    generation: u64,
    status: Status,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("watchdog state mutex poisoned")
    }
}

pub(crate) struct Watchdog {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    pub(crate) fn new(handle: v8::IsolateHandle, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                status: Status::Idle,
            }),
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

    pub(crate) fn arm(&self, deadline: Instant, timeout: FireReason) -> Arm<'_> {
        let mut state = self.shared.lock();
        state.generation = state.generation.wrapping_add(1);
        state.status = Status::Armed { deadline, timeout };
        self.shared.wake.notify_one();
        Arm {
            shared: &self.shared,
            generation: state.generation,
        }
    }
}

fn watch(shared: &Shared, handle: &v8::IsolateHandle, cancel: &AtomicBool) {
    let mut state = shared.lock();
    loop {
        match state.status {
            Status::Stop => break,
            Status::Idle | Status::Fired(_) => {
                state = shared
                    .wake
                    .wait(state)
                    .expect("watchdog state mutex poisoned");
            }
            Status::Armed { deadline, timeout } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let reason = if cancel.load(Ordering::Acquire) {
                    Some(FireReason::Cancelled)
                } else if remaining.is_zero() {
                    Some(timeout)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    // The generation cannot change between observing Armed and terminating:
                    // disarm and rearm use this same mutex.
                    handle.terminate_execution();
                    state.status = Status::Fired(reason);
                } else {
                    (state, _) = shared
                        .wake
                        .wait_timeout(state, remaining.min(CANCEL_POLL))
                        .expect("watchdog state mutex poisoned");
                }
            }
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.shared.lock().status = Status::Stop;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) struct Arm<'a> {
    shared: &'a Shared,
    generation: u64,
}

impl Arm<'_> {
    pub(crate) fn fired(&self) -> Option<FireReason> {
        match self.shared.lock().status {
            Status::Fired(reason) => Some(reason),
            _ => None,
        }
    }

    pub(crate) fn begin_formatting(&self, limit: Duration) {
        let mut state = self.shared.lock();
        if let Status::Armed { deadline, timeout } = &mut state.status {
            if let Some(end) = Instant::now().checked_add(limit) {
                *deadline = (*deadline).min(end);
            }
            *timeout = FireReason::Formatting;
            self.shared.wake.notify_one();
        }
    }

    pub(crate) fn disarm(&self) -> Option<FireReason> {
        let mut state = self.shared.lock();

        if state.generation != self.generation {
            return None;
        }
        let previous = std::mem::replace(&mut state.status, Status::Idle);
        match previous {
            Status::Fired(reason) => Some(reason),
            _ => None,
        }
    }
    pub(crate) fn limit_execution(&self, limit: Duration) -> ExecutionLimit<'_> {
        let mut state = self.shared.lock();
        let previous = if let Status::Armed { deadline, .. } = &mut state.status {
            let previous = *deadline;
            *deadline = previous.min(Instant::now() + limit);
            self.shared.wake.notify_one();
            Some(previous)
        } else {
            None
        };
        ExecutionLimit {
            shared: self.shared,
            previous,
        }
    }
}

impl Drop for Arm<'_> {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub(crate) struct ExecutionLimit<'a> {
    shared: &'a Shared,
    previous: Option<Instant>,
}

impl Drop for ExecutionLimit<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if let Some(previous) = self.previous
            && let Status::Armed { deadline, .. } = &mut state.status
        {
            *deadline = previous;
            self.shared.wake.notify_one();
        }
    }
}

/// Clears V8's termination state after the last scope unwinds, including Rust panics.
pub(crate) struct Execution<'a> {
    pub(crate) raw: &'a mut v8::OwnedIsolate,
    pub(crate) arm: Arm<'a>,
}

impl Execution<'_> {
    pub(crate) fn finish(&self) -> Option<FireReason> {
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
        self.finish();
    }
}
