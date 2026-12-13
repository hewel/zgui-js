//! Scope-bound helpers for native code sharing the runtime's JavaScript context.

use std::sync::Arc;

use crate::js::{
    self, ArrayBuffer, ArrayBufferView, Float32Array, Function, Local as L, Object,
    PromiseResolver, Scope as S, Uint8Array, Uint32Array, Value,
};

pub use crate::callbacks::new_closure;
pub use crate::modules::{caller_module_names, import_module};

/// The current JS operation raised an exception or was terminated.
#[derive(Clone, Copy, Debug)]
pub struct PendingException;
/// A result valid only inside the current JavaScript entry.
pub type JsResult<T> = Result<T, PendingException>;

/// Compile and instantiate a temporary graph without changing the application namespace.
pub fn preflight_compile_module(s: &mut S<'_, '_>, canonical: &str, source: &str) -> JsResult<()> {
    crate::modules::compile_preflight_graph(s, canonical, source).map(|_| ())
}

macro_rules! throw {
    ($name:ident, $constructor:ident) => {
        #[doc = "Schedule a JavaScript exception and return its Rust sentinel."]
        pub fn $name(s: &mut S<'_, '_>, msg: &str) -> PendingException {
            if !s.is_execution_terminating()
                && let Some(text) = js::String::new(s, msg)
            {
                let error = js::Exception::$constructor(s, text);
                s.throw_exception(error);
            }
            PendingException
        }
    };
}
throw!(throw_error, error);
throw!(throw_type_error, type_error);
throw!(throw_range_error, range_error);
throw!(throw_reference_error, reference_error);
throw!(throw_syntax_error, syntax_error);

pub(crate) fn throw_buffer_quota_error(s: &mut S<'_, '_>) -> PendingException {
    if s.is_execution_terminating() {
        return PendingException;
    }
    let error = s.vm.make_buffer_quota_error();
    s.error(error)
}

/// Allocate a JS string preserving embedded NUL characters.
pub fn alloc_string<'s>(s: &mut S<'s, '_>, text: &str) -> JsResult<L<'s, js::String>> {
    js::String::new(s, text).ok_or(PendingException)
}

/// Read no more than `max_bytes`, stopping on a scalar boundary.
pub fn read_bounded_utf8(s: &mut S<'_, '_>, value: L<'_, js::String>, max_bytes: usize) -> String {
    let (bytes, two_byte, units) = value.parts(s);
    let mut output = String::with_capacity(max_bytes.min((units as usize).saturating_mul(3)));
    if two_byte {
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes);
        append_bounded(
            &mut output,
            max_bytes,
            char::decode_utf16(units).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
    } else {
        // One-byte JS strings are Latin-1, so at most max_bytes input units can contribute.
        let prefix = &bytes[..bytes.len().min(max_bytes)];
        if prefix.is_ascii() {
            output.push_str(std::str::from_utf8(prefix).expect("ASCII is valid UTF-8"));
        } else {
            append_bounded(
                &mut output,
                max_bytes,
                prefix.iter().copied().map(char::from),
            );
        }
    }
    output
}

fn append_bounded(output: &mut String, limit: usize, scalars: impl Iterator<Item = char>) {
    for scalar in scalars {
        if scalar.len_utf8() > limit - output.len() {
            break;
        }
        output.push(scalar);
    }
}

/// Read a property using normal JavaScript lookup semantics.
pub fn get_prop<'s>(s: &mut S<'s, '_>, obj: L<'s, Object>, key: &str) -> JsResult<L<'s, Value>> {
    let key = alloc_string(s, key)?;
    obj.get(s, key.into()).ok_or(PendingException)
}

/// Create an own data property, without invoking inherited setters.
pub fn set_prop<'s>(
    s: &mut S<'s, '_>,
    obj: L<'s, Object>,
    key: &str,
    value: L<'s, Value>,
) -> JsResult<()> {
    let key = alloc_string(s, key)?;
    let result = obj.create_data_property(s, key.into(), value);
    property_result(s, result)
}

/// Install a function as an own data property.
pub fn set_method<'s>(
    s: &mut S<'s, '_>,
    obj: L<'s, Object>,
    key: &str,
    f: L<'s, Function>,
) -> JsResult<()> {
    set_prop(s, obj, key, f.into())
}

