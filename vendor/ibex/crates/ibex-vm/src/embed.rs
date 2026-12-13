//! Checked, non-coercing access to live VM values. As with other VM APIs, reload
//! values from this VM's roots after any operation that can move the heap.

use crate::{Vm, builtin_ids::BuiltinId, dataview, proxy, string, typed_array};
use ibex_heap::{
    ArrayBufferCell, CellHeader, CellKind, FLAG_AB_SHARED, PromiseCell, TypedArrayCell,
    TypedArrayKind, cell::FLAG_ARRAY_HAS_INDEX_PROPS,
};
use ibex_value::{HeapPtr32, Value};
use std::ops::Range;

fn header(vm: &Vm, ptr: HeapPtr32) -> Option<CellHeader> {
    if ptr.is_null()
        || !ptr.is_aligned()
        || vm.heap.is_corrupt()
        || (ptr.raw() as usize).checked_add(size_of::<CellHeader>())? > vm.heap.cage_len()
    {
        return None;
    }
    // SAFETY: all live cells start with an aligned header. No GC during the borrow.
    let hdr = unsafe { *vm.heap.ptr_to_raw(ptr).cast::<CellHeader>() };
    (!hdr.is_forwarded()).then_some(hdr)
}

fn object_header(vm: &Vm, v: Value) -> Option<CellHeader> {
    header(vm, v.as_ptr().filter(|_| v.is_object())?)
}

/// Intrinsic classification without invoking guest getters or proxy traps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Primitive,
    Plain,
    Array,
    Callable,
    Proxy,
    CallableProxy,
    Promise,
    Buffer,
    SharedBuffer,
    View,
    Typed(TypedArrayKind),
    Exotic,
}

/// Classify a value without retaining a heap pointer.
pub fn value_kind(vm: &Vm, v: Value) -> ValueKind {
    use ValueKind as K;
    if !v.is_object() {
        return K::Primitive;
    }
    let Some(hdr) = object_header(vm, v) else {
        return K::Exotic;
    };
    match hdr.kind() {
        Some(CellKind::Object) if dataview::is_dataview(vm, v) => K::View,
        Some(CellKind::Object) => K::Plain,
        Some(CellKind::Array) => K::Array,
        Some(CellKind::Closure | CellKind::NativeFn) => K::Callable,
        Some(CellKind::Proxy) if proxy::is_callable(vm, v) => K::CallableProxy,
        Some(CellKind::Proxy) => K::Proxy,
        Some(CellKind::Promise) => K::Promise,
        Some(CellKind::ArrayBuffer) if hdr.flags() & FLAG_AB_SHARED != 0 => K::SharedBuffer,
        Some(CellKind::ArrayBuffer) => K::Buffer,
        Some(CellKind::TypedArray) => {
            typed_array::typed_array_kind_from_u16(hdr.aux()).map_or(K::Exotic, K::Typed)
        }
        _ => K::Exotic,
    }
}

/// Shape used for ordinary own-slot lookup, including DataView objects.
pub fn object_shape(vm: &Vm, v: Value) -> Option<u32> {
    let hdr = object_header(vm, v)?;
    (hdr.kind() == Some(CellKind::Object)).then_some(hdr.extra)
}

/// Whether an array element lookup can skip indexed property descriptors.
pub fn array_has_simple_indices(vm: &Vm, v: Value) -> bool {
    object_header(vm, v).is_some_and(|h| {
        h.kind() == Some(CellKind::Array) && h.flags() & FLAG_ARRAY_HAS_INDEX_PROPS == 0
    })
}

fn string_ptr(vm: &Vm, v: Value) -> Option<HeapPtr32> {
    let ptr = v.as_ptr().filter(|_| v.is_string())?;
    matches!(
        header(vm, ptr)?.kind()?,
        CellKind::StringInline | CellKind::StringExternal | CellKind::StringSlice
    )
    .then_some(ptr)
}

