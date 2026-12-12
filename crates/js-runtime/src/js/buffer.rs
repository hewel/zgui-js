//! Scoped access to intrinsic buffer storage, without JavaScript property lookups.

use std::sync::Arc;

use ibex_heap::{
    ArrayBufferCell, CellHeader, CellKind, FLAG_AB_SHARED, SharedBacking, TypedArrayCell,
    TypedArrayKind,
};
use ibex_value::{HeapPtr32, Value as RawValue};
use ibex_vm::{
    Vm,
    builtin_ids::BuiltinId,
    dataview::{dispatch_dataview, try_dataview_parts},
    typed_array::{
        alloc_array_buffer, alloc_array_buffer_from_box, alloc_shared_array_buffer,
        alloc_typed_array_view, is_array_buffer_resizable, is_typed_array_detached,
        typed_array_effective_byte_len, typed_array_elem_size,
    },
};

use super::{ArrayBuffer, ArrayBufferView, Float32Array, Local, Scope, Uint8Array, Uint32Array};
use crate::helpers::{JsResult, PendingException, throw_buffer_quota_error, throw_type_error};

#[allow(unsafe_code)]
fn buffer_cell(vm: &Vm, ptr: HeapPtr32) -> &ArrayBufferCell {
    // SAFETY: callers obtain `ptr` from a rooted ArrayBuffer or an intrinsic view's buffer slot.
    unsafe { &*vm.heap.ptr_to_raw(ptr).cast::<ArrayBufferCell>() }
}

#[allow(unsafe_code)]
fn buffer_bytes(vm: &Vm, handle: u32, start: usize, len: usize) -> Option<&[u8]> {
    let (ptr, capacity) = vm.heap.ept.resolve_buffer_ro(handle)?;
    if start.checked_add(len)? > capacity {
        return None;
    }
    // SAFETY: EPT admits only attached local/immutable storage, and the range fits its extent.
    // The slice borrows the VM, preventing JS entry, detachment, GC, and guest mutation.
    Some(unsafe { std::slice::from_raw_parts(ptr.add(start), len) })
}

#[allow(unsafe_code)]
fn typed_array_cell(vm: &Vm, raw: RawValue) -> Option<&TypedArrayCell> {
    let ptr = vm.heap.ptr_to_raw(raw.as_ptr()?);
    // SAFETY: `raw` is a rooted object with a live cell; check the header before casting.
    unsafe {
        ((*ptr.cast::<CellHeader>()).kind() == Some(CellKind::TypedArray))
            .then(|| &*ptr.cast::<TypedArrayCell>())
    }
}

impl ArrayBuffer {
    /// Allocate zeroed, mutable storage subject to the runtime's memory budget.
    ///
    /// # Errors
    /// Raises a JavaScript RangeError if the runtime cannot admit the allocation.
    pub fn new<'s>(s: &mut Scope<'s, '_>, len: usize) -> JsResult<Local<'s, Self>> {
        let ptr = alloc_array_buffer(s.vm, len).map_err(|_| throw_buffer_quota_error(s))?;
        Ok(s.bind(RawValue::from_object(ptr)))
    }

    pub(crate) fn from_bytes<'s>(s: &mut Scope<'s, '_>, bytes: &[u8]) -> JsResult<Local<'s, Self>> {
        admit_owned_bytes(s, bytes.len())?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(bytes.len())
            .map_err(|_| throw_buffer_quota_error(s))?;
        owned.extend_from_slice(bytes);
        let ptr = alloc_array_buffer_from_box(s.vm, owned.into_boxed_slice())
            .map_err(|_| throw_buffer_quota_error(s))?;
        Ok(s.bind(RawValue::from_object(ptr)))
    }
}

const BUFFER_METADATA_BYTES: usize = size_of::<ArrayBufferCell>() + size_of::<TypedArrayCell>();

fn admit_owned_bytes(s: &mut Scope<'_, '_>, len: usize) -> JsResult<()> {
    let result = s.vm.admit_buffer_allocation(len, BUFFER_METADATA_BYTES);
    result.map_err(|err| s.error(err))
}

