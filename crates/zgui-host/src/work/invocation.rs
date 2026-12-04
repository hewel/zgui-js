use super::{
    MAX_CALLBACKS, Mode, Work, expect_function, install_fn, owner, path_value, set_array_index,
    set_prop,
};
use crate::{
    assets::{AssetError, AssetSource, fixture::FixtureRuntime},
    instance::Inbox,
    invocation::{Activation, ActivationInfo},
};
use js_runtime::{
    JsResult, PendingException, new_closure, v8,
    v8_helpers::{alloc_string, throw_range_error},
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, sync::Arc};

#[derive(Clone, Default)]
pub(crate) struct Launch {
    pub initial: Option<Rc<ActivationInfo>>,
    pub token: Option<Rc<RefCell<Option<String>>>>,
    pub inbox: Option<Arc<Inbox>>,
}

pub(super) struct Invocations {
    launch: Launch,
    fixture: Option<Rc<FixtureRuntime>>,
    handlers: RefCell<BTreeMap<u64, v8::Global<v8::Function>>>,
}

impl Invocations {
    pub(super) fn new(assets: &AssetSource, launch: Launch) -> Self {
        Self {
            launch,
            fixture: match assets {
                AssetSource::Fixture(fixture) => Some(Rc::clone(fixture)),
                AssetSource::Live(_) => None,
            },
            handlers: RefCell::default(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.handlers.borrow().len()
    }
    pub(super) fn clear_v8_handles(&self) {
        self.handlers.borrow_mut().clear();
    }
    pub(super) fn pending(&self) -> usize {
        if let Some(fixture) = &self.fixture {
            fixture.pending_activations()
        } else {
            self.launch.inbox.as_ref().map_or(0, |inbox| inbox.len())
        }
    }
}

impl Work {
    pub(super) fn install_invocations<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getInitialActivation", move |s, _| {
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            if let Some(fixture) = &work.invocations.fixture {
                let id = work.id(s)?;
                work.trace_invocation(s, fixture, "getInitialActivation", id)?;
            }
            let info = work
                .invocations
                .fixture
                .as_ref()
                .and_then(|fixture| fixture.initial_activation())
                .or(work.invocations.launch.initial.as_deref());
            Ok(work.activation_value(s, info)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "onActivation", move |s, args| {
            let handler = expect_function(s, args.get(0))?;
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            if work.invocations.len() >= MAX_CALLBACKS {
                return Err(throw_range_error(s, "activation listener limit reached"));
            }
            let id = work.id(s)?;
            let weak = Rc::downgrade(&work);
            let stop = new_closure(s, move |_, _, _| {
                if let Some(work) = weak.upgrade() {
                    work.invocations.handlers.borrow_mut().remove(&id);
                }
            })?;
            if let Some(fixture) = &work.invocations.fixture {
                work.trace_invocation(s, fixture, "onActivation", id)?;
            }
            let handler = v8::Global::new(s, handler);
            work.invocations.handlers.borrow_mut().insert(id, handler);
            Ok(stop.into())
        })
    }

    fn trace_invocation(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        fixture: &FixtureRuntime,
        method: &'static str,
        id: u64,
    ) -> JsResult<()> {
        fixture
            .activation_call(self.generation, id, method)
            .map_err(|error| self.asset_error(s, AssetError::Contract(error)))
    }

    pub(crate) fn has_pending_invocations(&self) -> bool {
        self.mode.get() == Mode::Mounted && self.invocations.pending() != 0
    }

    pub(crate) fn next_invocation(&self) -> Option<Activation> {
        if self.mode.get() != Mode::Mounted {
            return None;
        }
        if let Some(fixture) = &self.invocations.fixture {
            fixture
                .take_activation()
                .map(|info| Activation { info, token: None })
        } else {
            self.invocations.launch.inbox.as_ref()?.pop()
        }
    }

    pub(crate) fn deliver_invocation<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        info: &ActivationInfo,
    ) -> JsResult<()> {
        let handlers = &self.invocations.handlers;
        let Some((&last, _)) = handlers.borrow().last_key_value() else {
            return Ok(());
        };
        let mut next = 0;
        // A callback may unsubscribe another callback or register a new one. Neither
        // a removed listener nor one added during delivery sees this invocation.
        loop {
            let Some((id, handler)) = handlers
                .borrow()
                .range(next..=last)
                .next()
                .map(|(&id, handler)| (id, v8::Local::new(s, handler)))
            else {
                return Ok(());
            };
            if let Some(fixture) = &self.invocations.fixture {
                fixture.activation_delivered(self.generation, id);
            }
            let activation = self.activation_value(s, Some(info))?;
            let receiver = v8::undefined(s);
            handler
                .call(s, receiver.into(), &[activation.into()])
                .ok_or(PendingException)?;
            if id == last {
                return Ok(());
            }
            next = id + 1;
        }
    }

    fn activation_value<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        info: Option<&ActivationInfo>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let value = v8::Object::new(s);
        let args = v8::Array::new(s, 0);
        if let Some(info) = info {
            for (index, arg) in (0..).zip(&info.args) {
                let arg = alloc_string(s, arg)?;
                set_array_index(s, args, index, arg.into())?;
            }
        }
        let paths = info.map_or(&[][..], |info| info.paths.as_slice());
        let cwd = path_value(s, info.and_then(|info| info.cwd.as_deref()))?;
        set_prop(s, value, "args", args.into())?;
        set_prop(s, value, "cwd", cwd)?;
        let entries = self.redeem_system_paths(s, paths)?;
        set_prop(s, value, "systemEntries", entries.into())?;
        Ok(value)
    }
}
