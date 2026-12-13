use std::{
    panic::{self, AssertUnwindSafe},
    rc::Rc,
};

use js_runtime::helpers::{alloc_string, set_prop, throw_range_error, throw_type_error};
use js_runtime::{Brand, JsResult, PendingException, js as engine, read_brand};

pub(crate) use engine::{Global, Local as L, Scope as S};
pub(crate) type Value<'s> = L<'s, engine::Value>;
pub(crate) type Object<'s> = L<'s, engine::Object>;
pub(crate) type Array<'s> = L<'s, engine::Array>;
pub(crate) type Function<'s> = L<'s, engine::Function>;
pub(crate) type Args<'s> = engine::FunctionCallbackArguments<'s>;
pub(crate) type Return<'s> = engine::ReturnValue<'s, engine::Value>;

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
    let receiver = engine::undefined(s).into();
    f.call(s, receiver, args).ok_or(PendingException)
}

pub(crate) fn own_enumerable_keys<'s>(s: &mut S<'s, '_>, obj: Object<'s>) -> JsResult<Array<'s>> {
    obj.own_keys(s).ok_or(PendingException)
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
    let len = array.length(s);
    if len as usize > limit {
        return Err(throw_range_error(s, message));
    }
    Ok(len)
}

pub(crate) fn as_number(value: Value<'_>) -> Option<f64> {
    L::<engine::Number>::try_from(value).ok().map(|n| n.value())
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
    let value = L::<engine::String>::try_from(value).map_err(|_| throw_type_error(s, message))?;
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
        let tc = &mut s.catch_scope();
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
        Ok(engine::undefined(s).into())
    }
}

impl<'s> ToValue<'s> for bool {
    fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
        Ok(engine::Boolean::new(s, self).into())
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
            None => Ok(engine::null(s).into()),
        }
    }
}

macro_rules! number_value {
    ($($ty:ty),+) => {$(
        impl<'s> ToValue<'s> for $ty {
            fn to_value(self, s: &mut S<'s, '_>) -> JsResult<Value<'s>> {
                Ok(engine::Number::new(s, self as f64).into())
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

macro_rules! property_keys {
    ($vis:vis $keys:ident { $($field:ident => $name:literal),+ $(,)? }) => {
        $vis struct $keys {
            $($vis $field: js_runtime::js::Global<js_runtime::js::String>,)+
        }

        impl $keys {
            $vis fn get(ctx: &mut $crate::js::S<'_, '_>) -> js_runtime::JsResult<std::rc::Rc<Self>> {
                if let Some(keys) = ctx.get_slot::<std::rc::Rc<Self>>() {
                    return Ok(std::rc::Rc::clone(keys));
                }
                let keys = std::rc::Rc::new(Self {
                    $($field: {
                        let key = js_runtime::helpers::alloc_string(ctx, $name)?;
                        js_runtime::js::Global::new(ctx, key)
                    },)+
                });
                js_runtime::set_tracked_slot(ctx, std::rc::Rc::clone(&keys))?;
                Ok(keys)
            }
        }
    };
}
pub(crate) use property_keys;

macro_rules! put_key {
    ($ctx:expr, $obj:expr, $key:expr, $value:expr) => {{
        let value = $value;
        $crate::js::set_prop_key($ctx, $obj, &$key, value)
    }};
}
pub(crate) use put_key;

pub(crate) fn set_prop_key<'s>(
    s: &mut S<'s, '_>,
    obj: Object<'s>,
    key: &Global<engine::String>,
    value: impl ToValue<'s>,
) -> JsResult<()> {
    let value = value.to_value(s)?;
    let key = L::new(s, key);
    match obj.create_data_property(s, key.into(), value) {
        Some(true) => Ok(()),
        Some(false) => Err(throw_type_error(s, "cannot define property")),
        None => Err(PendingException),
    }
}

// Evaluate the field value before borrowing the JS scope for the write.
macro_rules! put {
    ($s:expr, $obj:expr, $key:expr, $value:expr) => {{
        let value = $value;
        $crate::js::set($s, $obj, $key, value)
    }};
}
pub(crate) use put;
