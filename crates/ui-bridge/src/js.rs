use std::{
    panic::{self, AssertUnwindSafe},
    rc::Rc,
};

use js_runtime::v8_helpers::{alloc_string, set_prop, throw_range_error, throw_type_error};
use js_runtime::{Brand, JsResult, PendingException, read_brand, v8};

pub(crate) use v8::{Global, Local as L, PinScope as S};
pub(crate) type Value<'s> = L<'s, v8::Value>;
pub(crate) type Object<'s> = L<'s, v8::Object>;
pub(crate) type Array<'s> = L<'s, v8::Array>;
pub(crate) type Function<'s> = L<'s, v8::Function>;
pub(crate) type Args<'s> = v8::FunctionCallbackArguments<'s>;
pub(crate) type Return<'s> = v8::ReturnValue<'s, v8::Value>;

pub(crate) fn closure<'s>(
    s: &mut S<'s, '_>,
    run: impl for<'a, 'i> Fn(&mut S<'a, 'i>, Args<'a>) -> JsResult<()> + 'static,
) -> JsResult<Function<'s>> {
    js_runtime::new_closure(s, move |s, args, _| {
        let _ = run(s, args);
    })
}

/// Returns whether the callback panicked. Termination cannot be caught by JavaScript.
pub(crate) fn callback_boundary<'s>(s: &mut S<'s, '_>, run: impl FnOnce(&mut S<'s, '_>)) -> bool {
    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| run(s))) {
        drop_panic_payload(payload);
        s.terminate_execution();
        // V8 queues termination until a stack check. A caller can otherwise run
        // straight-line JS after this callback (or return successfully). Force a
        // JS entry with no app code and let its termination propagate outward.
        if !s.is_execution_terminating() {
            let source = v8::String::empty(s);
            if let Some(script) = v8::Script::compile(s, source, None) {
                script.run(s);
            }
        }
        true
    } else {
        false
    }
}

pub(crate) fn catch_cleanup(cleanup: impl FnOnce()) {
    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(cleanup)) {
        drop_panic_payload(payload);
    }
}

fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
    // A custom panic payload can itself panic during drop.
    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(payload);
    }
}

pub(crate) fn call<'s>(
    s: &mut S<'s, '_>,
    f: Function<'s>,
    args: &[Value<'s>],
) -> JsResult<Value<'s>> {
    let receiver = v8::undefined(s).into();
    f.call(s, receiver, args).ok_or(PendingException)
}

pub(crate) fn own_enumerable_keys<'s>(s: &mut S<'s, '_>, obj: Object<'s>) -> JsResult<Array<'s>> {
    let args = v8::GetPropertyNamesArgsBuilder::new()
        .mode(v8::KeyCollectionMode::OwnOnly)
        .property_filter(v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_SYMBOLS)
        .index_filter(v8::IndexFilter::IncludeIndices)
        .key_conversion(v8::KeyConversionMode::ConvertToString)
        .build();
    obj.get_own_property_names(s, args).ok_or(PendingException)
}

pub(crate) fn index<'s>(s: &mut S<'s, '_>, array: Array<'s>, i: u32) -> JsResult<Value<'s>> {
    array.get_index(s, i).ok_or(PendingException)
}

pub(crate) fn bounded_array_len(
    s: &mut S<'_, '_>,
    array: Array<'_>,
    limit: usize,
    message: &str,
) -> JsResult<u32> {
    let len = array.length();
    if len as usize > limit {
        return Err(throw_range_error(s, message));
    }
    Ok(len)
}

pub(crate) fn as_number(value: Value<'_>) -> Option<f64> {
    L::<v8::Number>::try_from(value).ok().map(|n| n.value())
}

pub(crate) fn as_bool(value: Value<'_>) -> Option<bool> {
    value.is_boolean().then(|| value.is_true())
}