/// Install an enumerable, nonwritable, nonconfigurable own property.
pub fn set_readonly_prop<'s>(
    s: &mut S<'s, '_>,
    obj: L<'s, Object>,
    key: &str,
    value: L<'s, Value>,
) -> JsResult<()> {
    let key = alloc_string(s, key)?;
    let result = obj.define_own_property(
        s,
        key.into(),
        value,
        js::PropertyAttribute::READ_ONLY | js::PropertyAttribute::DONT_DELETE,
    );
    property_result(s, result)
}

fn property_result(s: &mut S<'_, '_>, result: Option<bool>) -> JsResult<()> {
    match result {
        Some(true) => Ok(()),
        Some(false) => Err(throw_type_error(s, "cannot define property")),
        None => Err(PendingException),
    }
}

pub(crate) fn push_array(
    s: &mut S<'_, '_>,
    array: L<'_, js::Array>,
    value: L<'_, Value>,
) -> JsResult<()> {
    let ptr = array
        .raw(s)
        .as_ptr()
        .expect("array handle contains a heap pointer");
    let value = value.raw(s);
    ibex_vm::object::array_push(s.vm, ptr, value)
        .map(|_| ())
        .map_err(|_| s.oom())
}

/// Copy bytes into a Uint8Array charged to the runtime's memory budget.
pub fn alloc_bytes<'s>(s: &mut S<'s, '_>, bytes: &[u8]) -> JsResult<L<'s, Uint8Array>> {
    let buffer = ArrayBuffer::from_bytes(s, bytes)?;
    Uint8Array::new(s, buffer, 0, bytes.len()).ok_or(PendingException)
}

pub(crate) fn fixed_buffer(
    s: &mut S<'_, '_>,
    buf: L<'_, ArrayBuffer>,
    label: &str,
) -> JsResult<()> {
    if buf.was_detached(s) {
        return Err(throw_type_error(
            s,
            &format!("{label} has a detached ArrayBuffer"),
        ));
    }
    if buf.is_shared(s) || buf.is_resizable(s) {
        return Err(throw_type_error(
            s,
            &format!("{label} requires a fixed, non-shared ArrayBuffer"),
        ));
    }
    Ok(())
}

fn check_size(s: &mut S<'_, '_>, len: usize, max: usize, label: &str) -> JsResult<()> {
    if len > max {
        return Err(throw_range_error(
            s,
            &format!("{label} exceeds {max} bytes"),
        ));
    }
    Ok(())
}

fn view_len(
    s: &mut S<'_, '_>,
    v: L<'_, ArrayBufferView>,
    max: usize,
    label: &str,
) -> JsResult<usize> {
    let buffer = v.buffer(s).ok_or(PendingException)?;
    fixed_buffer(s, buffer, label)?;
    let len = v.byte_length(s);
    check_size(s, len, max, label)?;
    Ok(len)
}

fn missing_view(s: &mut S<'_, '_>, label: &str) -> PendingException {
    throw_type_error(s, &format!("could not read {label}"))
}

/// Borrow the bounded, non-shared bytes for the duration of a native operation.
/// The exclusive scope borrow prevents JS reentry while the slice is live.
pub fn with_uint8_array<R>(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
    f: impl FnOnce(&[u8]) -> JsResult<R>,
) -> JsResult<R> {
    let view = v.into();
    let len = view_len(s, view, max, label)?;
    let Some(bytes) = view.bytes(s).filter(|bytes| bytes.len() == len) else {
        return Err(missing_view(s, label));
    };
    f(bytes)
}

/// Native-endian words borrowed from a fixed view. Byte arrays require no alignment.
#[derive(Debug)]
pub enum NumericWords<'a> {
    Int32(&'a [[u8; 4]]),
    Uint32(&'a [[u8; 4]]),
    Float64(&'a [[u8; 8]]),
}

fn numeric_buffer<'s>(
    s: &mut S<'s, '_>,
    view: L<'_, ArrayBufferView>,
    len: usize,
) -> JsResult<L<'s, ArrayBuffer>> {
    let buffer = view
        .buffer(s)
        .ok_or_else(|| throw_range_error(s, "missing numeric buffer"))?;
    if buffer.was_detached(s)
        || buffer.is_shared(s)
        || buffer.is_resizable(s)
        || view.byte_length(s) < len
    {
        return Err(throw_range_error(
            s,
            "expected a sufficiently large fixed, attached, non-shared view",
        ));
    }
    Ok(buffer)
}

