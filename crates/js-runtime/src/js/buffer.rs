//! Scoped access to intrinsic buffer storage, without JavaScript property lookups.

use std::sync::Arc;

use ibex_heap::{SharedBacking, TypedArrayKind};
use ibex_value::Value as RawValue;
use ibex_vm::{
    embed,
    typed_array::{
        alloc_array_buffer, alloc_array_buffer_from_box, alloc_shared_array_buffer,
        alloc_typed_array_view, typed_array_elem_size,
    },
};

use super::{ArrayBuffer, ArrayBufferView, Float32Array, Local, Scope, Uint8Array, Uint32Array};
use crate::helpers::{JsResult, PendingException, throw_buffer_quota_error, throw_type_error};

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

fn admit_owned_bytes(s: &mut Scope<'_, '_>, len: usize) -> JsResult<()> {
    let result = embed::admit_buffer_with_view(s.vm, len);
    result.map_err(|err| s.error(err))
}

impl Local<'_, ArrayBuffer> {
    /// Return the current byte length (zero once detached).
    pub fn byte_length(self, s: &Scope<'_, '_>) -> usize {
        embed::array_buffer_byte_len(s.vm, self.raw(s)).unwrap_or(0)
    }

    /// Whether the backing allocation has been detached.
    pub fn was_detached(self, s: &Scope<'_, '_>) -> bool {
        embed::array_buffer_byte_len(s.vm, self.raw(s)).is_none()
    }

    /// Whether this buffer can be observed by another agent.
    pub fn is_shared(self, _: &Scope<'_, '_>) -> bool {
        self.is_shared_array_buffer()
    }

    /// Whether the guest can change the buffer's length.
    pub fn is_resizable(self, s: &Scope<'_, '_>) -> bool {
        embed::is_resizable_buffer(s.vm, self.raw(s))
    }

    /// Whether this buffer's backing storage is read-only.
    pub fn is_immutable(self, s: &Scope<'_, '_>) -> bool {
        embed::is_immutable_buffer(s.vm, self.raw(s))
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
        embed::array_buffer_bytes(s.vm, self.raw(s))
    }

    /// Mutate a range in attached non-shared writable storage without exposing an alias to JS.
    pub fn with_buffer_bytes_mut<R>(
        self,
        s: &mut Scope<'_, '_>,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<R> {
        embed::with_array_buffer_bytes_mut(s.vm, self.raw(s), offset, len, f)
    }
}

impl Local<'_, ArrayBufferView> {
    pub(crate) fn element_kind(self, s: &Scope<'_, '_>) -> Option<TypedArrayKind> {
        match embed::value_kind(s.vm, self.raw(s)) {
            embed::ValueKind::Typed(kind) => Some(kind),
            _ => None,
        }
    }

    /// Return the view's original backing buffer, including after detachment.
    pub fn buffer<'s>(self, s: &mut Scope<'s, '_>) -> Option<Local<'s, ArrayBuffer>> {
        let buffer = embed::view_buffer(s.vm, self.raw(s))?;
        Some(s.bind(buffer))
    }

    /// Return the accessible byte length (zero for detached or out-of-bounds views).
    pub fn byte_length(self, s: &Scope<'_, '_>) -> usize {
        embed::buffer_view_range(s.vm, self.raw(s)).map_or(0, |(_, range)| range.len())
    }

    /// Return the accessible byte offset (zero for detached or out-of-bounds views).
    pub fn byte_offset(self, s: &Scope<'_, '_>) -> usize {
        embed::buffer_view_range(s.vm, self.raw(s)).map_or(0, |(_, range)| range.start)
    }

    pub(crate) fn bytes<'a>(self, s: &'a Scope<'_, '_>) -> Option<&'a [u8]> {
        let (ab, range) = embed::buffer_view_range(s.vm, self.raw(s))?;
        embed::array_buffer_bytes(s.vm, ab)?.get(range)
    }

    /// Snapshot up to `dst.len()` bytes, including from shared storage using atomic reads.
    pub fn copy_contents(self, s: &Scope<'_, '_>, dst: &mut [u8]) -> usize {
        embed::copy_buffer_bytes(s.vm, self.raw(s), dst)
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
