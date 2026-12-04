use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    num::NonZeroI32,
    rc::Rc,
};

use v8::{Global, Local, PinScope, Promise, PromiseRejectEvent, PromiseRejectMessage, Value};

use crate::{Diagnostic, DiagnosticKind, RejectionDrain, RejectionPolicy, RejectionUpdate};
use crate::{buffer_accounting::QuotaErrorRegistry, panic_boundary::catch_and_absorb};

struct Rejection {
    hash: NonZeroI32,
    promise: Global<Promise>,
    reason: Option<Global<Value>>,
    reported: Option<Diagnostic>,
}

struct RejectionTracker {
    records: BTreeMap<u64, Rejection>,
    identities: HashMap<NonZeroI32, Vec<u64>>,
    pending: BTreeSet<u64>,
    pending_cap: usize,
    handled: Vec<RejectionUpdate>,
    next_id: u64,
    dropped: usize,
    dirty: Rc<Cell<bool>>,
}

impl RejectionTracker {
    fn new(cap: usize, dirty: Rc<Cell<bool>>) -> Self {
        Self {
            records: BTreeMap::new(),
            identities: HashMap::new(),
            pending: BTreeSet::new(),
            pending_cap: cap.saturating_mul(2).max(16),
            handled: Vec::new(),
            next_id: 0,
            dropped: 0,
            dirty,
        }
    }

    fn remove(
        &mut self,
        s: &PinScope<'_, '_>,
        promise: Local<'_, Promise>,
    ) -> Option<(u64, Rejection)> {
        let hash = promise.get_identity_hash();
        let id = self
            .identities
            .get(&hash)?
            .iter()
            .copied()
            .find(|id| Local::new(s, &self.records[id].promise) == promise)?;
        self.remove_id(id).map(|record| (id, record))
    }

    fn remove_id(&mut self, id: u64) -> Option<Rejection> {
        let record = self.records.remove(&id)?;
        self.pending.remove(&id);
        let bucket = self
            .identities
            .get_mut(&record.hash)
            .expect("rejection identity indexed");
        bucket.retain(|&other| other != id);
        if bucket.is_empty() {
            self.identities.remove(&record.hash);
        }
        Some(record)
    }