/// Transform a checked input prefix, then fill a fresh or reused Uint32Array prefix.
/// The VM cannot be reentered during either borrow. Only owned state crosses phases.
///
/// # Errors
/// Raises RangeError for invalid, overlapping or inaccessible views or allocation failure.
pub fn map_numeric_indices<'s, T>(
    s: &mut S<'s, '_>,
    keys: L<'s, Value>,
    out: L<'s, Value>,
    count: usize,
    prepare: impl FnOnce(NumericWords<'_>) -> Result<T, &'static str>,
    write: impl FnOnce(T, &mut [[u8; 4]]) -> Result<(), &'static str>,
) -> JsResult<L<'s, Uint32Array>> {
    use ibex_heap::TypedArrayKind::{Float64, Int32, Uint32};

    let keys = L::<ArrayBufferView>::try_from(keys)
        .map_err(|_| throw_range_error(s, "expected numeric keys"))?;
    let kind = keys.element_kind(s);
    let width = match kind {
        Some(Int32 | Uint32) => 4,
        Some(Float64) => 8,
        _ => {
            return Err(throw_range_error(
                s,
                "expected Int32Array, Uint32Array or Float64Array",
            ));
        }
    };
    let input_len = count
        .checked_mul(width)
        .ok_or_else(|| throw_range_error(s, "numeric length overflow"))?;
    let input = numeric_buffer(s, keys, input_len)?;
    let len = count * 4;
    let result = if out.is_undefined() {
        let buffer = ArrayBuffer::new(s, len)?;
        Uint32Array::new(s, buffer, 0, count).ok_or_else(|| throw_buffer_quota_error(s))?
    } else {
        let view = L::<Uint32Array>::try_from(out)
            .map_err(|_| throw_range_error(s, "expected Uint32Array output"))?;
        let buffer = numeric_buffer(s, view.into(), len)?;
        let offset = view.byte_offset(s);
        let start = keys.byte_offset(s);
        if buffer.is_immutable(s)
            || (input.strict_equals(s, buffer.into())
                && offset < start + input_len
                && start < offset + len)
        {
            return Err(throw_range_error(
                s,
                "output must be writable and disjoint from keys",
            ));
        }
        if view.byte_length(s) == len {
            view
        } else {
            Uint32Array::new(s, buffer, offset, count).ok_or_else(|| throw_buffer_quota_error(s))?
        }
    };
    let Some(bytes) = keys.bytes(s).and_then(|bytes| bytes.get(..input_len)) else {
        return Err(throw_range_error(s, "inaccessible numeric keys"));
    };
    let words = match kind {
        Some(Int32) => NumericWords::Int32(bytes.as_chunks().0),
        Some(Uint32) => NumericWords::Uint32(bytes.as_chunks().0),
        _ => NumericWords::Float64(bytes.as_chunks().0),
    };
    let state = prepare(words).map_err(|message| throw_range_error(s, message))?;
    let buffer = result.buffer(s).ok_or(PendingException)?;
    buffer
        .with_buffer_bytes_mut(s, result.byte_offset(s), len, |bytes| {
            write(state, bytes.as_chunks_mut().0)
        })
        .ok_or_else(|| throw_range_error(s, "inaccessible numeric output"))?
        .map_err(|message| throw_range_error(s, message))?;
    Ok(result)
}

/// Copy the bytes of a fixed, attached view, honoring its byte offset.
pub fn read_view_bytes(
    s: &mut S<'_, '_>,
    v: L<'_, ArrayBufferView>,
    max: usize,
    label: &str,
) -> JsResult<Vec<u8>> {
    view_len(s, v, max, label)?;
    let Some(bytes) = v.bytes(s) else {
        return Err(missing_view(s, label));
    };
    Ok(bytes.to_vec())
}

/// Copy the bytes of a fixed, attached Uint8Array.
pub fn read_uint8_array(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
) -> JsResult<Vec<u8>> {
    read_view_bytes(s, v.into(), max, label)
}

