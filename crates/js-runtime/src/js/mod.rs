//! Typed Ibex values. Heap references are GC root indices, not stable pointers:
//! allocating and re-entering JavaScript may move any object in the heap.
mod buffer;
pub mod json;
mod object;
mod promise;
mod value;

pub use buffer::SharedUint32Backing;
pub use object::{IntegrityLevel, OwnProperty, PropertyAttribute};
pub use promise::PromiseState;
pub use value::*;

use crate::{JsResult, PendingException, State};
use ibex_value::Value as Raw;
use ibex_vm::{HostRoot, Vm, modules_rt::ModuleInput};
use std::{cell::Cell, marker::PhantomData, rc::Rc};

// A child shares its enclosing exception, but a catch owns an independent
// root. Pin only on throw: locals above it may outlive the catch.
enum ExceptionSlot<'i> {
    Owned(Option<HostRoot>),
    Shared(&'i mut Option<HostRoot>),
}

impl ExceptionSlot<'_> {
    fn slot(&mut self) -> &mut Option<HostRoot> {
        match self {
            Self::Owned(slot) => slot,
            Self::Shared(slot) => slot,
        }
    }

    fn root(&self) -> Option<&HostRoot> {
        match self {
            Self::Owned(slot) => slot.as_ref(),
            Self::Shared(slot) => slot.as_ref(),
        }
    }
}

/// An entry owns a contiguous suffix of the Ibex root stack. A catch scope
/// shares that lifetime so an exception or return value can escape the catch.
pub struct Scope<'s, 'i> {
    pub(crate) vm: &'i mut Vm,
    pub(crate) state: &'s State,
    base: Option<usize>,
    exception_slot: ExceptionSlot<'i>,
    parent_exception: Option<&'i mut Option<HostRoot>>,
}

impl Drop for Scope<'_, '_> {
    fn drop(&mut self) {
        if matches!(self.exception_slot, ExceptionSlot::Owned(_)) {
            self.reset();
        }
        if let Some(base) = self.base {
            self.vm.pop_roots(base);
        }
    }
}

impl<'s, 'i> Scope<'s, 'i> {
    pub(crate) fn new(state: &'s State, vm: &'i mut Vm) -> Self {
        let mark = vm.roots.handles.len();
        Self {
            state,
            vm,
            base: Some(mark),
            exception_slot: ExceptionSlot::Owned(None),
            parent_exception: None,
        }
    }

    pub fn child(&mut self) -> Scope<'_, '_> {
        Scope {
            base: Some(self.vm.roots.handles.len()),
            state: self.state,
            vm: self.vm,
            exception_slot: ExceptionSlot::Shared(self.exception_slot.slot()),
            parent_exception: self.parent_exception.as_deref_mut(),
        }
    }

    pub fn catch_scope(&mut self) -> Scope<'s, '_> {
        Scope {
            state: self.state,
            vm: self.vm,
            base: None,
            exception_slot: ExceptionSlot::Owned(None),
            parent_exception: Some(self.exception_slot.slot()),
        }
    }

