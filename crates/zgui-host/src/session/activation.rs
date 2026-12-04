//! Session-scoped coordinator for gesture-bound external `xdg_activation_v1` token minting.
//!
//! Enforces single-issuance per physical press, synchronous Wayland wire commit before
//! returning a JavaScript `Promise<string | null>`, a surface-independent 500 ms one-shot
//! timeout on `AppTimers`, fail-closed revocation under retained `SessionLockState` or staged
//! candidate mounts, and leak-free retirement without cancelling on component `onCleanup`.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    time::Duration,
};

use js_runtime::{JsResult, new_closure, register_teardown_hook, v8, v8_helpers};
use zgui::{
    platform::{ActivationToken, ActivationTokenSerial, PendingActivationToken},
    runtime::AppTimers,
    view::TimerId,
};

use super::Session;

pub(crate) const ACTIVATION_TOKEN_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const MAX_IN_FLIGHT_ACTIVATION_TOKENS: usize = 32;
const MAX_APP_ID_BYTES: usize = 256;

struct InFlightToken {
    resolve: v8::Global<v8::PromiseResolver>,
    pending: PendingActivationToken,
    timer: TimerId,
}

#[derive(Default)]
pub(crate) struct ActivationTokens {
    in_flight: RefCell<HashMap<ActivationTokenSerial, InFlightToken>>,
    ready: RefCell<VecDeque<(v8::Global<v8::PromiseResolver>, Option<String>)>>,
    timers: RefCell<Option<AppTimers>>,
}

impl ActivationTokens {
    pub(crate) fn new(timers: Option<AppTimers>) -> Self {
        Self {
            in_flight: RefCell::new(HashMap::new()),
            ready: RefCell::new(VecDeque::new()),
            timers: RefCell::new(timers),
        }
    }

    pub(crate) fn set_timers(&self, timers: AppTimers) {
        *self.timers.borrow_mut() = Some(timers);
    }

    #[must_use]
    pub(crate) fn has_ready(&self) -> bool {
        !self.ready.borrow().is_empty()
    }

    #[must_use]
    pub(crate) fn owns(&self, serial: ActivationTokenSerial) -> bool {
        self.in_flight.borrow().contains_key(&serial)
    }

    /// Cancels all in-flight Wayland token objects and timers and resolves their Promises to `null`
    /// on the next checkpoint (for instance when `SessionLockState` becomes retained).
    pub(crate) fn revoke_all_to_null(&self) -> bool {
        let drained: Vec<InFlightToken> = self
            .in_flight
            .borrow_mut()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        if drained.is_empty() {
            return false;
        }
        let timers = self.timers.borrow().clone();
        let mut ready = self.ready.borrow_mut();
        for entry in drained {
            if let Some(timers) = &timers {
                timers.cancel(entry.timer);
            }
            entry.pending.cancel();
            ready.push_back((entry.resolve, None));
        }
        true
    }

    /// Cancels pending Wayland requests and drops their V8 roots before isolate disposal.
    pub(crate) fn clear(&self) {
        let drained: Vec<InFlightToken> = self
            .in_flight
            .borrow_mut()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        let timers = self.timers.borrow().clone();
        for entry in drained {
            if let Some(timers) = &timers {
                timers.cancel(entry.timer);
            }
            entry.pending.cancel();
        }
        self.ready.borrow_mut().clear();
    }
}