pub(crate) fn object<'s>(
    s: &mut S<'_, '_>,
    value: Value<'s>,
    message: &str,
) -> JsResult<Object<'s>> {
    if value.is_array() || value.is_function() {
        return Err(throw_type_error(s, message));
    }
    Object::try_from(value).map_err(|_| throw_type_error(s, message))
}

pub(crate) fn string(s: &mut S<'_, '_>, value: Value<'_>, message: &str) -> JsResult<String> {
    let value = L::<v8::String>::try_from(value).map_err(|_| throw_type_error(s, message))?;
    Ok(value.to_rust_string_lossy(s))
}

pub(crate) fn bool(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<bool> {
    as_bool(value).ok_or_else(|| throw_type_error(s, "expected a boolean"))
}

pub(crate) fn optional<'s, T>(
    s: &mut S<'s, '_>,
    value: Value<'s>,
    decode: impl FnOnce(&mut S<'s, '_>, Value<'s>) -> JsResult<T>,
) -> JsResult<Option<T>> {
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        decode(s, value).map(Some)
    }
}

// Brand reads do not invoke JS. Translate the failure only where the existing API
// specifies a more specific type-error message (e.g. an accessibility relation).
pub(crate) fn brand_with_message<T: 'static>(
    s: &mut S<'_, '_>,
    value: Value<'_>,
    brand: Brand,
    message: &str,
) -> JsResult<Rc<T>> {
    {
        v8::tc_scope!(let tc, s);
        let result = read_brand(tc, value, brand);
        if tc.has_terminated() {
            return Err(PendingException);
        }
        if result.is_ok() {
            return result;
        }
    }
    Err(throw_type_error(s, message))
}

pub(crate) trait ToValue<'s> {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>>;
}

impl<'s, T> ToValue<'s> for L<'s, T>
where
    Value<'s>: From<L<'s, T>>,
{
    fn to_value(self, _: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        Ok(self.into())
    }
}

impl<'s> ToValue<'s> for () {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        Ok(v8::undefined(s).into())
    }
}

impl<'s> ToValue<'s> for bool {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        Ok(v8::Boolean::new(s, self).into())
    }
}

impl<'s> ToValue<'s> for &str {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        Ok(alloc_string(s, self)?.into())
    }
}

impl<'s> ToValue<'s> for String {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        self.as_str().to_value(s)
    }
}

impl<'s, T: ToValue<'s>> ToValue<'s> for Option<T> {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        match self {
            Some(value) => value.to_value(s),
            None => Ok(v8::null(s).into()),
        }
    }
}

macro_rules! number_value {
    ($($ty:ty),+) => {$(
        impl<'s> ToValue<'s> for $ty {
            fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
                Ok(v8::Number::new(s, self as f64).into())
            }
        }
    )+};
}
number_value!(u8, u16, u32, usize, f32, f64);

pub(crate) fn set<'s>(
    s: &mut S<'s, '_>,
    obj: Object<'s>,
    key: &str,
    value: impl ToValue<'s>,
) -> JsResult<()> {
    let value = value.to_value(s)?;
    set_prop(s, obj, key, value)
}

pub(crate) fn set_prop_key<'s>(
    s: &mut S<'s, '_>,
    obj: Object<'s>,
    key: L<'s, v8::String>,
    value: impl ToValue<'s>,
) -> JsResult<()> {
    let value = value.to_value(s)?;
    match obj.create_data_property(s, key.into(), value) {
        Some(true) => Ok(()),
        Some(false) => Err(throw_type_error(s, "cannot define property")),
        None => Err(PendingException),
    }
}

pub(crate) fn set_method_key<'s>(
    s: &mut S<'s, '_>,
    obj: Object<'s>,
    key: L<'s, v8::String>,
    method: Function<'s>,
) -> JsResult<()> {
    set_prop_key(s, obj, key, method)
}

// Evaluate the field value before borrowing the V8 scope for the write.
macro_rules! put {
    ($s:expr, $obj:expr, $key:expr, $value:expr) => {{
        let value = $value;
        $crate::js::set($s, $obj, $key, value)
    }};
}
pub(crate) use put;