impl Local<'_, ArrayBuffer> {
    /// Return the current byte length (zero once detached).
    pub fn byte_length(self, s: &Scope<'_, '_>) -> usize {
        let cell = buffer_cell(s.vm, self.ptr(s));
        if s.vm.heap.ept.is_buffer_attached(cell.ept_handle) {
            cell.header.extra as usize
        } else {
            0
        }
    }

    /// Whether the backing allocation has been detached.
    pub fn was_detached(self, s: &Scope<'_, '_>) -> bool {
        !s.vm
            .heap
            .ept
            .is_buffer_attached(buffer_cell(s.vm, self.ptr(s)).ept_handle)
    }

    /// Whether this buffer can be observed by another agent.
    pub fn is_shared(self, s: &Scope<'_, '_>) -> bool {
        (buffer_cell(s.vm, self.ptr(s)).header.flags() & FLAG_AB_SHARED) != 0
    }

    /// Whether the guest can change the buffer's length.
    pub fn is_resizable(self, s: &Scope<'_, '_>) -> bool {
        is_array_buffer_resizable(buffer_cell(s.vm, self.ptr(s)))
    }

    /// Whether this buffer's backing storage is read-only.
    pub fn is_immutable(self, s: &Scope<'_, '_>) -> bool {
        s.vm.heap
            .ept
            .is_readonly_buffer(buffer_cell(s.vm, self.ptr(s)).ept_handle)
    }

    /// Detach a non-shared buffer and invalidate its views.
    pub fn detach(self, s: &mut Scope<'_, '_>) -> Option<bool> {
        let raw = self.raw(s);
        s.vm.detach_array_buffer(raw).ok().map(|()| true)
    }

    pub(crate) fn transfer_to_immutable<'s>(
        self,
        s: &mut Scope<'s, '_>,
        len: usize,
    ) -> JsResult<Local<'s, ArrayBuffer>> {
        if self.was_detached(s) || self.is_immutable(s) {
            return Err(throw_type_error(
                s,
                "Cannot transfer a detached or immutable ArrayBuffer",
            ));
        }
        admit_owned_bytes(s, len)?;
        let Some(bytes) = self.bytes(s) else {
            return Err(throw_type_error(s, "Could not read ArrayBuffer"));
        };
        let immutable: Arc<[u8]> = (0..len)
            .map(|i| bytes.get(i).copied().unwrap_or(0))
            .collect();
        let ptr =
            alloc_shared_array_buffer(s.vm, immutable).map_err(|_| throw_buffer_quota_error(s))?;
        let target = s.bind(RawValue::from_object(ptr));
        self.detach(s)
            .ok_or_else(|| throw_type_error(s, "Could not detach ArrayBuffer"))?;
        Ok(target)
    }

    pub(crate) fn bytes<'a>(self, s: &'a Scope<'_, '_>) -> Option<&'a [u8]> {
        let cell = buffer_cell(s.vm, self.ptr(s));
        buffer_bytes(s.vm, cell.ept_handle, 0, cell.header.extra as usize)
    }

    /// Mutate a range in attached non-shared writable storage without exposing an alias to JS.
    #[allow(unsafe_code)]
    pub fn with_buffer_bytes_mut<R>(
        self,
        s: &mut Scope<'_, '_>,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<R> {
        let cell = buffer_cell(s.vm, self.ptr(s));
        let (ptr, capacity) = s.vm.heap.ept.resolve_buffer_rw(cell.ept_handle)?;
        if offset.checked_add(len)? > capacity.min(cell.header.extra as usize) {
            return None;
        }
        // SAFETY: EPT admits only attached, local writable storage. The range is in bounds;
        // the exclusive scope borrow rules out reentering the VM or accessing overlapping bytes.
        Some(f(unsafe {
            std::slice::from_raw_parts_mut(ptr.add(offset), len)
        }))
    }
}

impl Local<'_, ArrayBufferView> {
    fn parts(self, s: &Scope<'_, '_>) -> Option<(HeapPtr32, usize, usize)> {
        let raw = self.raw(s);
        if let Some(cell) = typed_array_cell(s.vm, raw) {
            if !is_typed_array_detached(s.vm, cell) {
                return Some((
                    cell.buffer,
                    cell.byte_offset as usize,
                    typed_array_effective_byte_len(s.vm, cell),
                ));
            }
            return None;
        }
        try_dataview_parts(s.vm, raw).filter(|&(ptr, _, _)| {
            s.vm.heap
                .ept
                .is_buffer_attached(buffer_cell(s.vm, ptr).ept_handle)
        })
    }

    /// Return the view's original backing buffer, including after detachment.
    pub fn buffer<'s>(self, s: &mut Scope<'s, '_>) -> Option<Local<'s, ArrayBuffer>> {
        let raw = self.raw(s);
        let buffer = match typed_array_cell(s.vm, raw) {
            Some(cell) => RawValue::from_object(cell.buffer),
            None => dispatch_dataview(s.vm, BuiltinId::DataViewGetBuffer, raw, &[]).ok()?,
        };
        Some(s.bind(buffer))
    }

    /// Return the accessible byte length (zero for detached or out-of-bounds views).
    pub fn byte_length(self, s: &Scope<'_, '_>) -> usize {
        self.parts(s).map_or(0, |(_, _, len)| len)
    }

    /// Return the accessible byte offset (zero for detached or out-of-bounds views).
    pub fn byte_offset(self, s: &Scope<'_, '_>) -> usize {
        self.parts(s).map_or(0, |(_, start, _)| start)
    }

    pub(crate) fn bytes<'a>(self, s: &'a Scope<'_, '_>) -> Option<&'a [u8]> {
        let (ab, start, len) = self.parts(s)?;
        buffer_bytes(s.vm, buffer_cell(s.vm, ab).ept_handle, start, len)
    }

    /// Snapshot up to `dst.len()` bytes, including from shared storage using atomic reads.
    #[allow(unsafe_code)]
    pub fn copy_contents(self, s: &Scope<'_, '_>, dst: &mut [u8]) -> usize {
        let Some((ab, start, len)) = self.parts(s) else {
            return 0;
        };
        let len = len.min(dst.len());
        if len == 0 {
            return 0;
        }
        let handle = buffer_cell(s.vm, ab).ept_handle;
        if let Some(bytes) = buffer_bytes(s.vm, handle, start, len) {
            dst[..len].copy_from_slice(bytes);
            return len;
        }
        let Some((ptr, capacity)) = s.vm.heap.ept.resolve_buffer_shared(handle) else {
            return 0;
        };
        if start.checked_add(len).is_none_or(|end| end > capacity) {
            return 0;
        }
        // SAFETY: EPT resolved live shared storage; both regions are in bounds. The primitive
        // reads shared memory atomically without aliasing it as a Rust slice.
        unsafe {
            ibex_heap::shared_mem::raw_copy_from_shared(ptr.add(start), dst.as_mut_ptr(), len)
        };
        len
    }
}

