use super::{Function, Local, Promise, PromiseResolver, Scope, Value};
use crate::JsResult;
use ibex_heap::PromiseCell;
use ibex_value::Value as Raw;
use ibex_vm::promise;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromiseState {
    Pending,
    Fulfilled,
    Rejected,
}

impl PromiseResolver {
    pub fn new<'s>(s: &mut Scope<'s, '_>) -> Option<Local<'s, Self>> {
        let ptr = promise::alloc_promise(s.vm).map_err(|_| s.oom()).ok()?;
        Some(s.bind(Raw::from_object(ptr)))
    }
}

impl<'s> Local<'s, PromiseResolver> {
    pub fn get_promise(self, _: &Scope<'_, '_>) -> Local<'s, Promise> {
        self.cast()
    }
    pub fn resolve(self, s: &mut Scope<'_, '_>, value: Local<'_, Value>) -> Option<bool> {
        promise::resolve_promise(s.vm, self.ptr(s), value.raw(s))
            .map_err(|_| s.oom())
            .ok()
            .map(|()| true)
    }
    pub fn reject(self, s: &mut Scope<'_, '_>, value: Local<'_, Value>) -> Option<bool> {
        promise::settle_promise(s.vm, self.ptr(s), promise::PROMISE_REJECTED, value.raw(s))
            .map_err(|_| s.oom())
            .ok()
            .map(|()| true)
    }
}

impl Local<'_, Promise> {
    pub fn state(self, s: &Scope<'_, '_>) -> PromiseState {
        match self.header(s).aux() {
            promise::PROMISE_REJECTED => PromiseState::Rejected,
            promise::PROMISE_FULFILLED => PromiseState::Fulfilled,
            _ => PromiseState::Pending,
        }
    }
    pub fn result<'s>(self, s: &mut Scope<'s, '_>) -> Local<'s, Value> {
        // SAFETY: only Promise cells can be converted to this type, and the
        // field is copied before the VM can allocate or move the cell.
        #[allow(unsafe_code)]
        let value = unsafe { (*s.vm.heap.ptr_to_raw(self.ptr(s)).cast::<PromiseCell>()).result };
        s.local(s.vm.unpack_small_value(value))
    }
    /// Observe settlement without looking up a guest-controlled `.then` or
    /// creating a second promise for the native callback's return value.
    pub fn observe(
        self,
        s: &mut Scope<'_, '_>,
        fulfilled: Local<'_, Function>,
        rejected: Local<'_, Function>,
    ) -> JsResult<()> {
        promise::perform_promise_then(
            s.vm,
            self.ptr(s),
            fulfilled.raw(s),
            rejected.raw(s),
            ibex_value::HeapPtr32::NULL,
        )
        .map_err(|_| s.oom())
    }
    pub fn mark_as_handled(self, s: &mut Scope<'_, '_>) {
        s.vm.mark_promise_handled(self.ptr(s));
    }
}
