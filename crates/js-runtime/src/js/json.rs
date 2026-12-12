//! ECMAScript JSON intrinsics for APIs whose public contract is JSON (worker
//! payloads and control messages). Native UI and service calls pass values.
use super::{Local, Scope, String, Value};

pub fn stringify<'s>(s: &mut Scope<'s, '_>, value: Local<'_, Value>) -> Option<Local<'s, String>> {
    let result = ibex_vm::json_stringify::json_stringify(s.vm, value.raw(s));
    s.result(result).ok()?.try_into().ok()
}

pub fn parse<'s>(s: &mut Scope<'s, '_>, text: Local<'_, String>) -> Option<Local<'s, Value>> {
    let units = text.to_utf16(s);
    let result = ibex_vm::json::json_parse_utf16(s.vm, &units);
    s.result(result).ok()
}
