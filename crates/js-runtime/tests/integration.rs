#[path = "integration/conformance.rs"]
mod conformance;
#[path = "integration/modules.rs"]
mod modules;
#[path = "integration/runtime.rs"]
mod runtime;
#[path = "integration/web_globals.rs"]
mod web_globals;

use js_runtime::{
    JsResult,
    js::{Local, Scope, Value},
};

fn eval<'s>(s: &mut Scope<'s, '_>, text: &str) -> JsResult<Local<'s, Value>> {
    s.eval(text, "<test>")
}