    pub fn get_slot<T: 'static>(&self) -> Option<&T> {
        self.state.slots.get()
    }

    pub fn global(&mut self) -> Local<'s, Object> {
        self.bind(Raw::from_object(self.vm.roots.intrinsics.global_obj))
    }

    pub(crate) fn local(&mut self, raw: Raw) -> Local<'s, Value> {
        self.bind(raw)
    }
    pub(crate) fn bind<T>(&mut self, raw: Raw) -> Local<'s, T> {
        Local::root(self, raw)
    }
    pub(crate) fn result(&mut self, result: Result<Raw, Raw>) -> JsResult<Local<'s, Value>> {
        match result {
            Ok(value) => Ok(self.local(value)),
            Err(error) => Err(self.error(error)),
        }
    }
    pub(crate) fn error(&mut self, error: Raw) -> PendingException {
        self.reset();
        if !error.is_empty() {
            *self.exception_slot.slot() = Some(self.vm.pin_host_root(error, 0));
        }
        PendingException
    }
    pub(crate) fn oom(&mut self) -> PendingException {
        let error = self.vm.make_range_error("Out of memory");
        self.error(error)
    }
    pub fn throw_exception(&mut self, value: Local<'_, Value>) -> Local<'s, Value> {
        self.error(value.raw(self));
        undefined(self).into()
    }
    pub fn has_caught(&self) -> bool {
        self.exception_slot.root().is_some()
    }
    pub fn exception(&mut self) -> Option<Local<'s, Value>> {
        let error = self.vm.read_host_root(self.exception_slot.root()?)?;
        Some(self.local(error))
    }
    pub fn reset(&mut self) {
        if let Some(root) = self.exception_slot.slot().take() {
            self.vm.unpin_host_root(root);
        }
    }
    pub fn rethrow(&mut self) -> Local<'s, Value> {
        if let Some(outer) = self.parent_exception.as_deref_mut() {
            if let Some(root) = outer.take() {
                self.vm.unpin_host_root(root);
            }
            if let Some(root) = self.exception_slot.root() {
                let error = self.vm.read_host_root(root).expect("live exception root");
                *outer = Some(self.vm.pin_host_root(error, 0));
            }
        }
        undefined(self).into()
    }
    pub fn has_terminated(&self) -> bool {
        self.is_execution_terminating()
    }
    pub fn is_execution_terminating(&self) -> bool {
        self.state.terminated.get() || self.vm.budget_exhausted() || self.vm.interrupted_abort()
    }
    pub fn terminate_execution(&mut self) {
        self.state.terminated.set(true);
        if let Some(handle) = self.vm.interrupt_handle() {
            handle.request_abort();
        }
        self.vm.set_deadline(Some(std::time::Instant::now()));
    }
    pub fn low_memory_notification(&mut self) {
        self.state.flush_releases(self.vm);
        if self.vm.collect_major().is_err() {
            self.oom();
        }
    }
    pub(crate) fn weak_root<T>(&mut self, value: Local<'_, T>) -> JsResult<HostRoot> {
        let weak = self
            .vm
            .alloc_weak_ref(value.raw(self))
            .map_err(|e| self.error(e))?;
        Ok(self.vm.pin_host_root(weak, 0))
    }
    pub(crate) fn bootstrap_script(&mut self, bytes: &'static [u8]) -> JsResult<Local<'s, Value>> {
        let result = run_script_bytes(self.vm, bytes.into());
        self.result(result)
    }
    pub fn eval(&mut self, source: &str, filename: &str) -> JsResult<Local<'s, Value>> {
        let result = run_script(self.vm, source, filename);
        self.result(result)
    }
}

/// Poll and latch both deadline and abort without spending execution fuel.
pub(crate) fn compilation_checkpoint(vm: &mut Vm) -> JsResult<()> {
    if vm.budget_exhausted() || vm.charge_runtime_fuel(0).is_err() {
        return Err(PendingException);
    }
    Ok(())
}

pub(crate) fn run_script(vm: &mut Vm, source: &str, filename: &str) -> Result<Raw, Raw> {
    compilation_checkpoint(vm).map_err(|_| Raw::UNDEFINED)?;
    let options = ibex_compile::CompileOptions {
        filename: filename.into(),
        is_script: true,
        cancel: vm
            .interrupt_handle()
            .and_then(|handle| handle.cancel_flag()),
        ..Default::default()
    };
    let result = ibex_compile::compile_source(source, &options);
    compilation_checkpoint(vm).map_err(|_| Raw::UNDEFINED)?;
    let bytes = result.map_err(|error| {
        let text = match error.diagnostics.first() {
            Some(d) => format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message),
            None => error.message,
        };
        vm.make_syntax_error(&text)
    })?;
    run_script_bytes(vm, bytes.into())
}

fn run_script_bytes(vm: &mut Vm, bytes: std::sync::Arc<[u8]>) -> Result<Raw, Raw> {
    crate::memory::check_entry_capacity(vm, bytes.len()).map_err(|_| Raw::UNDEFINED)?;
    let (_, entry) = vm
        .load_entry_closure(ModuleInput::Lazy(bytes))
        .map_err(|err| {
            if vm.memory_exhausted() {
                Raw::UNDEFINED
            } else {
                vm.make_type_error(&err.to_string())
            }
        })?;
    let receiver = Raw::from_object(vm.roots.intrinsics.global_obj);
    vm.call_value(entry, receiver, &[])
}

