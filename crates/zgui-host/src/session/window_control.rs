//! Per-surface runtime window controls, reactive state snapshots, and synchronous close guards.
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    sync::Arc,
};

use js_runtime::{
    JsResult, PendingException, new_closure, register_teardown_hook, v8,
    v8::{Function, FunctionCallbackArguments, Global, Local, Object, PinScope, Value},
    v8_helpers::{
        alloc_string, set_method, set_prop, throw_range_error, throw_reference_error,
        throw_type_error,
    },
};
use zgui::platform::{Decorations, SurfaceId, WakeReason, Waker};

const MAX_TITLE_BYTES: usize = 4096;
const MAX_HANDLERS_PER_SESSION: usize = 64;

/// Platform-neutral state snapshot tracked for each toplevel window surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowState {
    pub(crate) title: String,
    pub(crate) fullscreen: bool,
    pub(crate) maximized: bool,
    pub(crate) minimized: bool,
    pub(crate) decorations: Decorations,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            title: String::new(),
            fullscreen: false,
            maximized: false,
            minimized: false,
            decorations: Decorations::Full,
        }
    }
}

/// Queued runtime window command to apply on the platform thread outside JS turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WindowCommand {
    SetTitle(String),
    SetFullscreen(bool),
    SetMaximized(bool),
    SetMinimized(bool),
    SetDecorations(Decorations),
    BeginMoveDrag,
    Close { force: bool },
}

type HandlerMap = HashMap<SurfaceId, Vec<(u64, Global<Function>)>>;

#[derive(Clone, Copy)]
enum HandlerKind {
    Close,
    State,
}

/// Holds per-surface window state, commands, reactive subscribers, and close-request guards.
/// Callback roots are cleared on retirement and by the isolate teardown hook.
pub(crate) struct WindowControls {
    states: RefCell<HashMap<SurfaceId, WindowState>>,
    commands: RefCell<Vec<(SurfaceId, WindowCommand)>>,
    close_handlers: RefCell<HandlerMap>,
    state_subscribers: RefCell<HandlerMap>,
    next_id: Cell<u64>,
    waker: Arc<dyn Waker>,
}

impl WindowControls {
    pub(crate) fn new(waker: Arc<dyn Waker>) -> Rc<Self> {
        Rc::new(Self {
            states: RefCell::new(HashMap::new()),
            commands: RefCell::new(Vec::new()),
            close_handlers: RefCell::new(HashMap::new()),
            state_subscribers: RefCell::new(HashMap::new()),
            next_id: Cell::new(1),
            waker,
        })
    }

