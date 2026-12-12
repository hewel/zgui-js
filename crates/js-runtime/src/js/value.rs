use std::{borrow::Borrow, marker::PhantomData, string::String as Text};

use super::{Global, Scope};
use ibex_heap::{CellHeader, CellKind, FLAG_AB_SHARED, TypedArrayKind};
use ibex_value::{HeapPtr32, Value as Raw};
use ibex_vm::{Vm, coerce, dataview, object, proxy, string, typed_array};

macro_rules! markers {
    ($($ty:ident),*) => {$(#[derive(Debug)] pub enum $ty {})*};
}
markers!(
    Value,
    Primitive,
    Object,
    Array,
    Function,
    Promise,
    PromiseResolver,
    String,
    Number,
    Boolean,
    Integer,
    Int32,
    Uint32,
    ArrayBuffer,
    ArrayBufferView,
    Uint8Array,
    Uint32Array,
    Float32Array
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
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

fn header(vm: &Vm, ptr: HeapPtr32) -> CellHeader {
    // SAFETY: callers only pass a current, rooted Ibex cell from this VM. Copy
    // the header, never keep a heap borrow over an allocating operation.
    #[allow(unsafe_code)]
    unsafe {
        *vm.heap.ptr_to_raw(ptr).cast::<CellHeader>()
    }
}

impl Kind {
    fn of(vm: &Vm, raw: Raw) -> Self {
        if !raw.is_object() {
            return Self::Primitive;
        }
        let hdr = header(vm, raw.as_ptr().expect("object pointer"));
        match hdr.kind() {
            Some(CellKind::Object) if dataview::is_dataview(vm, raw) => Self::View,
            Some(CellKind::Object) => Self::Plain,
            Some(CellKind::Array) => Self::Array,
            Some(CellKind::Closure | CellKind::NativeFn) => Self::Callable,
            Some(CellKind::Proxy) if proxy::is_callable(vm, raw) => Self::CallableProxy,
            Some(CellKind::Proxy) => Self::Proxy,
            Some(CellKind::Promise) => Self::Promise,
            Some(CellKind::ArrayBuffer) if hdr.flags() & FLAG_AB_SHARED != 0 => Self::SharedBuffer,
            Some(CellKind::ArrayBuffer) => Self::Buffer,
            Some(CellKind::TypedArray) => Self::Typed(
                typed_array::typed_array_kind_from_u16(hdr.aux()).expect("typed array kind"),
            ),
            _ => Self::Exotic,
        }
    }
}

/// Copyable value scoped to one host entry. `tag` is used only for primitive
/// payloads and type predicates. Never dereference the original tagged pointer.
pub struct Local<'s, T> {
    tag: Raw,
    slot: u32,
    kind: Kind,
    owner: Option<&'s crate::state::Slots>,
    marker: PhantomData<T>,
}
impl<T> std::fmt::Debug for Local<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Local")
            .field("kind", &self.kind)
            .field("slot", &self.slot)
            .finish()
    }
}
impl<T> Copy for Local<'_, T> {}
impl<T> Clone for Local<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'s, T> Local<'s, T> {
    pub(super) fn root(s: &mut Scope<'s, '_>, raw: Raw) -> Self {
        if !raw.is_pointer() {
            return Self::immediate(raw);
        }
        let kind = Kind::of(s.vm, raw);
        let slot = u32::try_from(s.vm.push_root(raw)).expect("Ibex root stack overflow");
        Self {
            tag: raw,
            slot,
            kind,
            owner: Some(&s.state.slots),
            marker: PhantomData,
        }
    }
    pub(crate) fn immediate(tag: Raw) -> Self {
        assert!(!tag.is_pointer());
        Self {
            tag,
            slot: 0,
            kind: Kind::Primitive,
            owner: None,
            marker: PhantomData,
        }
    }
    pub fn new(s: &mut Scope<'s, '_>, pin: impl Borrow<Global<T>>) -> Self {
        s.bind(pin.borrow().raw(s))
    }
    pub(crate) fn raw(self, s: &Scope<'_, '_>) -> Raw {
        if let Some(owner) = self.owner {
            assert!(std::ptr::eq(owner, &s.state.slots), "foreign Ibex local");
            s.vm.root_at(self.slot as usize)
        } else {
            self.tag
        }
    }
    pub(crate) fn ptr(self, s: &Scope<'_, '_>) -> HeapPtr32 {
        self.raw(s).as_ptr().expect("Ibex heap reference")
    }
    pub(super) fn header(self, s: &Scope<'_, '_>) -> CellHeader {
        header(s.vm, self.ptr(s))
    }
    pub(super) fn cast<U>(self) -> Local<'s, U> {
        Local {
            tag: self.tag,
            slot: self.slot,
            kind: self.kind,
            owner: self.owner,
            marker: PhantomData,
        }
    }
    pub fn is_undefined(self) -> bool {
        self.tag.is_undefined()
    }
    pub fn is_null(self) -> bool {
        self.tag.is_null()
    }
    pub fn is_null_or_undefined(self) -> bool {
        self.is_null() || self.is_undefined()
    }
    pub fn is_function(self) -> bool {
        matches!(self.kind, Kind::Callable | Kind::CallableProxy)
    }
    pub fn is_proxy(self) -> bool {
        matches!(self.kind, Kind::Proxy | Kind::CallableProxy)
    }
    pub fn is_boolean(self) -> bool {
        self.tag.is_bool()
    }
    pub fn is_big_int(self) -> bool {
        self.tag.is_bigint()
    }
    pub fn is_array_buffer_quota_error(self, s: &Scope<'_, '_>) -> bool {
        s.vm.is_buffer_quota_error(self.raw(s))
    }
    pub fn is_true(self) -> bool {
        self.tag == Raw::TRUE
    }
    pub fn is_false(self) -> bool {
        self.tag == Raw::FALSE
    }
    pub fn is_string(self) -> bool {
        self.tag.is_string()
    }
    pub fn is_symbol(self) -> bool {
        self.tag.is_symbol()
    }
    pub fn is_object(self) -> bool {
        self.tag.is_object()
    }
    pub fn is_array(self) -> bool {
        self.kind == Kind::Array
    }
    pub fn is_number(self) -> bool {
        self.tag.is_number()
    }
    pub fn is_promise(self) -> bool {
        self.kind == Kind::Promise
    }
    pub fn is_int32(self) -> bool {
        self.tag.as_f64().is_some_and(|n| f64::from(n as i32) == n)
    }
    pub fn is_uint32(self) -> bool {
        self.tag.as_f64().is_some_and(|n| f64::from(n as u32) == n)
    }
    pub fn is_array_buffer(self) -> bool {
        self.kind == Kind::Buffer
    }
    pub fn is_shared_array_buffer(self) -> bool {
        self.kind == Kind::SharedBuffer
    }
    pub fn is_array_buffer_view(self) -> bool {
        matches!(self.kind, Kind::View | Kind::Typed(_))
    }
    pub fn is_uint8_array(self) -> bool {
        self.kind == Kind::Typed(TypedArrayKind::Uint8)
    }
    pub fn is_uint32_array(self) -> bool {
        self.kind == Kind::Typed(TypedArrayKind::Uint32)
    }
    pub fn is_float32_array(self) -> bool {
        self.kind == Kind::Typed(TypedArrayKind::Float32)
    }
    pub fn strict_equals(self, s: &Scope<'_, '_>, other: Local<'_, Value>) -> bool {
        object::js_strict_eq(s.vm, self.raw(s), other.raw(s))
    }
    pub fn boolean_value(self, s: &Scope<'_, '_>) -> bool {
        // SAFETY: raw reloads from this scope's root stack; the heap stays
        // immutably borrowed throughout the non-allocating primitive coercion.
        #[allow(unsafe_code)]
        unsafe {
            string::value_to_bool(s.vm.heap.cage_base(), self.raw(s))
        }
    }
    pub fn number_value(self, s: &mut Scope<'_, '_>) -> Option<f64> {
        coerce::to_number(s.vm, self.raw(s))
            .map_err(|e| s.error(e))
            .ok()
    }
    pub fn uint32_value(self, s: &mut Scope<'_, '_>) -> Option<u32> {
        self.number_value(s)
            .map(|n| n.trunc().rem_euclid(4294967296.0) as u32)
    }
    pub fn int32_value(self, s: &mut Scope<'_, '_>) -> Option<i32> {
        self.uint32_value(s).map(|n| n as i32)
    }
    pub fn to_string<'a>(self, s: &mut Scope<'a, '_>) -> Option<Local<'a, String>> {
        let value = self.raw(s);
        if value.is_string() {
            return Some(s.bind(value));
        }
        let text = coerce::to_string_val(s.vm, value)
            .map_err(|e| s.error(e))
            .ok()?;
        String::new(s, &text)
    }
    pub fn to_rust_string_lossy(self, s: &mut Scope<'_, '_>) -> Text {
        if self.is_string() {
            return self.cast::<String>().with_utf8(s, |text| text.to_owned());
        }
        s.vm.format_value(self.raw(s))
    }
    pub(crate) fn internal(self, s: &Scope<'_, '_>, key: &str) -> Option<Raw> {
        if self.kind != Kind::Plain {
            return None;
        }
        let atom = s.vm.roots.atoms.lookup_internal(key)?;
        let desc = s.vm.shapes.lookup(self.header(s).extra, atom)?;
        Some(object::read_own_slot(s.vm, self.ptr(s), desc.slot))
    }
    pub fn is_native_error(self, s: &Scope<'_, '_>) -> bool {
        self.internal(s, "\0@error").is_some()
    }
    pub fn is_host_handle(self, s: &Scope<'_, '_>) -> bool {
        self.internal(s, crate::brands::BRAND_KEY).is_some()
    }
    pub fn is_plain_data(self, s: &Scope<'_, '_>) -> bool {
        if self.kind == Kind::Array {
            return true;
        }
        self.kind == Kind::Plain
            && !self.is_host_handle(s)
            && !self.is_native_error(s)
            && !s.vm.shapes.is_iterator(self.header(s).extra)
            && !crate::modules::is_namespace(s, self.raw(s))
            && self.internal(s, "\0@date_ms").is_none()
            && self
                .internal(s, ibex_vm::es2024_ops::PRIM_VALUE_KEY)
                .is_none()
            && self
                .internal(s, ibex_vm::es2024_ops::ARGUMENTS_TAG_KEY)
                .is_none()
    }
}