fn new_view<'s, T>(
    s: &mut Scope<'s, '_>,
    kind: TypedArrayKind,
    buffer: Local<'_, ArrayBuffer>,
    offset: usize,
    length: usize,
) -> Option<Local<'s, T>> {
    let width = typed_array_elem_size(kind);
    let end = offset.checked_add(length.checked_mul(width)?)?;
    if !offset.is_multiple_of(width) || buffer.was_detached(s) || end > buffer.byte_length(s) {
        return None;
    }
    let ab = buffer.ptr(s);
    let ptr = alloc_typed_array_view(s.vm, kind, ab, offset, length).ok()?;
    Some(s.bind(RawValue::from_object(ptr)))
}

macro_rules! typed_arrays {
    ($($name:ident => $kind:ident),* $(,)?) => {$(
        impl $name {
            /// Create a fixed-length view of an attached buffer without copying its contents.
            pub fn new<'s>(s: &mut Scope<'s, '_>, buffer: Local<'_, ArrayBuffer>, offset: usize, length: usize) -> Option<Local<'s, Self>> {
                new_view(s, TypedArrayKind::$kind, buffer, offset, length)
            }
        }

        impl Local<'_, $name> {
            /// Return the view's original backing buffer, including after detachment.
            pub fn buffer<'s>(self, s: &mut Scope<'s, '_>) -> Option<Local<'s, ArrayBuffer>> {
                Local::<ArrayBufferView>::from(self).buffer(s)
            }

            /// Return the accessible byte length.
            pub fn byte_length(self, s: &Scope<'_, '_>) -> usize {
                Local::<ArrayBufferView>::from(self).byte_length(s)
            }

            /// Return the accessible byte offset.
            pub fn byte_offset(self, s: &Scope<'_, '_>) -> usize {
                Local::<ArrayBufferView>::from(self).byte_offset(s)
            }

            /// Snapshot up to `dst.len()` bytes from the view.
            pub fn copy_contents(self, s: &Scope<'_, '_>, dst: &mut [u8]) -> usize {
                Local::<ArrayBufferView>::from(self).copy_contents(s, dst)
            }
        }
    )*};
}

typed_arrays!(Uint8Array => Uint8, Uint32Array => Uint32, Float32Array => Float32);

/// Native access to a Uint32Array's shared words even when no JS scope is active.
#[derive(Debug)]
pub struct SharedUint32Backing(Arc<SharedBacking>);

impl SharedUint32Backing {
    /// Atomically set one array element. Returns false if `index` is out of bounds.
    pub fn set(&self, index: usize, value: u32) -> bool {
        index
            .checked_mul(size_of::<u32>())
            .is_some_and(|offset| self.0.store_relaxed_u32(offset, value))
    }
}

impl Uint32Array {
    /// Allocate a view kept in sync with a native, atomically writable backing handle.
    pub fn new_shared<'s>(
        s: &mut Scope<'s, '_>,
        length: usize,
    ) -> JsResult<(Local<'s, Self>, SharedUint32Backing)> {
        let byte_len = length
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| throw_buffer_quota_error(s))?;
        admit_owned_bytes(s, byte_len)?;
        let backing = ibex_shared_mem::alloc_shared_backing(byte_len)
            .map_err(|_| throw_buffer_quota_error(s))?;
        let raw = ibex_shared_mem::import_shared_buffer(s.vm, Arc::clone(&backing))
            .map_err(|_| throw_buffer_quota_error(s))?;
        let buffer = s.bind(raw);
        let view = Self::new(s, buffer, 0, length).ok_or(PendingException)?;
        Ok((view, SharedUint32Backing(backing)))
    }
}
