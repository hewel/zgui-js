//! Scope-bound helpers for native code sharing the runtime's V8 context.

use std::sync::Arc;

use v8::{
    ArrayBuffer, ArrayBufferView, Float32Array, Function, Local as L, Object, PinScope as S,
    PromiseResolver, Uint8Array, Value,
};

pub use crate::callbacks::new_closure;
pub use crate::modules::{caller_module_names, import_module};

/// V8 reported an exception, termination, or an empty handle.
#[derive(Clone, Copy, Debug)]
pub struct PendingException;
/// A result valid only inside the current V8 entry.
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
                && let Some(text) = v8::String::new(s, msg)
            {
                let error = v8::Exception::$constructor(s, text);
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

/// Allocate a JS string preserving embedded NUL characters.
pub fn alloc_string<'s>(s: &mut S<'s, '_>, text: &str) -> JsResult<L<'s, v8::String>> {
    v8::String::new(s, text).ok_or(PendingException)
}

/// Read no more than `max_bytes`, stopping on a scalar boundary.
pub fn read_bounded_utf8(s: &mut S<'_, '_>, value: L<'_, v8::String>, max_bytes: usize) -> String {
    let mut buf = vec![0; max_bytes.min(value.length().saturating_mul(3))];
    let written = value.write_utf8_v2(s, &mut buf, v8::WriteFlags::kReplaceInvalidUtf8, None);
    buf.truncate(written);
    String::from_utf8(buf).expect("V8 replaces invalid surrogates in bounded UTF-8 writes")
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
        v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_DELETE,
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

fn alloc_buffer<'s>(s: &mut S<'s, '_>, len: usize) -> JsResult<L<'s, ArrayBuffer>> {
    crate::buffer_accounting::sample_heap(s);
    ArrayBuffer::maybe_new(s, len).ok_or_else(|| crate::buffer_accounting::throw_quota_error(s))
}

/// Copy bytes into a Uint8Array charged to the runtime's backing-store allocator.
pub fn alloc_bytes<'s>(s: &mut S<'s, '_>, bytes: &[u8]) -> JsResult<L<'s, Uint8Array>> {
    let buf = alloc_buffer(s, bytes.len())?;
    if !bytes.is_empty() {
        let store = buf.get_backing_store();
        assert_eq!(store.len(), bytes.len());
        // SAFETY: `buf` was just created by `alloc_buffer(s, bytes.len())` and has not been
        // exposed to JavaScript or shared across threads. `BackingStore` derefs to `[Cell<u8>]`
        // (`#[repr(transparent)]` over `UnsafeCell<u8>`), so `store.as_ptr()` carries full slice
        // provenance over `bytes.len()` writable bytes that cannot overlap `bytes`.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                store.as_ptr().cast::<u8>().cast_mut(),
                bytes.len(),
            );
        }
    }
    Uint8Array::new(s, buf, 0, bytes.len()).ok_or(PendingException)
}

pub(crate) fn fixed_buffer(
    s: &mut S<'_, '_>,
    buf: L<'_, ArrayBuffer>,
    label: &str,
) -> JsResult<v8::SharedRef<v8::BackingStore>> {
    if buf.was_detached() {
        return Err(throw_type_error(
            s,
            &format!("{label} has a detached ArrayBuffer"),
        ));
    }
    let store = buf.get_backing_store();
    if store.is_shared() || store.is_resizable_by_user_javascript() {
        return Err(throw_type_error(
            s,
            &format!("{label} requires a fixed, non-shared ArrayBuffer"),
        ));
    }
    Ok(store)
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
    if v.has_buffer() {
        let buf = v.buffer(s).ok_or(PendingException)?;
        fixed_buffer(s, buf, label)?;
    }
    let len = v.byte_length();
    check_size(s, len, max, label)?;
    Ok(len)
}

/// Consume a bounded snapshot of the view without aliasing its backing store.
pub fn with_uint8_array<R>(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
    f: impl FnOnce(&[u8]) -> JsResult<R>,
) -> JsResult<R> {
    let len = view_len(s, v.into(), max, label)?;
    let mut stack = [0; 4096];
    let mut heap;
    let bytes = if len <= stack.len() {
        &mut stack[..len]
    } else {
        heap = vec![0; len];
        &mut heap[..]
    };
    if v.copy_contents(bytes) != len {
        return Err(throw_type_error(s, &format!("could not read {label}")));
    }
    f(bytes)
}