macro_rules! upcast {
    ($target:ident: $($ty:ident),*) => {$(
        impl<'s> From<Local<'s, $ty>> for Local<'s, $target> {
            fn from(v: Local<'s, $ty>) -> Self { v.cast() }
        }
    )*};
}
upcast!(Value: Primitive, Boolean, Number, Integer, Uint32, Int32, String, Array, Object,
    Function, ArrayBuffer, ArrayBufferView, Uint8Array, Uint32Array, Float32Array, Promise);
upcast!(Object: Array, Function, ArrayBuffer, ArrayBufferView, Uint8Array, Uint32Array, Float32Array, Promise);
upcast!(ArrayBufferView: Uint8Array, Uint32Array, Float32Array);
upcast!(Number: Integer, Uint32, Int32);

macro_rules! downcast {
    ($($ty:ident => $predicate:ident),*) => {$(
        impl<'s> TryFrom<Local<'s, Value>> for Local<'s, $ty> {
            type Error = ();
            fn try_from(v: Local<'s, Value>) -> Result<Self, ()> {
                v.$predicate().then(|| v.cast()).ok_or(())
            }
        }
    )*};
}
downcast!(Object => is_object, Array => is_array, Function => is_function, Promise => is_promise,
    String => is_string, Boolean => is_boolean, Int32 => is_int32, Uint32 => is_uint32,
    Number => is_number, ArrayBuffer => is_array_buffer, ArrayBufferView => is_array_buffer_view,
    Uint8Array => is_uint8_array, Uint32Array => is_uint32_array, Float32Array => is_float32_array);