/// Strong, generation-checked host root. The last owner may drop outside an
/// entry. Queue its release for when we next have exclusive access to the VM.
#[derive(Debug)]
struct Pin {
    root: Option<HostRoot>,
    releases: Rc<std::cell::RefCell<Vec<HostRoot>>>,
}
impl Drop for Pin {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            self.releases.borrow_mut().push(root);
        }
    }
}
#[derive(Debug)]
pub struct Global<T>(Rc<Pin>, PhantomData<T>);
impl<T> Clone for Global<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0), PhantomData)
    }
}
impl<T> Global<T> {
    pub fn new(s: &mut Scope<'_, '_>, value: Local<'_, T>) -> Self {
        let root = s.vm.pin_host_root(value.raw(s), 0);
        Self::pinned(s, root)
    }
    fn pinned(s: &Scope<'_, '_>, root: HostRoot) -> Self {
        Self(
            Rc::new(Pin {
                root: Some(root),
                releases: Rc::clone(&s.state.releases),
            }),
            PhantomData,
        )
    }
    pub(crate) fn raw(&self, s: &Scope<'_, '_>) -> Raw {
        assert!(
            Rc::ptr_eq(&s.state.releases, &self.0.releases),
            "foreign Ibex handle"
        );
        s.vm.read_host_root(self.0.root.as_ref().expect("pinned root"))
            .expect("live Ibex root")
    }
}

pub struct Weak<T>(Global<T>);
impl<T> Weak<T> {
    /// Leaves a pending exception if the target is not an object or allocation fails.
    pub fn try_new(s: &mut Scope<'_, '_>, value: Local<'_, T>) -> JsResult<Self> {
        if !value.is_object() {
            let error = s
                .vm
                .make_type_error("Invalid value used as weak reference target");
            return Err(s.error(error));
        }
        let weak = s.weak_root(value)?;
        Ok(Self(Global::pinned(s, weak)))
    }
    pub fn to_local<'s>(&self, s: &mut Scope<'s, '_>) -> Option<Local<'s, T>> {
        let target = s.vm.deref_weak_ref(self.0.raw(s))?;
        Some(s.bind(target))
    }
}

/// Convert short argument lists in the caller's frame, keeping a single
/// allocation for long calls in either direction across the VM boundary.
#[inline]
pub(crate) fn map_arguments<'a, T: Copy, U: Copy>(
    args: &[T],
    inline: &'a mut [U; 8],
    mut convert: impl FnMut(T) -> U,
) -> std::borrow::Cow<'a, [U]> {
    if let Some(slots) = inline.get_mut(..args.len()) {
        for (slot, &arg) in slots.iter_mut().zip(args) {
            *slot = convert(arg);
        }
        std::borrow::Cow::Borrowed(slots)
    } else {
        std::borrow::Cow::Owned(args.iter().copied().map(convert).collect())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CallbackValues<'s> {
    Immediate(&'s [Raw]),
    Rooted(&'s [Local<'s, Value>]),
}

#[derive(Clone, Copy)]
pub struct FunctionCallbackArguments<'s> {
    pub(crate) this: Local<'s, Value>,
    pub(crate) values: CallbackValues<'s>,
}
impl<'s> FunctionCallbackArguments<'s> {
    pub fn get(&self, index: i32) -> Local<'s, Value> {
        let index = index as usize;
        match self.values {
            CallbackValues::Immediate(args) => args.get(index).copied().map(Local::immediate),
            CallbackValues::Rooted(args) => args.get(index).copied(),
        }
        .unwrap_or_else(|| Local::immediate(Raw::UNDEFINED))
    }
    pub fn length(&self) -> i32 {
        match self.values {
            CallbackValues::Immediate(args) => args.len() as i32,
            CallbackValues::Rooted(args) => args.len() as i32,
        }
    }
    pub fn this(&self) -> Local<'s, Value> {
        self.this
    }
}
pub struct ReturnValue<'s, T = Value>(pub(crate) &'s Cell<Local<'s, T>>);
impl<'s> ReturnValue<'s, Value> {
    pub fn set(&mut self, value: Local<'s, Value>) {
        self.0.set(value);
    }
    pub fn set_double(&mut self, value: f64) {
        self.set(Local::immediate(Raw::from_f64(value)));
    }
    pub fn set_uint32(&mut self, value: u32) {
        self.set_double(f64::from(value));
    }
    pub fn set_bool(&mut self, value: bool) {
        self.0.set(Local::immediate(Raw::from_bool(value)));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn catch_scopes_retain_only_escaping_locals() {
        crate::JsRuntime::new(crate::RuntimeLimits::default())
            .unwrap()
            .with_context(|s| {
                let handles = s.vm.roots.handles.len();
                let pins = s.vm.live_host_root_count();
                for i in 0..1_000 {
                    drop(s.catch_scope());
                    let escaped = {
                        let mut catch = s.catch_scope();
                        let value = catch.global().into();
                        catch.throw_exception(value);
                        value
                    };
                    assert_eq!(s.vm.roots.handles.len(), handles + i + 1);
                    assert_eq!(s.vm.live_host_root_count(), pins);
                    assert!(escaped.is_object());
                }
                Ok(())
            })
            .unwrap();
    }
}
