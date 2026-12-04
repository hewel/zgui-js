//! Bounded in-memory JSON handoff channel (`<= 64 KiB`) preserved only across normal generation transitions.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
};

use js_runtime::{JsResult, register_teardown_hook, v8, v8_helpers};

pub(crate) const MAX_HANDOFF_BYTES: usize = 64 * 1024;
const MAX_HANDOFF_DEPTH: usize = 32;

/// Validated plain-JSON snapshot passed in memory between settled generations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionHandoffSnapshot {
    pub(crate) json: String,
}

type Capture = (u64, v8::Global<v8::Function>);

pub(crate) struct SessionHandoffStore {
    incoming: RefCell<Option<String>>,
    capture: Rc<RefCell<Option<Capture>>>,
    next_id: Cell<u64>,
}

impl SessionHandoffStore {
    pub(crate) fn new(incoming: Option<SessionHandoffSnapshot>) -> Self {
        Self {
            incoming: RefCell::new(incoming.map(|snapshot| snapshot.json)),
            capture: Rc::default(),
            next_id: Cell::new(1),
        }
    }

    pub(crate) fn register_teardown(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
        let capture = Rc::downgrade(&self.capture);
        register_teardown_hook(s, move || {
            if let Some(capture) = capture.upgrade() {
                capture.borrow_mut().take();
            }
        })
    }

    pub(crate) fn reserve_capture_id(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<u64> {
        let id = self.next_id.get();
        let next = id.checked_add(1).ok_or_else(|| {
            v8_helpers::throw_range_error(s, "handoff registrations exhausted")
        })?;
        self.next_id.set(next);
        Ok(id)
    }

    pub(crate) fn register_capture(&self, id: u64, callback: v8::Global<v8::Function>) {
        *self.capture.borrow_mut() = Some((id, callback));
    }

    pub(crate) fn unregister_capture(&self, id: u64) {
        let mut capture = self.capture.borrow_mut();
        if capture.as_ref().is_some_and(|(entry_id, _)| *entry_id == id) {
            capture.take();
        }
    }

    pub(crate) fn set_incoming(&self, snapshot: Option<SessionHandoffSnapshot>) {
        *self.incoming.borrow_mut() = snapshot.map(|s| s.json);
    }

    pub(crate) fn take_incoming<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<v8::Local<'s, v8::Value>> {
        let Some(json) = self.incoming.borrow_mut().take() else {
            return Ok(v8::null(s).into());
        };
        v8_helpers::parse_json_bytes(s, json.as_bytes())
    }

    /// Consume the outgoing serializer before calling JS, which may register another one.
    pub(crate) fn capture(&self, s: &mut v8::PinScope<'_, '_>) -> Option<SessionHandoffSnapshot> {
        let (_, callback) = self.capture.borrow_mut().take()?;
        let func = v8::Local::new(s, callback);
        v8::tc_scope!(let tc, s);
        let receiver = v8::undefined(tc);
        let Some(value) = func.call(tc, receiver.into(), &[]) else {
            if tc.has_terminated() {
                let _ = tc.rethrow();
            } else {
                eprintln!("session-handoff-capture-error: serializer threw");
            }
            return None;
        };
        if value.is_null_or_undefined() {
            return None;
        }
        let Some(json) = v8::json::stringify(tc, value) else {
            if tc.has_terminated() {
                let _ = tc.rethrow();
            } else if tc.has_caught() {
                eprintln!("session-handoff-stringify-error: value could not be serialized");
            }
            return None;
        };
        if json.utf8_length(tc) > MAX_HANDOFF_BYTES {
            eprintln!("session-handoff-rejected: session handoff exceeds 64 KiB limit");
            return None;
        }
        validate_handoff_json(json.to_rust_string_lossy(tc)).map_or_else(
            |reason| {
                eprintln!("session-handoff-rejected: {reason}");
                None
            },
            Some,
        )
    }

    pub(crate) fn clear_all(&self) {
        self.capture.borrow_mut().take();
        self.incoming.borrow_mut().take();
    }
}

pub(crate) fn validate_handoff_json(json: String) -> Result<SessionHandoffSnapshot, &'static str> {
    if json.len() > MAX_HANDOFF_BYTES {
        return Err("session handoff exceeds 64 KiB limit");
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&json).map_err(|_| "session handoff must be valid JSON")?;
    if !check_json_depth(&parsed, MAX_HANDOFF_DEPTH) {
        return Err("session handoff exceeds maximum JSON depth");
    }
    let _ = parsed;
    Ok(SessionHandoffSnapshot { json })
}

fn check_json_depth(value: &serde_json::Value, remaining: usize) -> bool {
    if remaining == 0 {
        return false;
    }
    match value {
        serde_json::Value::Array(items) => items.iter().all(|v| check_json_depth(v, remaining - 1)),
        serde_json::Value::Object(map) => map.values().all(|v| check_json_depth(v, remaining - 1)),
        _ => true,
    }
}

/// Validates whether an extension set is permitted under `rollback_allowed_extensions`.
pub(crate) fn rollback_permitted(
    extension_ids: &[String],
    rollback_allowed_extensions: &[String],
) -> bool {
    let allowed: BTreeSet<&str> = rollback_allowed_extensions.iter().map(String::as_str).collect();
    extension_ids.iter().all(|id| allowed.contains(id.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_64_kib_budget_and_depth_cap() {
        assert!(validate_handoff_json(r#"{"tab":"wifi","count":3}"#.into()).is_ok());

        let exact = format!("\"{}\"", "a".repeat(MAX_HANDOFF_BYTES - 2));
        assert_eq!(exact.len(), MAX_HANDOFF_BYTES);
        assert!(validate_handoff_json(exact).is_ok());

        let oversized = format!("\"{}\"", "a".repeat(MAX_HANDOFF_BYTES - 1));
        assert_eq!(oversized.len(), MAX_HANDOFF_BYTES + 1);
        assert!(validate_handoff_json(oversized).is_err());

        let too_deep = format!("{}{}", "[".repeat(MAX_HANDOFF_DEPTH + 2), "]".repeat(MAX_HANDOFF_DEPTH + 2));
        assert!(validate_handoff_json(too_deep).is_err());
    }
}