pub fn undefined<'s>(_: &Scope<'s, '_>) -> Local<'s, Primitive> {
    Local::immediate(Raw::UNDEFINED)
}
pub fn null<'s>(_: &Scope<'s, '_>) -> Local<'s, Primitive> {
    Local::immediate(Raw::NULL)
}

macro_rules! scalar {
    ($ty:ident, $input:ty, $convert:expr) => {
        impl $ty {
            pub fn new<'s>(_: &Scope<'s, '_>, value: $input) -> Local<'s, Self> {
                Local::immediate($convert(value))
            }
        }
    };
}
scalar!(Number, f64, Raw::from_f64);
scalar!(Boolean, bool, Raw::from_bool);
scalar!(Integer, i32, Raw::from_i32);
impl Integer {
    pub fn new_from_unsigned<'s>(_: &Scope<'s, '_>, value: u32) -> Local<'s, Self> {
        Local::immediate(Raw::from_f64(f64::from(value)))
    }
}
impl Local<'_, Boolean> {
    pub fn value(self) -> bool {
        self.is_true()
    }
}
impl Local<'_, Number> {
    pub fn value(self) -> f64 {
        self.tag.as_f64_unchecked()
    }
}
impl Local<'_, Uint32> {
    pub fn value(self) -> u32 {
        self.tag.as_f64_unchecked() as u32
    }
}
impl Local<'_, Int32> {
    pub fn value(self) -> i32 {
        self.tag.as_f64_unchecked() as i32
    }
}

