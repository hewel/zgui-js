use super::{Array, Function, Local, Object, Scope, String, Value};
use crate::JsResult;
use ibex_bc::spec::{
    DEFINE_ENUMERABLE, DEFINE_HAS_WRITABLE, DEFINE_KIND_GET, DEFINE_KIND_VALUE,
    DEFINE_NON_CONFIGURABLE, DEFINE_WRITABLE,
};
use ibex_heap::{CellKind, ElementsKind};
use ibex_value::{HeapPtr32, Value as Raw};
use ibex_vm::{compact_slow, descriptor, es2024_ops, object, proxy, shape};

pub enum IntegrityLevel {
    Frozen,
}
#[derive(Clone, Copy, Default)]
pub struct PropertyAttribute(u8);
impl PropertyAttribute {
    pub const READ_ONLY: Self = Self(1);
    pub const DONT_DELETE: Self = Self(2);
    pub const DONT_ENUM: Self = Self(4);
    fn flags(self) -> u8 {
        let mut flags = DEFINE_KIND_VALUE | DEFINE_HAS_WRITABLE;
        if self.0 & Self::READ_ONLY.0 == 0 {
            flags |= DEFINE_WRITABLE;
        }
        if self.0 & Self::DONT_ENUM.0 == 0 {
            flags |= DEFINE_ENUMERABLE;
        }
        if self.0 & Self::DONT_DELETE.0 != 0 {
            flags |= DEFINE_NON_CONFIGURABLE;
        }
        flags
    }
}
impl std::ops::BitOr for PropertyAttribute {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

pub enum OwnProperty<'s> {
    Absent,
    Data(Local<'s, Value>),
    Accessor,
}

impl<'s> Scope<'s, '_> {
    pub fn object_prototype(&mut self) -> Local<'s, Value> {
        self.local(Raw::from_object(self.vm.roots.intrinsics.object_proto))
    }
    pub fn array_prototype(&mut self) -> Local<'s, Value> {
        self.local(Raw::from_object(self.vm.roots.intrinsics.array_proto))
    }
    fn key(&mut self, key: Local<'_, Value>) -> Option<u32> {
        if let Some(sym) = key.raw(self).as_symbol() {
            return Some(self.vm.roots.atoms.intern_symbol(sym));
        }
        let string = key.to_string(self)?;
        // SAFETY: only the atom table is mutated; the rooted string stays in
        // the same immutably borrowed heap throughout interning.
        #[allow(unsafe_code)]
        let atom = unsafe {
            self.vm
                .roots
                .atoms
                .intern_heap_string(&self.vm.heap, string.ptr(self))
        };
        Some(atom)
    }
}

impl Object {
    pub fn new<'s>(s: &mut Scope<'s, '_>) -> JsResult<Local<'s, Object>> {
        let ptr = object::alloc_object_with_proto(s.vm, s.vm.roots.intrinsics.object_proto, 4)
            .map_err(|_| s.oom())?;
        Ok(s.bind(Raw::from_object(ptr)))
    }
}

impl Array {
    pub fn new<'s>(s: &mut Scope<'s, '_>, length: i32) -> JsResult<Local<'s, Array>> {
        let length = length.max(0) as usize;
        let ptr = object::alloc_array(s.vm, length.min(4096), ElementsKind::PackedValues)
            .map_err(|_| s.oom())?;
        let array = s.bind(Raw::from_object(ptr));
        if length > 0 {
            object::array_set_length(s.vm, ptr, length as u32).map_err(|_| s.oom())?;
        }
        Ok(array)
    }
    pub fn new_with_elements<'s>(
        s: &mut Scope<'s, '_>,
        values: &[Local<'_, Value>],
    ) -> JsResult<Local<'s, Array>> {
        let ptr = object::alloc_array(s.vm, values.len(), ElementsKind::PackedValues)
            .map_err(|_| s.oom())?;
        let array = s.bind(Raw::from_object(ptr));
        for value in values {
            object::array_push(s.vm, array.ptr(s), value.raw(s)).map_err(|_| s.oom())?;
        }
        Ok(array)
    }
}
impl Local<'_, Array> {
    pub fn length(self, s: &Scope<'_, '_>) -> u32 {
        object::array_len(s.vm, self.ptr(s)) as u32
    }
    pub fn has_own_index(self, s: &mut Scope<'_, '_>, index: u32) -> Option<bool> {
        Some(descriptor::has_own_property(
            s.vm,
            self.raw(s),
            Raw::from_f64(f64::from(index)),
        ))
    }
}