/// Snapshot a bounded, fixed Uint8Array directly into its shared allocation.
/// The caller can reject the validated length before any allocation or copy.
pub fn read_uint8_array_arc(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
    check_len: impl FnOnce(&mut S<'_, '_>, usize) -> JsResult<()>,
) -> JsResult<Arc<[u8]>> {
    let view = v.into();
    let len = view_len(s, view, max, label)?;
    check_len(s, len)?;
    let Some(bytes) = view.bytes(s).filter(|bytes| bytes.len() == len) else {
        return Err(missing_view(s, label));
    };
    Ok(Arc::from(bytes))
}

/// Snapshot a bounded, fixed Uint8Array into a shared vector after the caller accepts its length.
pub fn read_uint8_array_arc_vec(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
    check_len: impl FnOnce(&mut S<'_, '_>, usize) -> JsResult<()>,
) -> JsResult<Arc<Vec<u8>>> {
    let view = v.into();
    let len = view_len(s, view, max, label)?;
    check_len(s, len)?;
    let Some(bytes) = view.bytes(s).filter(|bytes| bytes.len() == len) else {
        return Err(missing_view(s, label));
    };
    Ok(Arc::new(bytes.to_vec()))
}

/// Copy the bytes of a fixed, attached ArrayBuffer.
pub fn read_buffer_bytes(
    s: &mut S<'_, '_>,
    v: L<'_, ArrayBuffer>,
    max: usize,
    label: &str,
) -> JsResult<Vec<u8>> {
    fixed_buffer(s, v, label)?;
    check_size(s, v.byte_length(s), max, label)?;
    let Some(bytes) = v.bytes(s) else {
        return Err(missing_view(s, label));
    };
    Ok(bytes.to_vec())
}

/// Read an exact-size Float32Array without allocating a temporary vector.
pub fn read_float32_array<const N: usize>(
    s: &mut S<'_, '_>,
    v: L<'_, Float32Array>,
    label: &str,
) -> JsResult<[f32; N]> {
    let size = N
        .checked_mul(size_of::<f32>())
        .ok_or_else(|| throw_range_error(s, "Float32Array size overflow"))?;
    let view = v.into();
    if view_len(s, view, size, label)? != size {
        return Err(throw_range_error(
            s,
            &format!("{label} must have {N} elements"),
        ));
    }
    let Some(bytes) = view.bytes(s) else {
        return Err(missing_view(s, label));
    };
    Ok(std::array::from_fn(|i| {
        f32::from_ne_bytes(bytes.as_chunks::<4>().0[i])
    }))
}

/// Copy floats into a Float32Array charged to the runtime's memory budget.
pub fn alloc_float32_array<'s>(s: &mut S<'s, '_>, values: &[f32]) -> JsResult<L<'s, Float32Array>> {
    let buffer = alloc_words(s, values, f32::to_ne_bytes)?;
    Float32Array::new(s, buffer, 0, values.len()).ok_or(PendingException)
}

/// Copy unsigned words into a Uint32Array charged to the runtime's memory budget.
pub fn alloc_uint32_array<'s>(s: &mut S<'s, '_>, values: &[u32]) -> JsResult<L<'s, Uint32Array>> {
    let buffer = alloc_words(s, values, u32::to_ne_bytes)?;
    Uint32Array::new(s, buffer, 0, values.len()).ok_or(PendingException)
}

fn alloc_words<'s, T: Copy>(
    s: &mut S<'s, '_>,
    words: &[T],
    encode: impl Fn(T) -> [u8; 4],
) -> JsResult<L<'s, ArrayBuffer>> {
    let len = words
        .len()
        .checked_mul(4)
        .ok_or_else(|| throw_buffer_quota_error(s))?;
    let buffer = ArrayBuffer::new(s, len)?;
    buffer
        .with_buffer_bytes_mut(s, 0, len, |bytes| {
            for (dst, &word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                *dst = encode(word);
            }
        })
        .ok_or(PendingException)?;
    Ok(buffer)
}

/// Allocate a resolver and its promise in the current context.
pub fn new_resolver<'s>(s: &mut S<'s, '_>) -> JsResult<L<'s, PromiseResolver>> {
    PromiseResolver::new(s).ok_or(PendingException)
}

/// Resolve a promise in the current context.
pub fn resolve<'s>(s: &mut S<'s, '_>, r: L<'s, PromiseResolver>, v: L<'s, Value>) -> JsResult<()> {
    r.resolve(s, v)
        .filter(|ok| *ok)
        .map(|_| ())
        .ok_or(PendingException)
}

