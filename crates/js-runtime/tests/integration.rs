#[path = "integration/modules.rs"]
mod modules;
#[path = "integration/runtime.rs"]
mod runtime;
#[path = "integration/web_globals.rs"]
mod web_globals;

use js_runtime::{
    JsResult, PendingException,
    v8::{Local, PinScope, Script, Value},
    v8_helpers::alloc_string,
};

fn eval<'s>(s: &mut PinScope<'s, '_>, text: &str) -> JsResult<Local<'s, Value>> {
    let source = alloc_string(s, text)?;
    let script = Script::compile(s, source, None).ok_or(PendingException)?;
    script.run(s).ok_or(PendingException)
}
