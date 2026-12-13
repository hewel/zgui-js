use std::{
    any::Any,
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
};

use ibex_vm::{HostRoot, Vm};

use crate::{
    RuntimeLimits,
    brands::BrandEntry,
    callbacks::{Callback, dispatch},
    modules::ModuleRegistry,
    panic_boundary::catch_and_absorb,
};

/// State belongs to a single VM. No RefCell borrow may span a call into JS.
pub(crate) struct State {
    pub limits: RuntimeLimits,
    pub modules: RefCell<ModuleRegistry>,
    pub terminated: Cell<bool>,
    pub code_budget_exceeded: Cell<bool>,
    pub callback_fault: Cell<bool>,
    pub releases: Rc<RefCell<Vec<HostRoot>>>,
    pub dispatcher: Cell<u16>,
    pub callbacks: RefCell<Arena<Callback>>,
    pub brands: RefCell<Arena<BrandEntry>>,
    pub slots: Slots,
    pub teardown_hooks: RefCell<Vec<Box<dyn FnOnce()>>>,
}

impl State {
    pub fn new(limits: RuntimeLimits) -> Self {
        Self {
            limits,
            modules: RefCell::default(),
            terminated: Cell::default(),
            code_budget_exceeded: Cell::default(),
            callback_fault: Cell::default(),
            releases: Rc::default(),
            dispatcher: Cell::default(),
            callbacks: RefCell::default(),
            brands: RefCell::default(),
            slots: Slots::default(),
            teardown_hooks: RefCell::default(),
        }
    }

    pub fn install(self: &Rc<Self>, vm: &mut Vm) {
        self.dispatcher
            .set(ibex_vm::register_external_native(vm, dispatch));
        vm.host_seam_registry = Some(Box::new(Rc::downgrade(self)));
        if self.limits.allow_eval {
            vm.eval_compiler = Some(|vm, source| crate::js::run_script(vm, source, "<eval>"));
        }
    }

    pub fn take_callback_fault(&self) -> bool {
        self.callback_fault.replace(false)
    }

    pub fn flush_releases(&self, vm: &mut Vm) {
        for root in self.releases.borrow_mut().drain(..) {
            vm.unpin_host_root(root);
        }
    }

    pub fn sweep(&self, vm: &mut Vm) {
        self.callbacks.borrow_mut().sweep(vm);
        self.brands.borrow_mut().sweep(vm);
        self.flush_releases(vm);
    }

    pub fn teardown(&self, vm: &mut Vm) {
        for hook in self.teardown_hooks.take().into_iter().rev() {
            catch_and_absorb(hook);
        }
        self.callbacks.borrow_mut().clear(vm);
        self.brands.borrow_mut().clear(vm);
        self.flush_releases(vm);
        vm.host_seam_registry = None;
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // Slots may hold provider-owned resources. Release each one (including
        // panicking destructors) before retiring the active provider.
        drop(std::mem::take(&mut self.slots));
        let modules = self.modules.take();
        catch_and_absorb(|| drop(modules));
    }
}

/// There are only a handful of typed host registries. Append-only slots let a
/// reentrant call install another registry without invalidating a borrowed one.
#[derive(Default)]
pub(crate) struct Slots(OnceCell<(Box<dyn Any>, Box<Slots>)>);

impl Slots {
    pub fn get<T: 'static>(&self) -> Option<&T> {
        let (value, next) = self.0.get()?;
        value.downcast_ref().or_else(|| next.get())
    }

    pub fn insert<T: 'static>(&self, value: T) {
        if let Some((_, next)) = self.0.get() {
            return next.insert(value);
        }
        self.0
            .set((Box::new(value), Box::default()))
            .unwrap_or_else(|_| unreachable!());
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        if let Some((value, next)) = self.0.take() {
            drop(next);
            catch_and_absorb(|| drop(value));
        }
    }
}

// A pin holds the WeakRef cell, never its target. Ibex relocates both the cell
// and its surviving target during collection, so offsets cannot be map keys.
struct Entry<T> {
    weak: HostRoot,
    item: T,
}

pub(crate) const SWEEP_BUDGET: usize = 256;

pub(crate) struct Arena<T> {
    entries: Vec<Option<Entry<T>>>,
    free: Vec<usize>,
    epoch: u64,
    cursor: usize,
    allocations: usize,
    active: usize,
    high_water: usize,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            free: Vec::new(),
            epoch: 0,
            cursor: 0,
            allocations: 0,
            active: 0,
            high_water: 0,
        }
    }
}

impl<T> Arena<T> {
    pub fn next(&mut self, vm: &mut Vm) -> usize {
        self.allocations += 1;
        if self.allocations.is_multiple_of(SWEEP_BUDGET) {
            self.sweep(vm);
        }
        self.free.last().copied().unwrap_or(self.entries.len())
    }

    pub fn insert(&mut self, index: usize, weak: HostRoot, item: T) {
        let entry = Some(Entry { weak, item });
        if index == self.entries.len() {
            self.entries.push(entry);
        } else {
            assert_eq!(self.free.pop(), Some(index));
            self.entries[index] = entry;
        }
        self.active += 1;
        self.high_water = self.high_water.max(self.active);
    }

    pub fn get(&self, id: usize) -> Option<&T> {
        self.entries.get(id)?.as_ref().map(|entry| &entry.item)
    }

    pub fn target(&self, vm: &Vm, id: usize) -> Option<ibex_value::Value> {
        let root = &self.entries.get(id)?.as_ref()?.weak;
        vm.deref_weak_ref(vm.read_host_root(root)?)
    }

    pub fn remove(&mut self, vm: &mut Vm, id: usize) {
        if let Some(entry) = self.entries[id].take() {
            self.active -= 1;
            self.free.push(id);
            vm.unpin_host_root(entry.weak);
            catch_and_absorb(|| drop(entry.item));
        }
    }

    fn sweep(&mut self, vm: &mut Vm) {
        let epoch = vm.heap.major_gcs;
        if self.cursor == 0 {
            if self.epoch == epoch {
                return;
            }
            self.epoch = epoch;
        }
        let end = (self.cursor + SWEEP_BUDGET).min(self.entries.len());
        self.sweep_until(vm, end);
    }

    pub fn sweep_all(&mut self, vm: &mut Vm) {
        self.epoch = vm.heap.major_gcs;
        self.cursor = 0;
        self.sweep_until(vm, self.entries.len());
    }

    fn sweep_until(&mut self, vm: &mut Vm, end: usize) {
        for i in self.cursor..end {
            if self.target(vm, i).is_none() {
                self.remove(vm, i);
            }
        }
        self.cursor = if end == self.entries.len() { 0 } else { end };
    }

    fn clear(&mut self, vm: &mut Vm) {
        for i in 0..self.entries.len() {
            self.remove(vm, i);
        }
    }
}

impl Arena<Callback> {
    pub fn metrics(&self) -> crate::CallbackMetrics {
        crate::CallbackMetrics {
            active: self.active,
            allocated: self.entries.len(),
            free: self.free.len(),
            high_water: self.high_water,
            limit: crate::callbacks::CALLBACK_LIMIT,
        }
    }
}