/// JavaScript ToBoolean, including empty strings and zero BigInts.
pub fn value_to_bool(vm: &Vm, v: Value) -> bool {
    if v.is_string() && string_ptr(vm, v).is_none()
        || v.is_bigint() && v.as_ptr().and_then(|p| header(vm, p)?.kind()) != Some(CellKind::BigInt)
    {
        return false;
    }
    // SAFETY: both pointer tags dereferenced by ToBoolean were checked above.
    unsafe { string::value_to_bool(vm.heap.cage_base(), v) }
}

/// Borrow the payload, whether it is UTF-16LE rather than Latin-1, and its code-unit count.
pub fn string_parts(vm: &Vm, v: Value) -> Option<(&[u8], bool, u32)> {
    let ptr = string_ptr(vm, v)?;
    // SAFETY: checked string kind; the VM borrow prevents relocation.
    let (bytes, wide, units, _) = unsafe { string::string_parts(&vm.heap, ptr) };
    Some((bytes, wide, units))
}

/// Append lossy UTF-8, leaving the destination unchanged for non-strings.
pub fn push_string_utf8(vm: &Vm, v: Value, out: &mut String) -> bool {
    let Some(ptr) = string_ptr(vm, v) else {
        return false;
    };
    // SAFETY: checked string kind; only the host output can grow.
    unsafe { string::push_heap_string(out, &vm.heap, ptr) };
    true
}

/// Copy code units without replacing lone surrogates.
pub fn string_to_utf16(vm: &Vm, v: Value) -> Option<Vec<u16>> {
    let ptr = string_ptr(vm, v)?;
    // SAFETY: the checked string stays live throughout the immutable borrow.
    Some(unsafe { string::heap_string_to_utf16_units(&vm.heap, ptr) })
}

/// Intern a string in the guest property-key namespace.
pub fn intern_string_atom(vm: &mut Vm, v: Value) -> Option<u32> {
    let ptr = string_ptr(vm, v)?;
    // SAFETY: the checked string cannot move while only the atom table is mutated.
    Some(unsafe { vm.roots.atoms.intern_heap_string(&vm.heap, ptr) })
}

/// Return the intrinsic promise state (one of the `promise::PROMISE_*` constants).
pub fn promise_state(vm: &Vm, v: Value) -> Option<u16> {
    let hdr = object_header(vm, v)?;
    (hdr.kind() == Some(CellKind::Promise)).then_some(hdr.aux())
}

/// Return the intrinsic result without reading `.then`.
pub fn promise_result(vm: &Vm, v: Value) -> Option<Value> {
    promise_state(vm, v)?;
    // SAFETY: the checked promise cannot move before the result is copied.
    let result = unsafe { (*vm.heap.ptr_to_raw(v.as_ptr()?).cast::<PromiseCell>()).result };
    Some(vm.unpack_small_value(result))
}

/// Reserve room for a backing allocation and one typed view before allocating host bytes.
pub fn admit_buffer_with_view(vm: &mut Vm, len: usize) -> Result<(), Value> {
    vm.admit_buffer_allocation(
        len,
        size_of::<ArrayBufferCell>() + size_of::<TypedArrayCell>(),
    )
}

fn buffer(vm: &Vm, v: Value) -> Option<&ArrayBufferCell> {
    if object_header(vm, v)?.kind()? != CellKind::ArrayBuffer {
        return None;
    }
    // SAFETY: checked cell kind; the reference borrows the VM.
    Some(unsafe { &*vm.heap.ptr_to_raw(v.as_ptr()?).cast::<ArrayBufferCell>() })
}

/// Current extent of an attached local or shared buffer; detached is distinct from empty.
pub fn array_buffer_byte_len(vm: &Vm, v: Value) -> Option<usize> {
    let ab = buffer(vm, v)?;
    vm.heap
        .ept
        .is_buffer_attached(ab.ept_handle)
        .then(|| typed_array::array_buffer_current_byte_len(vm, ab))
}

/// Whether a buffer supports resizing or shared growth.
pub fn is_resizable_buffer(vm: &Vm, v: Value) -> bool {
    buffer(vm, v).is_some_and(typed_array::is_array_buffer_resizable)
}