fn parse_app_id<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Value>,
) -> JsResult<Option<String>> {
    if options.is_undefined() {
        return Ok(None);
    }
    let object = v8::Local::<v8::Object>::try_from(options)
        .ok()
        .filter(|_| !options.is_array() && !options.is_function())
        .ok_or_else(|| {
            v8_helpers::throw_type_error(s, "requestActivationToken options must be a plain object")
        })?;
    let raw = v8_helpers::get_prop(s, object, "appId")?;
    if raw.is_undefined() {
        return Ok(None);
    }
    let app_id = v8::Local::<v8::String>::try_from(raw).map_err(|_| {
        v8_helpers::throw_type_error(s, "requestActivationToken appId must be a string")
    })?;
    if app_id.length() > MAX_APP_ID_BYTES || app_id.utf8_length(s) > MAX_APP_ID_BYTES {
        return Err(v8_helpers::throw_type_error(
            s,
            "requestActivationToken appId exceeds 256 UTF-8 bytes",
        ));
    }
    let text = super::strict_v8_string(s, app_id)?;
    if text.chars().any(char::is_control) {
        return Err(v8_helpers::throw_type_error(
            s,
            "requestActivationToken appId must not contain control characters",
        ));
    }
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

impl Session {
    pub(crate) fn set_app_timers(&self, timers: AppTimers) {
        self.activation.set_timers(timers);
    }

    pub(crate) fn install_activation_api<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        shell_api: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        let teardown = weak.clone();
        register_teardown_hook(s, move || {
            if let Some(session) = teardown.upgrade() {
                session.activation.clear();
            }
        })?;
        let callback = new_closure(s, move |s, args, mut rv| {
            let Some(session) = weak.upgrade() else {
                v8_helpers::throw_reference_error(s, "native session is disposed");
                return;
            };
            if let Ok(promise) = session.request_activation_token_js(s, args.get(0)) {
                rv.set(promise.into());
            }
        })?;
        v8_helpers::set_method(s, shell_api, "requestActivationToken", callback)
    }

    fn request_activation_token_js<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Promise>> {
        let app_id = parse_app_id(s, options)?;
        let grant = self.bridges.take_active_gesture_grant();
        let resolve = v8_helpers::new_resolver(s)?;
        let promise = resolve.get_promise(s);
        let unavailable = |s: &mut v8::PinScope<'s, '_>| {
            let value = v8::null(s);
            v8_helpers::resolve(s, resolve, value.into())?;
            Ok(promise)
        };

        let allowed = self.mount_started.get()
            && !self.shutdown_started.get()
            && !self.staged.get()
            && !self.shell.cleanup_in_progress()
            && !self.shell.lock_is_retained()
            && !self.shell.has_lock_command()
            && self.dnd.active_count() == 0
            && self.activation.in_flight.borrow().len() < MAX_IN_FLIGHT_ACTIVATION_TOKENS;
        if !allowed {
            return unavailable(s);
        }

        let Some((document, grant)) = grant else {
            return unavailable(s);
        };
        let Some(region) = self.mount_region(document) else {
            return unavailable(s);
        };
        if region.is_lock_surface()
            || region.surface != grant.surface()
            || region.bridge.is_disposed()
        {
            return unavailable(s);
        }
        let Some(surface) = self.platform_surface(region.surface) else {
            return unavailable(s);
        };
        let timers = self.activation.timers.borrow().clone();
        let Some(timers) = timers else {
            return unavailable(s);
        };
        let Some(pending) = surface.request_activation_token(grant, app_id.as_deref()) else {
            return unavailable(s);
        };

        let serial = pending.serial();
        let weak = Rc::downgrade(self);
        let Some(timer) = timers.schedule(
            ACTIVATION_TOKEN_TIMEOUT,
            Rc::new(move || {
                if let Some(session) = weak.upgrade() {
                    session.timeout_activation_token(serial);
                }
            }),
        ) else {
            pending.cancel();
            return unavailable(s);
        };

        self.activation.in_flight.borrow_mut().insert(
            serial,
            InFlightToken {
                resolve: v8::Global::new(s, resolve),
                pending,
                timer,
            },
        );
        Ok(promise)
    }

    #[must_use]
    pub(crate) fn owns_activation_token(&self, serial: ActivationTokenSerial) -> bool {
        !self.shutdown_started.get() && self.activation.owns(serial)
    }

    pub(crate) fn finish_activation_token(
        &self,
        serial: ActivationTokenSerial,
        token: ActivationToken,
    ) {
        let Some(entry) = self.activation.in_flight.borrow_mut().remove(&serial) else {
            return;
        };
        if let Some(timers) = self.activation.timers.borrow().as_ref() {
            timers.cancel(entry.timer);
        }
        if self.shutdown_started.get() {
            entry.pending.cancel();
            return;
        }
        let value = if self.staged.get()
            || self.shell.lock_is_retained()
            || self.shell.has_lock_command()
        {
            None
        } else {
            Some(token.into_string())
        };
        self.activation
            .ready
            .borrow_mut()
            .push_back((entry.resolve, value));
        self.wake_owner();
    }

    pub(crate) fn timeout_activation_token(&self, serial: ActivationTokenSerial) {
        let Some(entry) = self.activation.in_flight.borrow_mut().remove(&serial) else {
            return;
        };
        entry.pending.cancel();
        if self.shutdown_started.get() {
            return;
        }
        self.activation
            .ready
            .borrow_mut()
            .push_back((entry.resolve, None));
        self.wake_owner();
    }

    pub(crate) fn settle_next_activation_token(
        &self,
        s: &mut v8::PinScope<'_, '_>,
    ) -> JsResult<()> {
        let ready = self.activation.ready.borrow_mut().pop_front();
        let Some((resolve, token)) = ready else {
            return Ok(());
        };
        let allowed =
            !self.staged.get() && !self.shell.lock_is_retained() && !self.shell.has_lock_command();
        let value = match token.filter(|_| allowed) {
            Some(text) => {
                self.work.remember_external_activation(&text);
                v8_helpers::alloc_string(s, &text)?.into()
            }
            None => v8::null(s).into(),
        };
        let resolve = v8::Local::new(s, &resolve);
        v8_helpers::resolve(s, resolve, value)
    }
}