impl<T> Local<'_, T> {
    pub fn get<'s>(self, s: &mut Scope<'s, '_>, key: Local<'_, Value>) -> Option<Local<'s, Value>> {
        let atom = s.key(key)?;
        let result = object::get_prop_result(s.vm, self.raw(s), atom, None);
        s.result(result).ok()
    }
    pub fn get_index<'s>(self, s: &mut Scope<'s, '_>, index: u32) -> Option<Local<'s, Value>> {
        if self.is_array()
            && self.header(s).flags() & ibex_heap::cell::FLAG_ARRAY_HAS_INDEX_PROPS == 0
            && object::array_has(s.vm, self.ptr(s), index as usize)
        {
            return Some(s.local(object::array_get(s.vm, self.ptr(s), index as usize)));
        }
        let atom =
            s.vm.try_intern_atom(&index.to_string())
                .map_err(|_| s.oom())
                .ok()?;
        let result = object::get_prop_result(s.vm, self.raw(s), atom, None);
        s.result(result).ok()
    }
    pub fn own_keys<'s>(self, s: &mut Scope<'s, '_>) -> Option<Local<'s, Array>> {
        let target = self.raw(s);
        let result = if self.is_proxy() {
            es2024_ops::builtin_object_keys_proxy(s.vm, target, 0)
        } else {
            descriptor::builtin_object_keys_values_entries(s.vm, target, 0)
        };
        s.result(result).ok()?.try_into().ok()
    }
    pub fn create_data_property(
        self,
        s: &mut Scope<'_, '_>,
        key: Local<'_, Value>,
        value: Local<'_, Value>,
    ) -> Option<bool> {
        self.define_own_property(s, key, value, PropertyAttribute::default())
    }
    pub fn create_data_property_index(
        self,
        s: &mut Scope<'_, '_>,
        index: u32,
        value: Local<'_, Value>,
    ) -> Option<bool> {
        self.create_data_property(s, Local::immediate(Raw::from_f64(f64::from(index))), value)
    }
    pub fn define_own_property(
        self,
        s: &mut Scope<'_, '_>,
        key: Local<'_, Value>,
        value: Local<'_, Value>,
        attrs: PropertyAttribute,
    ) -> Option<bool> {
        compact_slow::define_own(s.vm, self.raw(s), key.raw(s), value.raw(s), attrs.flags())
            .map_err(|e| s.error(e))
            .ok()
            .map(|()| true)
    }
    pub fn define_getter(
        self,
        s: &mut Scope<'_, '_>,
        key: Local<'_, String>,
        getter: Local<'_, Function>,
    ) -> Option<bool> {
        compact_slow::define_own(
            s.vm,
            self.raw(s),
            key.raw(s),
            getter.raw(s),
            DEFINE_KIND_GET | DEFINE_ENUMERABLE,
        )
        .map_err(|e| s.error(e))
        .ok()
        .map(|()| true)
    }
    pub fn set(
        self,
        s: &mut Scope<'_, '_>,
        key: Local<'_, Value>,
        value: Local<'_, Value>,
    ) -> Option<bool> {
        let atom = s.key(key)?;
        object::put_prop_with_ic(s.vm, self.raw(s), atom, value.raw(s), None)
            .map_err(|e| s.error(e))
            .ok()
            .map(|()| true)
    }
    pub fn set_index(
        self,
        s: &mut Scope<'_, '_>,
        index: u32,
        value: Local<'_, Value>,
    ) -> Option<bool> {
        self.set(s, Local::immediate(Raw::from_f64(f64::from(index))), value)
    }
    pub fn delete(self, s: &mut Scope<'_, '_>, key: Local<'_, String>) -> Option<bool> {
        let atom = s.key(key.into())?;
        if self.is_proxy() {
            return proxy::proxy_delete(s.vm, self.ptr(s), atom)
                .map_err(|e| s.error(e))
                .ok();
        }
        Some(object::delete_prop_by_atom(s.vm, self.raw(s), atom))
    }
    pub fn has_own_property(self, s: &mut Scope<'_, '_>, key: Local<'_, String>) -> Option<bool> {
        Some(descriptor::has_own_property(s.vm, self.raw(s), key.raw(s)))
    }
    /// Read ordinary own slots only. Never calls an accessor, prototype or proxy.
    pub fn own_property<'s>(self, s: &mut Scope<'s, '_>, name: &str) -> OwnProperty<'s> {
        if !self.is_object() || self.header(s).kind() != Some(CellKind::Object) {
            return OwnProperty::Absent;
        }
        let Some(atom) = s.vm.roots.atoms.lookup(name) else {
            return OwnProperty::Absent;
        };
        let Some(desc) = s.vm.shapes.lookup(self.header(s).extra, atom) else {
            return OwnProperty::Absent;
        };
        if desc.attrs & shape::PROP_ACCESSOR != 0 {
            return OwnProperty::Accessor;
        }
        OwnProperty::Data(s.local(object::read_own_slot(s.vm, self.ptr(s), desc.slot)))
    }
    pub fn get_prototype<'s>(self, s: &mut Scope<'s, '_>) -> Option<Local<'s, Value>> {
        if self.is_proxy() {
            return None;
        }
        let proto = es2024_ops::prototype_of(s.vm, self.raw(s));
        Some(s.local(if proto.is_null() {
            Raw::NULL
        } else {
            Raw::from_object(proto)
        }))
    }
    pub fn set_prototype(self, s: &mut Scope<'_, '_>, proto: Local<'_, Value>) -> Option<bool> {
        if !self.is_object() || !(proto.is_null() || proto.is_object()) {
            return Some(false);
        }
        if self.is_proxy() {
            return proxy::proxy_set_proto(s.vm, self.ptr(s), proto.raw(s))
                .map_err(|e| s.error(e))
                .ok();
        }
        let ptr = proto.raw(s).as_ptr().unwrap_or(HeapPtr32::NULL);
        object::set_prototype_of(s.vm, self.ptr(s), ptr)
            .map_err(|e| s.error(e))
            .ok()
            .map(|()| true)
    }
    pub fn set_integrity_level(
        self,
        s: &mut Scope<'_, '_>,
        IntegrityLevel::Frozen: IntegrityLevel,
    ) -> Option<bool> {
        if !self.is_object() || self.is_proxy() {
            return Some(false);
        }
        descriptor::freeze_object(s.vm, self.ptr(s));
        Some(true)
    }
}

impl Local<'_, Function> {
    pub fn call<'s>(
        self,
        s: &mut Scope<'s, '_>,
        receiver: Local<'_, Value>,
        args: &[Local<'_, Value>],
    ) -> Option<Local<'s, Value>> {
        let mut stack = [Raw::UNDEFINED; 8];
        let raw = super::map_arguments(args, &mut stack, |arg| arg.raw(s));
        let result = s.vm.call_value(self.raw(s), receiver.raw(s), &raw);
        s.result(result).ok()
    }
    pub fn set_name(self, s: &mut Scope<'_, '_>, name: Local<'_, String>) -> JsResult<()> {
        ibex_vm::object_es2024::builtin_set_function_name(
            s.vm,
            self.raw(s),
            name.raw(s),
            Raw::UNDEFINED,
        )
        .map(|_| ())
        .map_err(|error| s.error(error))
    }
}