/// Whether an attached buffer has immutable storage.
pub fn is_immutable_buffer(vm: &Vm, v: Value) -> bool {
    buffer(vm, v).is_some_and(|ab| vm.heap.ept.is_readonly_buffer(ab.ept_handle))
}

/// Borrow attached local or immutable storage. Shared storage is never a Rust slice.
pub fn array_buffer_bytes(vm: &Vm, v: Value) -> Option<&[u8]> {
    let ab = buffer(vm, v)?;
    let (ptr, capacity) = vm.heap.ept.resolve_buffer_ro(ab.ept_handle)?;
    let len = ab.header.extra as usize;
    if len > capacity {
        return None;
    }
    // SAFETY: EPT validated a live non-shared allocation; borrowing the VM prevents detachment.
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Borrow an in-bounds writable local range exclusively for the callback.
pub fn with_array_buffer_bytes_mut<R>(
    vm: &mut Vm,
    v: Value,
    offset: usize,
    len: usize,
    f: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    let ab = buffer(vm, v)?;
    let (ptr, capacity) = vm.heap.ept.resolve_buffer_rw(ab.ept_handle)?;
    if offset.checked_add(len)? > capacity.min(ab.header.extra as usize) {
        return None;
    }
    // SAFETY: EPT excludes shared and immutable memory. Exclusive VM access keeps
    // the checked range live and unaliased, and the slice cannot escape the callback.
    Some(f(unsafe {
        std::slice::from_raw_parts_mut(ptr.add(offset), len)
    }))
}

fn typed_view(vm: &Vm, v: Value) -> Option<&TypedArrayCell> {
    if object_header(vm, v)?.kind()? != CellKind::TypedArray {
        return None;
    }
    // SAFETY: checked cell kind; the reference borrows the VM.
    let ta = unsafe { &*vm.heap.ptr_to_raw(v.as_ptr()?).cast::<TypedArrayCell>() };
    buffer(vm, Value::from_object(ta.buffer))?;
    Some(ta)
}

/// Original backing buffer, even when detached or out of bounds.
pub fn view_buffer(vm: &mut Vm, v: Value) -> Option<Value> {
    if let Some(ta) = typed_view(vm, v) {
        return Some(Value::from_object(ta.buffer));
    }
    if object_header(vm, v)?.kind()? != CellKind::Object || !dataview::is_dataview(vm, v) {
        return None;
    }
    dataview::dispatch_dataview(vm, BuiltinId::DataViewGetBuffer, v, &[]).ok()
}

/// Backing buffer and accessible byte range of an attached, in-bounds view.
pub fn buffer_view_range(vm: &Vm, v: Value) -> Option<(Value, Range<usize>)> {
    let (ptr, start, len) = if let Some(ta) = typed_view(vm, v) {
        if typed_array::is_typed_array_detached(vm, ta) {
            return None;
        }
        (
            ta.buffer,
            ta.byte_offset as usize,
            typed_array::typed_array_effective_byte_len(vm, ta),
        )
    } else {
        if object_header(vm, v)?.kind()? != CellKind::Object {
            return None;
        }
        dataview::try_dataview_parts(vm, v)?
    };
    let ab = Value::from_object(ptr);
    let end = start.checked_add(len)?;
    (end <= array_buffer_byte_len(vm, ab)?).then_some((ab, start..end))
}

/// Copy at most `dst.len()` bytes from a view, reading shared memory atomically.
pub fn copy_buffer_bytes(vm: &Vm, view: Value, dst: &mut [u8]) -> usize {
    let Some((ab, range)) = buffer_view_range(vm, view) else {
        return 0;
    };
    let len = range.len().min(dst.len());
    if len == 0 {
        return 0;
    }
    if let Some(bytes) = array_buffer_bytes(vm, ab) {
        dst[..len].copy_from_slice(&bytes[range.start..range.start + len]);
        return len;
    }
    #[cfg(feature = "shared-memory")]
    if let Some((ptr, _)) = buffer(vm, ab)
        .and_then(|ab| vm.heap.ept.resolve_buffer_shared(ab.ept_handle))
        .filter(|(_, capacity)| range.end <= *capacity)
    {
        // SAFETY: both extents were checked; only atomic reads touch the shared source.
        unsafe {
            ibex_heap::shared_mem::raw_copy_from_shared(ptr.add(range.start), dst.as_mut_ptr(), len)
        };
        return len;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_tags_and_cell_kinds_are_rejected() {
        let mut vm = Vm::new(crate::VmConfig::default()).unwrap();
        let ptr = vm.roots.intrinsics.object_proto;
        let mut out = String::from("prefix");
        for v in [
            Value::NULL,
            Value::from_object(ptr),
            Value::from_string(ptr),
        ] {
            assert!(string_parts(&vm, v).is_none());
            assert!(!push_string_utf8(&vm, v, &mut out));
            assert!(string_to_utf16(&vm, v).is_none());
            assert!(intern_string_atom(&mut vm, v).is_none());
            assert!(promise_result(&vm, v).is_none());
            assert!(array_buffer_bytes(&vm, v).is_none());
            assert!(buffer_view_range(&vm, v).is_none());
            assert!(view_buffer(&mut vm, v).is_none());
            assert!(with_array_buffer_bytes_mut(&mut vm, v, 0, 0, |_| panic!()).is_none());
        }
        assert_eq!(out, "prefix");
        assert!(!value_to_bool(&vm, Value::from_bigint(ptr)));
        assert!(!value_to_bool(&vm, Value::from_string(ptr)));
    }

    #[test]
    fn local_ranges_and_detachment() {
        let mut vm = Vm::new(crate::VmConfig::default()).unwrap();
        let ta = typed_array::alloc_typed_array(&mut vm, TypedArrayKind::Uint8, 4).unwrap();
        let view = Value::from_object(ta);
        let ab = view_buffer(&mut vm, view).unwrap();
        with_array_buffer_bytes_mut(&mut vm, ab, 2, 2, |b| b.fill(7)).unwrap();
        assert_eq!(array_buffer_bytes(&vm, ab).unwrap(), &[0, 0, 7, 7]);
        for offset in [3, usize::MAX] {
            assert!(with_array_buffer_bytes_mut(&mut vm, ab, offset, 2, |_| panic!()).is_none());
        }
        vm.detach_array_buffer(ab).unwrap();
        assert_eq!(view_buffer(&mut vm, view), Some(ab));
        assert!(buffer_view_range(&vm, view).is_none());
        assert!(array_buffer_byte_len(&vm, ab).is_none());
        assert!(array_buffer_bytes(&vm, ab).is_none());
        assert!(with_array_buffer_bytes_mut(&mut vm, ab, 0, 0, |_| panic!()).is_none());
        assert_eq!(copy_buffer_bytes(&vm, view, &mut [0; 4]), 0);
    }

    #[cfg(feature = "shared-memory")]
    #[test]
    fn shared_copy_respects_view_and_destination_bounds() {
        let mut vm = Vm::new(crate::VmConfig::default()).unwrap();
        let backing = std::sync::Arc::new(ibex_heap::SharedBacking::new(8).unwrap());
        assert!(backing.store_relaxed_u32(4, u32::from_ne_bytes([1, 2, 3, 4])));
        let proto = vm.roots.intrinsics.object_proto;
        let ptr =
            crate::typed_array_shared::alloc_shared_atomic_array_buffer(&mut vm, backing, 8, proto)
                .unwrap();
        let ta =
            typed_array::alloc_typed_array_view(&mut vm, TypedArrayKind::Uint8, ptr, 5, 2).unwrap();
        let view = Value::from_object(ta);
        let ab = view_buffer(&mut vm, view).unwrap();
        assert!(array_buffer_bytes(&vm, ab).is_none());
        assert!(with_array_buffer_bytes_mut(&mut vm, ab, 0, 1, |_| panic!()).is_none());
        let mut dst = [9; 3];
        assert_eq!(copy_buffer_bytes(&vm, view, &mut dst[..1]), 1);
        assert_eq!(dst, [2, 9, 9]);
        assert_eq!(copy_buffer_bytes(&vm, view, &mut dst), 2);
        assert_eq!(dst, [2, 3, 9]);
    }
}