    fn insert(
        &mut self,
        s: &PinScope<'_, '_>,
        promise: Local<'_, Promise>,
        reason: Option<Local<'_, Value>>,
    ) {
        if self.pending.len() < self.pending_cap
            && let Some(next) = self.next_id.checked_add(1)
        {
            let id = std::mem::replace(&mut self.next_id, next);
            let hash = promise.get_identity_hash();
            self.identities.entry(hash).or_default().push(id);
            self.pending.insert(id);
            self.records.insert(
                id,
                Rejection {
                    hash,
                    promise: Global::new(s, promise),
                    reason: reason.map(|v| Global::new(s, v)),
                    reported: None,
                },
            );
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn evict(&mut self, cap: usize) {
        let n = self.records.len().saturating_sub(cap);
        for _ in 0..n {
            let id = *self
                .records
                .first_key_value()
                .expect("rejection to evict")
                .0;
            self.remove_id(id);
        }
        self.dropped = self.dropped.saturating_add(n);
    }

    fn pending(&self) -> bool {
        !self.handled.is_empty() || !self.pending.is_empty()
    }

    fn update_dirty(&self) {
        self.dirty.set(self.dropped != 0 || self.pending());
    }
}

type TrackerSlot = RefCell<RejectionTracker>;

pub(crate) fn install(isolate: &mut v8::Isolate, cap: usize) -> Rc<Cell<bool>> {
    let dirty = Rc::new(Cell::new(false));
    isolate.set_slot(TrackerSlot::new(RejectionTracker::new(
        cap,
        Rc::clone(&dirty),
    )));
    dirty
}

pub(crate) fn uninstall(isolate: &mut v8::Isolate) {
    catch_and_absorb(|| drop(isolate.remove_slot::<TrackerSlot>()));
}

/// V8 may report a synchronously rejected evaluation before evaluate() returns.
/// Remove that exact identity and mark it handled before running any microtasks.
pub(crate) fn observe_evaluation(s: &mut PinScope<'_, '_>, promise: Local<'_, Promise>) {
    {
        let mut tracker = s
            .get_slot::<TrackerSlot>()
            .expect("rejection tracker installed")
            .borrow_mut();
        tracker.remove(s, promise);
        tracker.update_dirty();
    }
    promise.mark_as_handled();
}

#[allow(unsafe_code)]
pub(crate) extern "C" fn on_promise_reject(msg: PromiseRejectMessage<'_>) {
    // SAFETY: V8 invokes the callback with a live message on the current isolate.
    v8::callback_scope!(unsafe scope, &msg);
    catch_and_absorb(|| {
        v8::scope!(let s, scope);
        if let Some(slot) = s.get_slot::<TrackerSlot>() {
            let mut tracker = slot.borrow_mut();
            tracker.dirty.set(true);
            let promise = msg.get_promise();
            match msg.get_event() {
                PromiseRejectEvent::PromiseRejectWithNoHandler => {
                    tracker.insert(s, promise, msg.get_value());
                }
                PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
                    if let Some((id, record)) = tracker.remove(s, promise)
                        && let Some(diagnostic) = record.reported
                    {
                        tracker.handled.push(RejectionUpdate {
                            id,
                            handled: true,
                            diagnostic,
                        });
                    }
                }
                _ => {}
            }
            tracker.update_dirty();
        }
    });
}

const PHASE: &str = "promise rejection";

pub(crate) fn drain(
    s: &mut PinScope<'_, '_>,
    cap: usize,
    max_bytes: usize,
    policy: RejectionPolicy,
    format: bool,
) -> Result<RejectionDrain, Diagnostic> {
    let mut report = RejectionDrain::default();
    let mut new_ids = HashSet::new();
    let mut cancelled = HashSet::new();
    for _ in 0..=cap {
        let (mut handled, upper_id, dropped) = {
            let tracker = s
                .get_slot_mut::<TrackerSlot>()
                .expect("rejection tracker installed")
                .get_mut();
            // A catch installed in the same batch cancels its rejection before eviction.
            tracker.evict(cap);
            (
                std::mem::take(&mut tracker.handled),
                tracker.next_id,
                std::mem::take(&mut tracker.dropped),
            )
        };
        report.dropped_rejections = report.dropped_rejections.saturating_add(dropped);
        for transition in handled.drain(..) {
            if new_ids.remove(&transition.id) {
                cancelled.insert(transition.id);
            } else {
                report.updates.push(transition);
            }
        }
        loop {
            let next = {
                let tracker = s
                    .get_slot_mut::<TrackerSlot>()
                    .expect("rejection tracker installed")
                    .get_mut();
                let next = tracker.pending.first().copied().filter(|&id| id < upper_id);
                next.map(|id| {
                    tracker.pending.remove(&id);
                    (
                        id,
                        tracker
                            .records
                            .get_mut(&id)
                            .expect("pending rejection retained")
                            .reason
                            .take(),
                    )
                })
            };
            let Some((id, reason)) = next else {
                break;
            };
            let diagnostic = {
                v8::scope!(let s, s);
                let value = reason
                    .as_ref()
                    .map_or_else(|| v8::undefined(s).into(), |reason| Local::new(s, reason));
                if format && !s.is_execution_terminating() {
                    diagnostic(s, PHASE, value, max_bytes)
                } else {
                    quota_diagnostic(s, PHASE, value).unwrap_or_else(|| fallback(PHASE, max_bytes))
                }
            };
            if let Some(record) = s
                .get_slot_mut::<TrackerSlot>()
                .expect("rejection tracker installed")
                .get_mut()
                .records
                .get_mut(&id)
            {
                record.reported = Some(diagnostic.clone());
                new_ids.insert(id);
                report.updates.push(RejectionUpdate {
                    id,
                    handled: false,
                    diagnostic,
                });
            }
        }
        let tracker = s
            .get_slot_mut::<TrackerSlot>()
            .expect("rejection tracker installed")
            .get_mut();
        if !tracker.pending() {
            report.dropped_rejections = report
                .dropped_rejections
                .saturating_add(std::mem::take(&mut tracker.dropped));
            tracker.update_dirty();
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

fn fallback(phase: &'static str, max: usize) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::Exception,
        phase,
        truncated("JavaScript threw a value".into(), max),
    )
}

fn quota_diagnostic(
    s: &PinScope<'_, '_>,
    phase: &'static str,
    value: Local<'_, Value>,
) -> Option<Diagnostic> {
    QuotaErrorRegistry::contains(s, value).then(|| {
        Diagnostic::new(
            DiagnosticKind::Engine,
            phase,
            "out of memory: ArrayBuffer allocation limit exceeded",
        )
    })
}

pub(crate) fn caught_diagnostic<'s>(
    s: &mut PinScope<'s, '_>,
    phase: &'static str,
    value: Local<'s, Value>,
    message: Option<Local<'s, v8::Message>>,
    max: usize,
) -> Diagnostic {
    let mut diag = diagnostic(s, phase, value, max);
    let stack = diag.stack.as_deref().unwrap_or_default();
    const FRAME: &str = "    at ";
    // Parser errors can have a location in the V8 message but no JS stack frames.
    if s.is_execution_terminating() || stack.lines().any(|line| line.starts_with(FRAME)) {
        return diag;
    }
    let Some(message) = message else {
        return diag;
    };
    let Some(resource) = message
        .get_script_resource_name(s)
        .and_then(|name| Local::<v8::String>::try_from(name).ok())
    else {
        return diag;
    };
    let (Some(line), Some(column)) = (
        message.get_line_number(s),
        message.get_start_column().checked_add(1),
    ) else {
        return diag;
    };
    let separator = if stack.is_empty() || stack.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let coordinates = format!(":{line}:{column}");
    let overhead = separator.len() + FRAME.len() + coordinates.len();
    let budget = (max - stack.len()).saturating_sub(overhead);
    if resource.length() == 0 || resource.length() > budget {
        return diag;
    }
    // A partial resource name or coordinate is not a usable source-map key.
    let bytes = resource.utf8_length(s);
    if bytes > budget {
        return diag;
    }
    let resource = crate::v8_helpers::read_bounded_utf8(s, resource, bytes);
    let stack = diag.stack.get_or_insert_with(String::new);
    stack.reserve(overhead + bytes);
    stack.push_str(separator);
    stack.push_str(FRAME);
    stack.push_str(&resource);
    stack.push_str(&coordinates);
    diag
}

pub(crate) fn diagnostic<'s>(
    s: &mut PinScope<'s, '_>,
    phase: &'static str,
    value: Local<'s, Value>,
    max: usize,
) -> Diagnostic {
    if let Some(diag) = quota_diagnostic(s, phase, value) {
        return diag;
    }
    let mut diag = fallback(phase, max);
    if let Ok(text) = Local::<v8::String>::try_from(value) {
        diag.message = crate::v8_helpers::read_bounded_utf8(s, text, max);
    } else if let Ok(number) = Local::<v8::Number>::try_from(value) {
        diag.message = truncated(number.value().to_string(), max);
    } else if let Ok(boolean) = Local::<v8::Boolean>::try_from(value) {
        diag.message = truncated(boolean.is_true().to_string(), max);
    } else if value.is_native_error()
        && let Ok(object) = Local::<v8::Object>::try_from(value)
    {
        if crate::code_cache::is_cache_error(s, object) {
            diag.kind = DiagnosticKind::Engine;
        }
        for key in ["message", "stack"] {
            if s.is_execution_terminating() {
                break;
            }
            v8::tc_scope!(let tc, s);
            let text = crate::v8_helpers::get_prop(tc, object, key)
                .ok()
                .and_then(|v| Local::<v8::String>::try_from(v).ok());
            if let Some(text) = text {
                if key == "message" {
                    diag.message = crate::v8_helpers::read_bounded_utf8(tc, text, max);
                } else {
                    diag.stack = Some(crate::v8_helpers::read_bounded_utf8(tc, text, max));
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