/// Reject a promise in the current context.
pub fn reject<'s>(s: &mut S<'s, '_>, r: L<'s, PromiseResolver>, v: L<'s, Value>) -> JsResult<()> {
    r.reject(s, v)
        .filter(|ok| *ok)
        .map(|_| ())
        .ok_or(PendingException)
}

/// Parse a UTF-8 JSON document; reject raw NULs and invalid UTF-8.
pub fn parse_json_bytes<'s>(s: &mut S<'s, '_>, bytes: &[u8]) -> JsResult<L<'s, Value>> {
    let text = std::str::from_utf8(bytes)
        .ok()
        .filter(|_| !bytes.contains(&0))
        .ok_or_else(|| throw_syntax_error(s, "expected UTF-8 JSON without NUL bytes"))?;
    let result = ibex_vm::json::json_parse(s.vm, text);
    s.result(result)
}

/// Convert a Rust JSON value directly to native JS primitives, arrays, and own data properties.
pub fn json_to_js<'s>(s: &mut S<'s, '_>, value: &serde_json::Value) -> JsResult<L<'s, Value>> {
    use serde_json::Value as Json;

    match value {
        Json::Null => Ok(js::null(s).into()),
        Json::Bool(b) => Ok(js::Boolean::new(s, *b).into()),
        Json::Number(number) => {
            let number = number
                .as_f64()
                .or_else(|| number.to_string().parse().ok())
                .ok_or_else(|| throw_range_error(s, "invalid JSON number"))?;
            Ok(js::Number::new(s, number).into())
        }
        Json::String(text) => Ok(alloc_string(s, text)?.into()),
        Json::Array(items) => {
            let ptr = ibex_vm::object::alloc_array(
                s.vm,
                items.len().min(4096),
                ibex_heap::ElementsKind::PackedValues,
            )
            .map_err(|_| s.oom())?;
            let array = s.bind(ibex_value::Value::from_object(ptr));
            for item in items {
                let item_scope = &mut s.child();
                let item = json_to_js(item_scope, item)?;
                push_array(item_scope, array, item)?;
            }
            Ok(array.into())
        }
        Json::Object(fields) => {
            let object = Object::new(s)?;
            for (key, value) in fields {
                let item_scope = &mut s.child();
                let value = json_to_js(item_scope, value)?;
                set_prop(item_scope, object, key, value)?;
            }
            Ok(object.into())
        }
    }
}

/// Serialize a JS value using JSON.stringify semantics, rejecting a missing result.
pub fn js_to_json(s: &mut S<'_, '_>, value: L<'_, Value>) -> JsResult<serde_json::Value> {
    if value.is_undefined() {
        return Err(throw_type_error(s, "value is not JSON-serializable"));
    }
    let text = js::json::stringify(s, value).ok_or(PendingException)?;
    serde_json::from_str(&text.to_rust_string_lossy(s))
        .map_err(|err| throw_type_error(s, &format!("invalid JSON result: {err}")))
}

pub(crate) fn string_value(s: &mut S<'_, '_>, value: L<'_, Value>) -> JsResult<String> {
    let text =
        L::<js::String>::try_from(value).map_err(|_| throw_type_error(s, "expected a string"))?;
    Ok(text.to_rust_string_lossy(s))
}

#[cfg(test)]
mod tests {
    use super::{json_to_js, set_prop};
    use crate::{JsRuntime, RuntimeLimits};

    #[test]
    fn json_conversion_preserves_own_data_without_prototype_side_effects() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime.with_context(|s| {
            s.eval(
                "Object.defineProperty(Object.prototype, 'payload', { set() { throw Error('setter'); } })",
                "<test>",
            )?;
            let value = json_to_js(s, &serde_json::json!({
                "__proto__": {"payload": [null, true, 3.5, "\0"]},
            }))?;
            let global = s.global();
            set_prop(s, global, "nativeJson", value)
        }).unwrap();
        assert_eq!(
            runtime
                .evaluate_script(
                    "String(Object.getPrototypeOf(nativeJson) === Object.prototype) + '|' +
                 nativeJson.__proto__.payload.map(v => v === '\\0' ? 'nul' : String(v)).join(',')",
                )
                .unwrap(),
            "true|null,true,3.5,nul"
        );
    }
}