    pub(super) fn install_teardown(self: &Rc<Self>, s: &mut PinScope<'_, '_>) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        register_teardown_hook(s, move || {
            if let Some(controls) = weak.upgrade() {
                controls.clear();
            }
        })
    }

    fn handlers(&self, kind: HandlerKind) -> &RefCell<HandlerMap> {
        match kind {
            HandlerKind::Close => &self.close_handlers,
            HandlerKind::State => &self.state_subscribers,
        }
    }

    pub(crate) fn seed_surface(&self, surface: SurfaceId, state: WindowState) {
        self.states.borrow_mut().insert(surface, state);
    }

    pub(crate) fn remove_surface(&self, surface: SurfaceId) {
        self.states.borrow_mut().remove(&surface);
        self.close_handlers.borrow_mut().remove(&surface);
        self.state_subscribers.borrow_mut().remove(&surface);
        self.commands.borrow_mut().retain(|(id, _)| *id != surface);
    }

    pub(crate) fn clear(&self) {
        self.states.borrow_mut().clear();
        self.commands.borrow_mut().clear();
        self.close_handlers.borrow_mut().clear();
        self.state_subscribers.borrow_mut().clear();
    }

    pub(crate) fn callback_count(&self) -> usize {
        let close: usize = self.close_handlers.borrow().values().map(Vec::len).sum();
        let state: usize = self.state_subscribers.borrow().values().map(Vec::len).sum();
        close + state
    }

    pub(crate) fn has_commands(&self) -> bool {
        !self.commands.borrow().is_empty()
    }

    pub(crate) fn take_commands(&self) -> Vec<(SurfaceId, WindowCommand)> {
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// Update platform-reported fullscreen/maximized/minimized flags and notify listeners if changed.
    pub(crate) fn sync_platform_flags(
        &self,
        s: &mut PinScope<'_, '_>,
        surface: SurfaceId,
        fullscreen: bool,
        maximized: bool,
        minimized: Option<bool>,
    ) -> JsResult<bool> {
        let updated = {
            let mut states = self.states.borrow_mut();
            let Some(state) = states.get_mut(&surface) else {
                return Ok(false);
            };
            let next_minimized = minimized.unwrap_or(state.minimized);
            if state.fullscreen == fullscreen
                && state.maximized == maximized
                && state.minimized == next_minimized
            {
                return Ok(false);
            }
            state.fullscreen = fullscreen;
            state.maximized = maximized;
            state.minimized = next_minimized;
            state.clone()
        };
        self.notify_subscribers(s, surface, &updated)?;
        Ok(true)
    }

    /// Invoke all registered `onCloseRequest` guards synchronously for `surface`.
    /// Returns `Ok(true)` if any guard called `event.preventDefault()`.
    pub(crate) fn dispatch_close_request(
        &self,
        s: &mut PinScope<'_, '_>,
        surface: SurfaceId,
    ) -> JsResult<bool> {
        let handlers = local_handlers(s, &self.close_handlers, surface);
        if handlers.is_empty() {
            return Ok(false);
        }
        let prevented = Rc::new(Cell::new(false));
        let event = Object::new(s);
        let flag = prevented.clone();
        let prevent_default = new_closure(s, move |_, _, _| flag.set(true))?;
        set_method(s, event, "preventDefault", prevent_default)?;
        let flag_read = prevented.clone();
        let getter = new_closure(s, move |_, _, mut rv| rv.set_bool(flag_read.get()))?;
        let key = alloc_string(s, "defaultPrevented")?;
        let mut descriptor =
            v8::PropertyDescriptor::new_from_get_set(getter.into(), v8::undefined(s).into());
        descriptor.set_enumerable(false);
        descriptor.set_configurable(false);
        if !event
            .define_property(s, key.into(), &descriptor)
            .ok_or(PendingException)?
        {
            return Err(throw_type_error(s, "cannot define defaultPrevented"));
        }
        let receiver = v8::undefined(s).into();
        for handler in handlers {
            handler
                .call(s, receiver, &[event.into()])
                .ok_or(PendingException)?;
        }
        Ok(prevented.get())
    }

    fn next_handler_id(&self, s: &mut PinScope<'_, '_>) -> JsResult<u64> {
        let id = self.next_id.get();
        let next = id
            .checked_add(1)
            .ok_or_else(|| throw_range_error(s, "window handler identifiers exhausted"))?;
        self.next_id.set(next);
        Ok(id)
    }

    fn push_command(&self, surface: SurfaceId, command: WindowCommand) {
        self.commands.borrow_mut().push((surface, command));
        self.waker.wake(WakeReason::AppWork);
    }

    fn notify_subscribers(
        &self,
        s: &mut PinScope<'_, '_>,
        surface: SurfaceId,
        state: &WindowState,
    ) -> JsResult<()> {
        let subscribers = local_handlers(s, &self.state_subscribers, surface);
        let receiver = v8::undefined(s).into();
        for subscriber in subscribers {
            let obj = state_to_js(s, state)?;
            subscriber
                .call(s, receiver, &[obj.into()])
                .ok_or(PendingException)?;
        }
        Ok(())
    }

    fn set_state<T: Clone + PartialEq>(
        &self,
        s: &mut PinScope<'_, '_>,
        surface: SurfaceId,
        field: impl FnOnce(&mut WindowState) -> &mut T,
        value: T,
        command: impl FnOnce(T) -> WindowCommand,
    ) -> JsResult<()> {
        let updated = {
            let mut states = self.states.borrow_mut();
            let state = states.entry(surface).or_default();
            let slot = field(state);
            if *slot == value {
                None
            } else {
                *slot = value.clone();
                Some(state.clone())
            }
        };
        self.push_command(surface, command(value));
        if let Some(state) = updated {
            self.notify_subscribers(s, surface, &state)?;
        }
        Ok(())
    }

    /// Attach per-region window control methods onto a region's `__zgui` bridge object.
    pub(crate) fn install_region_window_api<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        api: Local<'s, Object>,
        surface: SurfaceId,
        is_window: bool,
    ) -> JsResult<()> {
        let installer = WindowApi {
            owner: Rc::downgrade(self),
            is_window,
        };
        installer.method(s, api, "setWindowTitle", move |s, controls, args| {
            let title = Local::<v8::String>::try_from(args.get(0))
                .map_err(|_| throw_type_error(s, "window title must be a string"))?;
            if title.length() > MAX_TITLE_BYTES || title.utf8_length(s) > MAX_TITLE_BYTES {
                return Err(throw_range_error(
                    s,
                    "window title exceeds 4096 UTF-8 bytes",
                ));
            }
            let title = super::strict_v8_string(s, title)?;
            controls.set_state(
                s,
                surface,
                |state| &mut state.title,
                title,
                WindowCommand::SetTitle,
            )?;
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "setWindowFullscreen", move |s, controls, args| {
            let value = expect_bool(s, args.get(0), "fullscreen must be a boolean")?;
            controls.set_state(
                s,
                surface,
                |state| &mut state.fullscreen,
                value,
                WindowCommand::SetFullscreen,
            )?;
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "setWindowMaximized", move |s, controls, args| {
            let value = expect_bool(s, args.get(0), "maximized must be a boolean")?;
            controls.set_state(
                s,
                surface,
                |state| &mut state.maximized,
                value,
                WindowCommand::SetMaximized,
            )?;
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "setWindowMinimized", move |s, controls, args| {
            let value = expect_bool(s, args.get(0), "minimized must be a boolean")?;
            controls.set_state(
                s,
                surface,
                |state| &mut state.minimized,
                value,
                WindowCommand::SetMinimized,
            )?;
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "setWindowDecorations", move |s, controls, args| {
            let value = Local::<v8::String>::try_from(args.get(0))
                .map_err(|_| throw_type_error(s, "window decorations must be a string"))?;
            let raw = value.to_rust_string_lossy(s);
            let decorations = parse_decorations(s, &raw)?;
            controls.set_state(
                s,
                surface,
                |state| &mut state.decorations,
                decorations,
                WindowCommand::SetDecorations,
            )?;
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "beginWindowMoveDrag", move |s, controls, _| {
            controls.push_command(surface, WindowCommand::BeginMoveDrag);
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "closeWindow", move |s, controls, args| {
            let force = args.get(0);
            let force = if force.is_null_or_undefined() {
                false
            } else {
                expect_bool(s, force, "closeWindow force option must be a boolean")?
            };
            controls.push_command(surface, WindowCommand::Close { force });
            Ok(v8::undefined(s).into())
        })?;
        installer.method(s, api, "getWindowState", move |s, controls, _| {
            let snapshot = controls
                .states
                .borrow()
                .get(&surface)
                .cloned()
                .unwrap_or_default();
            Ok(state_to_js(s, &snapshot)?.into())
        })?;
        for (name, kind) in [
            ("subscribeWindowState", HandlerKind::State),
            ("onCloseRequest", HandlerKind::Close),
        ] {
            let weak = installer.owner.clone();
            installer.method(s, api, name, move |s, controls, args| {
                let callback = Local::<Function>::try_from(args.get(0))
                    .map_err(|_| throw_type_error(s, "window handler must be a function"))?;
                if controls.callback_count() >= MAX_HANDLERS_PER_SESSION {
                    return Err(throw_range_error(s, "window handler limit reached"));
                }
                let id = controls.next_handler_id(s)?;
                let weak = weak.clone();
                let unsubscribe = new_closure(s, move |_, _, _| {
                    if let Some(controls) = weak.upgrade()
                        && let Some(list) = controls.handlers(kind).borrow_mut().get_mut(&surface)
                    {
                        list.retain(|(entry_id, _)| *entry_id != id);
                    }
                })?;
                let callback = Global::new(s, callback);
                controls
                    .handlers(kind)
                    .borrow_mut()
                    .entry(surface)
                    .or_default()
                    .push((id, callback));
                Ok(unsubscribe.into())
            })?;
        }
        Ok(())
    }
}

struct WindowApi {
    owner: Weak<WindowControls>,
    is_window: bool,
}

impl WindowApi {
    fn method<'s>(
        &self,
        s: &mut PinScope<'s, '_>,
        api: Local<'s, Object>,
        name: &str,
        f: impl for<'a, 'i> Fn(
            &mut PinScope<'a, 'i>,
            &WindowControls,
            FunctionCallbackArguments<'a>,
        ) -> JsResult<Local<'a, Value>>
        + 'static,
    ) -> JsResult<()> {
        let weak = self.owner.clone();
        let is_window = self.is_window;
        let callback = new_closure(s, move |s, args, mut rv| {
            if !is_window {
                throw_type_error(
                    s,
                    "window controls are only available inside a toplevel window",
                );
                return;
            }
            let Some(controls) = weak.upgrade() else {
                throw_reference_error(s, "native session no longer exists");
                return;
            };
            if let Ok(value) = f(s, &controls, args) {
                rv.set(value);
            }
        })?;
        callback.set_name(alloc_string(s, name)?);
        set_method(s, api, name, callback)
    }
}

fn local_handlers<'s>(
    s: &mut PinScope<'s, '_>,
    handlers: &RefCell<HandlerMap>,
    surface: SurfaceId,
) -> Vec<Local<'s, Function>> {
    handlers
        .borrow()
        .get(&surface)
        .map_or_else(Vec::new, |list| {
            list.iter()
                .map(|(_, callback)| Local::new(s, callback))
                .collect()
        })
}

fn expect_bool(s: &mut PinScope<'_, '_>, value: Local<'_, Value>, message: &str) -> JsResult<bool> {
    if !value.is_boolean() {
        return Err(throw_type_error(s, message));
    }
    Ok(value.is_true())
}

pub(crate) fn decorations_str(decorations: Decorations) -> &'static str {
    match decorations {
        Decorations::Full => "full",
        Decorations::None => "none",
        Decorations::NoTitleBar => "no-title-bar",
        _ => "full",
    }
}

fn parse_decorations(s: &mut PinScope<'_, '_>, raw: &str) -> JsResult<Decorations> {
    match raw {
        "full" => Ok(Decorations::Full),
        "none" => Ok(Decorations::None),
        "no-title-bar" => Ok(Decorations::NoTitleBar),
        _ => Err(throw_type_error(s, "invalid window decorations")),
    }
}

fn state_to_js<'s>(s: &mut PinScope<'s, '_>, state: &WindowState) -> JsResult<Local<'s, Object>> {
    let obj = Object::new(s);
    let title = alloc_string(s, &state.title)?;
    set_prop(s, obj, "title", title.into())?;
    for (name, flag) in [
        ("fullscreen", state.fullscreen),
        ("maximized", state.maximized),
        ("minimized", state.minimized),
    ] {
        let value = v8::Boolean::new(s, flag);
        set_prop(s, obj, name, value.into())?;
    }
    let decorations = alloc_string(s, decorations_str(state.decorations))?;
    set_prop(s, obj, "decorations", decorations.into())?;
    Ok(obj)
}