impl String {
    pub fn new<'s>(s: &mut Scope<'s, '_>, text: &str) -> Option<Local<'s, Self>> {
        let ptr = s.vm.alloc_str(text).map_err(|_| s.oom()).ok()?;
        Some(s.bind(Raw::from_string(ptr)))
    }
    pub fn empty<'s>(s: &mut Scope<'s, '_>) -> Local<'s, Self> {
        Self::new(s, "").expect("empty string allocation")
    }
}
impl Local<'_, String> {
    fn parts<'a>(self, s: &'a Scope<'_, '_>) -> (&'a [u8], bool, u32, u32) {
        // SAFETY: the typed root is a current string cell from this VM. The
        // slice borrows the scope, preventing allocation and reentry during use.
        #[allow(unsafe_code)]
        unsafe {
            string::string_parts(&s.vm.heap, self.ptr(s))
        }
    }
    pub fn length(self, s: &Scope<'_, '_>) -> usize {
        self.header(s).extra as usize
    }
    pub fn with_utf8<R>(self, s: &Scope<'_, '_>, f: impl FnOnce(&str) -> R) -> R {
        let (bytes, wide, _, _) = self.parts(s);
        if !wide && bytes.is_ascii() {
            return f(std::str::from_utf8(bytes).expect("ASCII"));
        }
        let mut text = Text::with_capacity(bytes.len());
        // SAFETY: as in parts(), this is a live string with an immutable VM borrow.
        #[allow(unsafe_code)]
        unsafe {
            string::push_heap_string(&mut text, &s.vm.heap, self.ptr(s));
        }
        f(&text)
    }
    pub fn to_utf16(self, s: &Scope<'_, '_>) -> Vec<u16> {
        // SAFETY: only called on a typed, rooted string while borrowing the VM.
        #[allow(unsafe_code)]
        unsafe {
            string::heap_string_to_utf16_units(&s.vm.heap, self.ptr(s))
        }
    }
    pub fn to_utf8(self, s: &Scope<'_, '_>) -> Option<Text> {
        let (bytes, wide, _, _) = self.parts(s);
        if !wide {
            return Some(bytes.iter().copied().map(char::from).collect());
        }
        char::decode_utf16(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes),
        )
        .collect::<Result<_, _>>()
        .ok()
    }
    pub fn utf8_length(self, s: &Scope<'_, '_>) -> usize {
        let (bytes, wide, _, _) = self.parts(s);
        if !wide {
            return bytes.len() + bytes.iter().filter(|b| !b.is_ascii()).count();
        }
        char::decode_utf16(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes),
        )
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
        .sum()
    }
    pub fn string_equals(self, s: &Scope<'_, '_>, other: Local<'_, String>) -> bool {
        self.strict_equals(s, other.into())
    }
}

pub enum Exception {}
macro_rules! exception {
    ($name:ident, $make:ident) => {
        pub fn $name<'s>(s: &mut Scope<'s, '_>, message: Local<'_, String>) -> Local<'s, Value> {
            let text = message.to_rust_string_lossy(s);
            let error = s.vm.$make(&text);
            s.local(error)
        }
    };
}
impl Exception {
    exception!(type_error, make_type_error);
    exception!(range_error, make_range_error);
    exception!(reference_error, make_reference_error);
    exception!(syntax_error, make_syntax_error);
    pub fn error<'s>(s: &mut Scope<'s, '_>, message: Local<'_, String>) -> Local<'s, Value> {
        let text = message.to_rust_string_lossy(s);
        let error =
            s.vm.make_error_with_proto(s.vm.roots.intrinsics.error_proto, "Error", &text);
        s.local(error)
    }
}
