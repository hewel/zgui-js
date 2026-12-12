use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use ibex_value::{HeapPtr32, Value as Raw};

use crate::{
    helpers::{
        JsResult, PendingException, get_prop, new_closure, new_resolver, reject, resolve,
        throw_error,
    },
    js::{
        self, Function, Global, Local, Object, Promise, PromiseResolver, PromiseState, Scope, Value,
    },
};

use super::{Module, ModuleId, attach, namespace};

pub(super) fn evaluate<'s>(s: &mut Scope<'s, '_>, root: ModuleId) -> JsResult<Local<'s, Promise>> {
    let linked = s.state.modules.borrow().modules[root.0].clone();
    if let Some(existing) = linked.evaluation.borrow().as_ref() {
        return Ok(Local::new(s, existing).get_promise(s));
    }
    let plan = {
        let registry = s.state.modules.borrow();
        Plan::visit(root, &registry.modules)
    };
    let mut bodies = HashMap::with_capacity(plan.order.len());
    for &id in &plan.order {
        let child = &mut s.child();
        let resolver = new_resolver(child)?;
        let promise = resolver.get_promise(child);
        promise.mark_as_handled(child);
        bodies.insert(id, Global::new(child, resolver));
    }
    // Publish a whole strongly connected component's completion before running any body.
    // Importing a cycle member during evaluation observes the cycle's completion, not a
    // partially initialized namespace.
    {
        let registry = s.state.modules.borrow();
        for (&id, &leader) in &plan.leaders {
            *registry.modules[id.0].evaluation.borrow_mut() = Some(bodies[&leader].clone());
        }
    }
    for (index, &id) in plan.order.iter().enumerate() {
        let child = &mut s.child();
        let (driver, dependencies, async_body) = {
            let registry = child.state.modules.borrow();
            let module = &registry.modules[id.0];
            let dependencies = plan.dependencies[&id]
                .iter()
                .map(|dep| {
                    if plan.leaders.get(dep) == plan.leaders.get(&id) {
                        bodies[dep].clone()
                    } else {
                        registry.modules[dep.0]
                            .evaluation
                            .borrow()
                            .as_ref()
                            .expect("dependency evaluation was registered before its importer")
                            .clone()
                    }
                })
                .collect::<Vec<_>>();
            (
                module
                    .driver
                    .borrow_mut()
                    .take()
                    .expect("linked module has an unevaluated body"),
                dependencies,
                module.metadata.has_top_level_await,
            )
        };
        let task = Task {
            driver,
            resolver: bodies[&id].clone(),
        };
        let body_started = run_after_dependencies(child, task, &dependencies)?;
        let promise = Local::new(child, &bodies[&id]).get_promise(child);
        if promise.state(child) == PromiseState::Rejected && (!async_body || !body_started) {
            let reason = promise.result(child);
            plan.abort(child, &bodies, index, reason)?;
            break;
        }
    }
    Ok(Local::new(s, &bodies[&root]).get_promise(s))
}

struct Plan {
    order: Vec<ModuleId>,
    dependencies: HashMap<ModuleId, Vec<ModuleId>>,
    leaders: HashMap<ModuleId, ModuleId>,
    parents: HashMap<ModuleId, ModuleId>,
}

impl Plan {
    fn visit(root: ModuleId, modules: &[Rc<Module>]) -> Self {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Visit {
            Active,
            Complete,
        }
        let mut seen = HashMap::from([(root, Visit::Active)]);
        let mut stack = vec![(root, 0)];
        let mut order = Vec::new();
        let mut reverse = HashMap::<ModuleId, Vec<ModuleId>>::new();
        let mut dependencies = HashMap::<ModuleId, Vec<ModuleId>>::from([(root, Vec::new())]);
        let mut parents = HashMap::new();
        // Walk in source order without using the native call stack for unbounded graphs.
        while let Some((id, index)) = stack.last_mut() {
            let id = *id;
            let Some(&dep) = modules[id.0].dependencies.get(*index) else {
                stack.pop();
                seen.insert(id, Visit::Complete);
                order.push(id);
                continue;
            };
            *index += 1;
            if modules[dep.0].evaluation.borrow().is_some() {
                dependencies
                    .get_mut(&id)
                    .expect("active node has dependencies")
                    .push(dep);
                continue;
            }
            reverse.entry(dep).or_default().push(id);
            let visit = seen.get(&dep).copied();
            if visit != Some(Visit::Active) {
                dependencies
                    .get_mut(&id)
                    .expect("active node has dependencies")
                    .push(dep);
            }
            if visit.is_none() {
                seen.insert(dep, Visit::Active);
                dependencies.insert(dep, Vec::new());
                parents.insert(dep, id);
                stack.push((dep, 0));
            }
        }
        // Reverse finish order on the transposed graph picks the entry of each cycle.
        let mut leaders = HashMap::with_capacity(order.len());
        let mut work = Vec::new();
        for &leader in order.iter().rev() {
            work.push(leader);
            while let Some(id) = work.pop() {
                if let std::collections::hash_map::Entry::Vacant(slot) = leaders.entry(id) {
                    slot.insert(leader);
                    work.extend(reverse.get(&id).into_iter().flatten().copied());
                }
            }
        }
        Self {
            order,
            dependencies,
            leaders,
            parents,
        }
    }