/// Copy the bytes of a fixed, attached view, honoring its byte offset.
pub fn read_view_bytes(
    s: &mut S<'_, '_>,
    v: L<'_, ArrayBufferView>,
    max: usize,
    label: &str,
) -> JsResult<Vec<u8>> {
    let len = view_len(s, v, max, label)?;
    let mut bytes = vec![0; len];
    if v.copy_contents(&mut bytes) != len {
        return Err(throw_type_error(s, &format!("could not read {label}")));
    }
    Ok(bytes)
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
    let len = view_len(s, v.into(), max, label)?;
    check_len(s, len)?;
    // The exact-size TrustedLen iterator builds the Arc slice without a staging Vec.
    let mut bytes: Arc<[u8]> = std::iter::repeat_n(0, len).collect();
    let dst = Arc::get_mut(&mut bytes).expect("pixel snapshot has a single owner");
    if v.copy_contents(dst) != len {
        return Err(throw_type_error(s, &format!("could not read {label}")));
    }
    Ok(bytes)
}

/// Snapshot a bounded, fixed Uint8Array into a shared vector after the caller accepts its length.
pub fn read_uint8_array_arc_vec(
    s: &mut S<'_, '_>,
    v: L<'_, Uint8Array>,
    max: usize,
    label: &str,
    check_len: impl FnOnce(&mut S<'_, '_>, usize) -> JsResult<()>,
) -> JsResult<Arc<Vec<u8>>> {
    let len = view_len(s, v.into(), max, label)?;
    check_len(s, len)?;
    let mut bytes = vec![0u8; len];
    if v.copy_contents(&mut bytes) != len {
        return Err(throw_type_error(s, &format!("could not read {label}")));
    }
    Ok(Arc::new(bytes))
}

/// Copy the bytes of a fixed, attached ArrayBuffer.
pub fn read_buffer_bytes(
    s: &mut S<'_, '_>,
    v: L<'_, ArrayBuffer>,
    max: usize,
    label: &str,
) -> JsResult<Vec<u8>> {
    let store = fixed_buffer(s, v, label)?;
    check_size(s, store.len(), max, label)?;
    Ok(store.iter().map(std::cell::Cell::get).collect())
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
    if view_len(s, v.into(), size, label)? != size {
        return Err(throw_range_error(
            s,
            &format!("{label} must have {N} elements"),
        ));
    }
    let mut scratch = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
    let bytes = v.get_contents(&mut scratch);
    let mut output = [0.0; N];
    for (dst, word) in output.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *dst = f32::from_ne_bytes(*word);
    }
    Ok(output)
}

/// Copy floats into a Float32Array charged to the runtime's backing-store allocator.
pub fn alloc_float32_array<'s>(s: &mut S<'s, '_>, values: &[f32]) -> JsResult<L<'s, Float32Array>> {
    let buf = alloc_buffer(s, size_of_val(values))?;
    for (cells, value) in buf
        .get_backing_store()
        .as_chunks::<4>()
        .0
        .iter()
        .zip(values)
    {
        for (cell, byte) in cells.iter().zip(value.to_ne_bytes()) {
            cell.set(byte);
        }
    }
    Float32Array::new(s, buf, 0, values.len()).ok_or(PendingException)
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
    let text = alloc_string(s, text)?;
    v8::json::parse(s, text).ok_or(PendingException)
}

/// Convert owned Rust JSON to a JS value using V8's JSON parser.
pub fn json_to_v8<'s>(s: &mut S<'s, '_>, value: &serde_json::Value) -> JsResult<L<'s, Value>> {
    let bytes = serde_json::to_vec(value).map_err(|err| throw_error(s, &err.to_string()))?;
    parse_json_bytes(s, &bytes)
}

/// Serialize a JS value using JSON.stringify semantics, rejecting a missing result.
pub fn v8_to_json<'s>(s: &mut S<'s, '_>, value: L<'s, Value>) -> JsResult<serde_json::Value> {
    if value.is_undefined() {
        return Err(throw_type_error(s, "value is not JSON-serializable"));
    }
    let text = v8::json::stringify(s, value).ok_or(PendingException)?;
    serde_json::from_str(&text.to_rust_string_lossy(s))
        .map_err(|err| throw_type_error(s, &format!("invalid JSON result: {err}")))
}

pub(crate) fn eval<'s>(s: &mut S<'s, '_>, text: &str) -> JsResult<L<'s, Value>> {
    let source = alloc_string(s, text)?;
    let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
    script.run(s).ok_or(PendingException)
}

pub(crate) fn string_value(s: &mut S<'_, '_>, value: L<'_, Value>) -> JsResult<String> {
    let text =
        L::<v8::String>::try_from(value).map_err(|_| throw_type_error(s, "expected a string"))?;
    Ok(text.to_rust_string_lossy(s))
}
