use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use ibex_value::Value as RawValue;
use ibex_vm::{Vm, host::HostRoot};

use crate::{
    Diagnostic, DiagnosticKind, RejectionDrain, RejectionPolicy, RejectionUpdate, helpers,
    js::{self, Local, Scope, Value},
    memory, watchdog,
};

pub(crate) const PHASE: &str = "promise rejection";

struct Rejection {
    promise: HostRoot,
    reported: Option<Diagnostic>,
}

pub(crate) struct RejectionTracker {
    records: BTreeMap<u64, Rejection>,
    pending: BTreeSet<u64>,
    handled: Vec<RejectionUpdate>,
    pending_cap: usize,
    next_id: u64,
    dropped: usize,
}

impl RejectionTracker {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            records: BTreeMap::new(),
            pending: BTreeSet::new(),
            handled: Vec::new(),
            pending_cap: cap.saturating_mul(2).max(16),
            next_id: 0,
            dropped: 0,
        }
    }

    fn remove(&mut self, vm: &mut Vm, id: u64) -> Option<Diagnostic> {
        let record = self.records.remove(&id)?;
        self.pending.remove(&id);
        vm.unpin_host_root(record.promise);
        record.reported
    }

    fn event(&mut self, vm: &mut Vm, promise: RawValue, handled: bool) {
        if handled {
            // A moving heap cannot use raw object addresses as persistent hash keys.
            let id = self.records.iter().find_map(|(&id, record)| {
                (vm.read_host_root(&record.promise) == Some(promise)).then_some(id)
            });
            if let Some(id) = id
                && let Some(diagnostic) = self.remove(vm, id)
            {
                self.handled.push(RejectionUpdate {
                    id,
                    handled: true,
                    diagnostic,
                });
            }
        } else if self.pending.len() < self.pending_cap
            && let Some(next) = self.next_id.checked_add(1)
        {
            let id = std::mem::replace(&mut self.next_id, next);
            self.pending.insert(id);
            self.records.insert(
                id,
                Rejection {
                    promise: vm.pin_host_root(promise, 0),
                    reported: None,
                },
            );
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn evict(&mut self, vm: &mut Vm, cap: usize) {
        let count = self.records.len().saturating_sub(cap);
        for _ in 0..count {
            let id = *self
                .records
                .first_key_value()
                .expect("rejection to evict")
                .0;
            self.remove(vm, id);
        }
        self.dropped = self.dropped.saturating_add(count);
    }

    fn pending(&self) -> bool {
        !self.handled.is_empty() || !self.pending.is_empty()
    }

    pub(crate) fn dirty(&self) -> bool {
        self.dropped != 0 || self.pending()
    }
}

pub(crate) fn install(vm: &mut Vm, tracker: Rc<RefCell<RejectionTracker>>) {
    vm.set_rejection_observer(move |vm, promise, handled| {
        tracker.borrow_mut().event(vm, promise, handled)
    });
}

pub(crate) fn drain(
    s: &mut Scope<'_, '_>,
    tracker: &RefCell<RejectionTracker>,
    policy: RejectionPolicy,
) -> Result<RejectionDrain, Diagnostic> {
    let cap = s.state.limits.max_tracked_rejections;
    let mut report = RejectionDrain::default();
    let mut new_ids = BTreeSet::new();
    let mut cancelled = BTreeSet::new();
    for _ in 0..=cap {
        let (handled, upper_id, dropped) = {
            let mut tracker = tracker.borrow_mut();
            tracker.evict(s.vm, cap);
            (
                std::mem::take(&mut tracker.handled),
                tracker.next_id,
                std::mem::take(&mut tracker.dropped),
            )
        };
        report.dropped_rejections = report.dropped_rejections.saturating_add(dropped);
        for transition in handled {
            if new_ids.remove(&transition.id) {
                cancelled.insert(transition.id);
            } else {
                report.updates.push(transition);
            }
        }
        loop {
            let next = {
                let mut tracker = tracker.borrow_mut();
                tracker
                    .pending
                    .first()
                    .copied()
                    .filter(|&id| id < upper_id)
                    .map(|id| {
                        tracker.pending.remove(&id);
                        let record = &tracker.records[&id];
                        let promise =
                            s.vm.read_host_root(&record.promise)
                                .expect("rejection root retained");
                        (
                            id,
                            s.vm.promise_rejection(promise)
                                .expect("promise is rejected"),
                        )
                    })
            };
            let Some((id, raw)) = next else {
                break;
            };
            let diag = {
                let scope = &mut s.child();
                let value = scope.local(raw);
                diagnostic(scope, PHASE, value)
            };
            if let Some(record) = tracker.borrow_mut().records.get_mut(&id) {
                record.reported = Some(diag.clone());
                new_ids.insert(id);
                report.updates.push(RejectionUpdate {
                    id,
                    handled: false,
                    diagnostic: diag,
                });
            }
        }
        let mut tracker = tracker.borrow_mut();
        if !tracker.pending() {
            report.dropped_rejections = report
                .dropped_rejections
                .saturating_add(std::mem::take(&mut tracker.dropped));
            report
                .updates
                .retain(|update| !cancelled.contains(&update.id));
            if policy == RejectionPolicy::Strict {
                if report.dropped_rejections != 0 {
                    return Err(Diagnostic::new(
                        DiagnosticKind::BudgetExceeded,
                        PHASE,
                        "rejection tracking limit exceeded",
                    ));
                }
                if let Some(update) = report.updates.iter().find(|update| !update.handled) {
                    return Err(update.diagnostic.clone());
                }
            }
            return Ok(report);
        }
    }
    Err(Diagnostic::new(
        DiagnosticKind::BudgetExceeded,
        PHASE,
        "rejection diagnostics did not quiesce",
    ))
}

pub(crate) fn diagnostic<'s>(
    s: &mut Scope<'s, '_>,
    phase: &'static str,
    value: Local<'s, Value>,
) -> Diagnostic {
    let max = s.state.limits.max_diagnostic_bytes;
    if s.vm.is_buffer_quota_error(value.raw(s)) {
        return memory::buffer_quota(phase);
    }
    let mut diag = Diagnostic::new(
        DiagnosticKind::Exception,
        phase,
        truncated("JavaScript threw a value".into(), max),
    );
    if let Ok(text) = Local::<js::String>::try_from(value) {
        diag.message = helpers::read_bounded_utf8(s, text, max);
    } else if let Ok(number) = Local::<js::Number>::try_from(value) {
        diag.message = truncated(number.value().to_string(), max);
    } else if let Ok(boolean) = Local::<js::Boolean>::try_from(value) {
        diag.message = truncated(boolean.is_true().to_string(), max);
    } else if value.is_native_error(s)
        && let Ok(object) = Local::<js::Object>::try_from(value)
    {
        if crate::code_cache::is_cache_error(s, object) {
            diag.kind = DiagnosticKind::Engine;
        }
        for key in ["message", "stack"] {
            if s.is_execution_terminating() || !watchdog::has_time(s.vm) {
                break;
            }
            let tc = &mut s.catch_scope();
            let text = helpers::get_prop(tc, object, key)
                .ok()
                .and_then(|v| Local::<js::String>::try_from(v).ok());
            if let Some(text) = text {
                let text = helpers::read_bounded_utf8(tc, text, max);
                if key == "message" {
                    diag.message = text;
                } else {
                    diag.stack = Some(text);
                }
            }
        }
    }
    diag
}

fn truncated(mut text: String, max: usize) -> String {
    text.truncate(text.floor_char_boundary(max.min(text.len())));
    text
}