    fn abort(
        &self,
        s: &mut Scope<'_, '_>,
        bodies: &HashMap<ModuleId, Global<PromiseResolver>>,
        stopped: usize,
        reason: Local<'_, Value>,
    ) -> JsResult<()> {
        // A synchronous error unwinds the active evaluation path. Unvisited siblings
        // never ran and remain available to be evaluated by a later import.
        let mut active = HashSet::new();
        let mut affected_cycles = HashSet::new();
        let mut frame = Some(self.order[stopped]);
        while let Some(id) = frame {
            active.insert(id);
            affected_cycles.insert(self.leaders[&id]);
            frame = self.parents.get(&id).copied();
        }
        for (index, &id) in self.order.iter().enumerate() {
            if index > stopped && !active.contains(&id) {
                *s.state.modules.borrow().modules[id.0]
                    .evaluation
                    .borrow_mut() = None;
            } else if affected_cycles.contains(&self.leaders[&id]) {
                let child = &mut s.child();
                let resolver = Local::new(child, &bodies[&id]);
                if resolver.get_promise(child).state(child) == PromiseState::Pending {
                    reject(child, resolver, reason)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Task {
    driver: Global<Function>,
    resolver: Global<PromiseResolver>,
}

fn run_after_dependencies(
    s: &mut Scope<'_, '_>,
    task: Task,
    dependencies: &[Global<PromiseResolver>],
) -> JsResult<bool> {
    let mut pending = Vec::new();
    for dep in dependencies {
        let promise = Local::new(s, dep).get_promise(s);
        match promise.state(s) {
            PromiseState::Fulfilled => (),
            PromiseState::Rejected => {
                let reason = promise.result(s);
                let resolver = Local::new(s, &task.resolver);
                reject(s, resolver, reason)?;
                return Ok(false);
            }
            PromiseState::Pending => pending.push(promise),
        }
    }
    if pending.is_empty() {
        let undef = js::undefined(s).into();
        advance(s, &task, undef, false)?;
        return Ok(true);
    }
    let remaining = Rc::new(Cell::new(pending.len()));
    let fulfilled = new_closure(s, {
        let remaining = remaining.clone();
        let task = task.clone();
        move |s, _, _| {
            let n = remaining.get();
            if n != 0 {
                remaining.set(n - 1);
                if n == 1 {
                    let undef = js::undefined(s).into();
                    let _ = advance(s, &task, undef, false);
                }
            }
        }
    })?;
    let rejected = new_closure(s, move |s, args, _| {
        if remaining.replace(0) != 0 {
            let resolver = Local::new(s, &task.resolver);
            let _ = reject(s, resolver, args.get(0));
        }
    })?;
    for p in pending {
        attach(s, p, fulfilled, rejected)?;
    }
    Ok(false)
}

fn advance(
    s: &mut Scope<'_, '_>,
    task: &Task,
    arg: Local<'_, Value>,
    throwing: bool,
) -> JsResult<()> {
    let failure = {
        let tc = &mut s.catch_scope();
        match step(tc, task, arg, throwing) {
            Ok(()) => return Ok(()),
            Err(_) if tc.has_terminated() => {
                tc.rethrow();
                return Err(PendingException);
            }
            Err(_) => tc.exception().ok_or(PendingException)?,
        }
    };
    let resolver = Local::new(s, &task.resolver);
    reject(s, resolver, failure)
}

fn step(s: &mut Scope<'_, '_>, task: &Task, arg: Local<'_, Value>, throwing: bool) -> JsResult<()> {
    let mode = Raw::from_i32(i32::from(throwing));
    let driver = task.driver.raw(s);
    let arg = arg.raw(s);
    let result = s.vm.call_value(driver, Raw::UNDEFINED, &[arg, mode]);
    let result = s.result(result)?;
    let result = Local::<Object>::try_from(result)
        .map_err(|_| throw_error(s, "module body did not return an Ibex continuation record"))?;
    if get_prop(s, result, "done")?.is_true() {
        let resolver = Local::new(s, &task.resolver);
        let undef = js::undefined(s).into();
        return resolve(s, resolver, undef);
    }
    let awaited = get_prop(s, result, "value")?;
    let fulfilled = new_closure(s, {
        let task = task.clone();
        move |s, args, _| {
            let _ = advance(s, &task, args.get(0), false);
        }
    })?;
    let rejected = new_closure(s, {
        let task = task.clone();
        move |s, args, _| {
            let _ = advance(s, &task, args.get(0), true);
        }
    })?;
    let args = [awaited.raw(s), fulfilled.raw(s), rejected.raw(s)];
    let result = ibex_vm::promise_es2024::builtin_await_promise_then(s.vm, &args);
    s.result(result).map(|_| ())
}

pub(super) fn evaluate_import<'s>(
    s: &mut Scope<'s, '_>,
    module: ModuleId,
) -> JsResult<Local<'s, Value>> {
    let evaluated = evaluate(s, module)?;
    match evaluated.state(s) {
        PromiseState::Fulfilled => Ok(namespace(s, module)?.into()),
        PromiseState::Rejected => {
            let reason = evaluated.result(s);
            s.throw_exception(reason);
            Err(PendingException)
        }
        PromiseState::Pending => {
            let namespace = namespace(s, module)?;
            let namespace = Global::new(s, namespace);
            let fulfilled = new_closure(s, move |s, _, mut out| {
                let namespace = Local::new(s, &namespace);
                out.set(namespace.into());
            })?;
            let child = new_resolver(s)?.get_promise(s);
            let promise = evaluated
                .raw(s)
                .as_ptr()
                .expect("evaluation promise is an object");
            let fulfilled = fulfilled.raw(s);
            let child_ptr: HeapPtr32 = child.raw(s).as_ptr().expect("import promise is an object");
            ibex_vm::promise::perform_promise_then(
                s.vm,
                promise,
                fulfilled,
                Raw::UNDEFINED,
                child_ptr,
            )
            .map_err(|_| s.oom())?;
            Ok(child.into())
        }
    }
}
