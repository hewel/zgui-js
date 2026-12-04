//! Session-owned external endpoints and their bounded Bridge-turn deliveries.
use super::fs::{CommandFdBatch, HandoffBatch, parse_array, throw_file_error};
use super::{
    Mode, Work,
    coordinator::{ClockTag, ImagePool, PromiseSlot, SlotSpec},
    expect_array, expect_bool, expect_object, install_fn, owner, path_value, service_error,
    set_array_index, set_method, set_prop, throw_service_error,
};
use crate::{
    assets::{
        AssetError, AssetSource,
        fixture::{DescriptorHandoff, ExternalDelivery, FixtureRuntime},
    },
    package::Package,
};
use host_services::{
    ServiceError, command,
    control::{Inbound, MAX_REPLY_BYTES},
    fs::DescriptorRole,
    unix_socket::{self, Framing},
};
use js_runtime::{
    JsResult, PendingException, new_closure, v8,
    v8_helpers::{alloc_string, get_prop, throw_range_error, throw_type_error},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    ops::Bound::{Excluded, Unbounded},
    os::unix::net::SocketAddr,
    rc::Rc,
    sync::Arc,
};

const MAX_SOCKETS: usize = 16;
const MAX_PROCESSES: usize = 32;
const MAX_CONTROL_QUEUE: usize = 16;
const MAX_COMMAND_ARGS: u32 = 64;
const MAX_ARG_BYTES: usize = 64 * 1024;
const MAX_PROGRAM_BYTES: usize = 4096;

type Callback = v8::Global<v8::Function>;

enum Endpoint<T> {
    Live(T),
    Fixture,
}

enum CommandCallbacks {
    Buffered(PromiseSlot),
    Streaming {
        stdout: Option<Callback>,
        stderr: Option<Callback>,
        exit: Option<Callback>,
        error: Option<Callback>,
    },
}

enum Registration {
    Socket {
        endpoint: Endpoint<unix_socket::Socket>,
        framing: Framing,
        can_handoff: bool,
        message: Option<Callback>,
        image: Option<Callback>,
        raw_image: Option<Callback>,
        frame_stream: Option<Callback>,
        close: Option<Callback>,
    },
    Command {
        endpoint: Endpoint<command::Process>,
        callbacks: CommandCallbacks,
    },
    Control(Option<Callback>),
}

/// One delivery selected on the owner thread for the next external service turn.
pub(crate) enum Event {
    Socket(u64, unix_socket::Event),
    Frame(u64, crate::frame_stream::SyntheticFrame),
    Command(u64, command::Event),
    LiveControl(u64, Inbound),
    FixtureControl {
        listener: u64,
        request: u64,
        args: Vec<String>,
    },
}

impl Event {
    fn registration(&self) -> u64 {
        match self {
            Self::Socket(id, _)
            | Self::Frame(id, _)
            | Self::Command(id, _)
            | Self::LiveControl(id, _) => *id,
            Self::FixtureControl { listener, .. } => *listener,
        }
    }
}

/// Registrations that still own an endpoint or a control handler.
#[derive(Default)]
pub(crate) struct Counts {
    /// Unix socket connections.
    pub(crate) sockets: usize,
    /// Running command groups.
    pub(crate) processes: usize,
    /// Registered inbound control handlers.
    pub(crate) listeners: usize,
}

pub(super) struct External {
    package: Option<Rc<Package>>,
    capabilities: Arc<crate::package::Capabilities>,
    fixture: Option<Rc<FixtureRuntime>>,
    registrations: RefCell<BTreeMap<u64, Registration>>,
    cursor: Cell<u64>,
    ready: RefCell<Option<Event>>,
    control: RefCell<VecDeque<(u64, Inbound)>>,
}

impl External {
    pub(super) fn new(
        package: Option<Rc<Package>>,
        capabilities: Arc<crate::package::Capabilities>,
        source: &AssetSource,
    ) -> Self {
        Self {
            package,
            capabilities,
            fixture: match source {
                AssetSource::Fixture(fixture) => Some(fixture.clone()),
                AssetSource::Live(_) => None,
            },
            registrations: RefCell::new(BTreeMap::new()),
            cursor: Cell::new(0),
            ready: RefCell::new(None),
            control: RefCell::new(VecDeque::new()),
        }
    }

    fn listener(&self) -> Option<u64> {
        self.registrations
            .borrow()
            .iter()
            .find_map(|(&id, registration)| {
                matches!(registration, Registration::Control(Some(_))).then_some(id)
            })
    }

    fn take(&self, generation: u64) -> Option<Event> {
        if let Some(fixture) = &self.fixture {
            return fixture
                .take_external(generation)
                .map(|delivery| match delivery {
                    ExternalDelivery::Socket(id, event) => Event::Socket(id, event),
                    ExternalDelivery::Frame(id, frame) => Event::Frame(id, frame),
                    ExternalDelivery::Command(id, event) => Event::Command(id, event),
                    ExternalDelivery::Control {
                        listener,
                        request,
                        args,
                    } => Event::FixtureControl {
                        listener,
                        request,
                        args,
                    },
                });
        }
        let slots = self.registrations.borrow();
        let cursor = self.cursor.get();
        for (&id, registration) in slots
            .range((Excluded(cursor), Unbounded))
            .chain(slots.range(..=cursor))
        {
            let event = match registration {
                Registration::Socket {
                    endpoint: Endpoint::Live(socket),
                    ..
                } => socket.try_recv().map(|event| Event::Socket(id, event)),
                Registration::Command {
                    endpoint: Endpoint::Live(process),
                    ..
                } => process.try_recv().map(|event| Event::Command(id, event)),
                Registration::Control(Some(_)) => self
                    .control
                    .borrow_mut()
                    .pop_front()
                    .map(|(id, inbound)| Event::LiveControl(id, inbound)),
                _ => None,
            };
            if event.is_some() {
                self.cursor.set(id);
                return event;
            }
        }
        None
    }

    pub(super) fn pending_count(&self, generation: u64) -> usize {
        usize::from(self.ready.borrow().is_some())
            + self.control.borrow().len()
            + self
                .fixture
                .as_ref()
                .map_or(0, |fixture| fixture.pending_external_deliveries(generation))
    }

    pub(super) fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for registration in self.registrations.borrow().values() {
            match registration {
                Registration::Socket {
                    endpoint: Endpoint::Live(socket),
                    ..
                } if !socket.is_active() => {}
                Registration::Command {
                    endpoint: Endpoint::Live(process),
                    ..
                } if !process.is_active() => {}
                Registration::Socket { .. } => counts.sockets += 1,
                Registration::Command { .. } => counts.processes += 1,
                Registration::Control(_) => counts.listeners += 1,
            }
        }
        counts
    }

    fn cancel(&self, id: u64) -> Option<Registration> {
        let registration = self.registrations.borrow_mut().remove(&id)?;
        if let Some(fixture) = &self.fixture {
            fixture.external_cancel(id);
        }
        if matches!(registration, Registration::Control(_)) {
            for (_, inbound) in self.control.borrow_mut().drain(..) {
                inbound.reply(Err("control handler unsubscribed".into()));
            }
        }
        let mut ready = self.ready.borrow_mut();
        if ready
            .as_ref()
            .is_some_and(|event| event.registration() == id)
            && let Some(Event::LiveControl(_, inbound)) = ready.take()
        {
            inbound.reply(Err("control handler unsubscribed".into()));
        }
        Some(registration)
    }

    pub(super) fn clear_v8_handles(&self) {
        for registration in self.registrations.borrow_mut().values_mut() {
            match registration {
                Registration::Socket {
                    message,
                    image,
                    raw_image,
                    frame_stream,
                    close,
                    ..
                } => {
                    *message = None;
                    *image = None;
                    *raw_image = None;
                    *frame_stream = None;
                    *close = None;
                }
                Registration::Command {
                    callbacks:
                        CommandCallbacks::Streaming {
                            stdout,
                            stderr,
                            exit,
                            error,
                        },
                    ..
                } => {
                    *stdout = None;
                    *stderr = None;
                    *exit = None;
                    *error = None;
                }
                Registration::Control(handler) => *handler = None,
                Registration::Command {
                    callbacks: CommandCallbacks::Buffered(_),
                    ..
                } => {}
            }
        }
    }

    pub(super) fn clear(&self, generation: u64) {
        let registrations = self.registrations.take();
        if let Some(fixture) = &self.fixture {
            fixture.retire_external_generation(generation);
        }
        if let Some(Event::LiveControl(_, inbound)) = self.ready.take() {
            inbound.reply(Err("session retired".into()));
        }
        for (_, inbound) in self.control.borrow_mut().drain(..) {
            inbound.reply(Err("session retired".into()));
        }
        for registration in registrations.into_values() {
            if let Registration::Socket {
                endpoint: Endpoint::Live(socket),
                ..
            } = registration
            {
                socket.retire();
            }
        }
    }
}

fn thrown(s: &mut v8::PinScope<'_, '_>, error: &ServiceError) -> PendingException {
    throw_service_error(s, error.code, &error.message)
}

fn control_response(
    result: JsResult<Result<String, String>>,
    reply: impl FnOnce(Result<String, String>) -> JsResult<()>,
) -> JsResult<()> {
    match result {
        Ok(response) => reply(response),
        Err(error) => {
            reply(Err("control handler failed".into()))?;
            Err(error)
        }
    }
}

impl Work {
    pub(super) fn install_external<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getAuthorizedEndpoint", move |s, args| {
            let work = owner(&weak, s)?;
            work.authorized_path(
                s,
                args.get(0),
                work.resolved.named_sockets(),
                "endpoint",
                "namedSockets",
            )
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getAuthorizedImagePrefix", move |s, args| {
            let work = owner(&weak, s)?;
            work.authorized_path(
                s,
                args.get(0),
                work.resolved.named_image_prefixes(),
                "image prefix",
                "namedImagePrefixes",
            )
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "connectUnixSocket", move |s, args| {
            Ok(owner(&weak, s)?
                .connect_socket(s, args.get(0), args.get(1))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "spawnCommand", move |s, args| {
            Ok(owner(&weak, s)?
                .spawn_command(s, args.get(0), args.get(1), args.get(2))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "onControlMessage", move |s, args| {
            Ok(owner(&weak, s)?.register_control(s, args.get(0))?.into())
        })
    }

    fn authorized_path<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        name: v8::Local<'s, v8::Value>,
        paths: &BTreeMap<String, Option<String>>,
        kind: &str,
        field: &str,
    ) -> JsResult<v8::Local<'s, v8::Value>> {
        let name = v8::Local::<v8::String>::try_from(name)
            .map_err(|_| throw_type_error(s, &format!("{kind} name must be a string")))?;
        if let Some(len) = bounded_utf8_len(s, name, crate::runtime_paths::MAX_PATH_NAME_BYTES)
            && let Ok(name) = strict_utf8(s, name, len)
            && let Some(path) = paths.get(&name)
        {
            return path_value(s, path.as_deref());
        }
        let message = format!("{kind} name is not declared in capabilities.{field}");
        if let Some(fixture) = &self.external.fixture {
            let failure = fixture.deny_capability(&message);
            return Err(self.asset_error(s, AssetError::Contract(failure)));
        }
        Err(throw_service_error(s, "E_CAPABILITY", &message))
    }

    fn invalid_external(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        code: &'static str,
        message: impl Into<String>,
    ) -> PendingException {
        let message = message.into();
        if let Some(fixture) = &self.external.fixture {
            return self.asset_error(s, AssetError::Contract(fixture.external_violation(message)));
        }
        throw_service_error(s, code, &message)
    }

    fn require_external(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
        if self.can_create_work() {
            Ok(())
        } else {
            Err(self.invalid_external(
                s,
                "InvalidState",
                "external services require an active session",
            ))
        }
    }

    fn bounded_text(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        value: v8::Local<'_, v8::Value>,
        limit: usize,
        name: &str,
    ) -> JsResult<String> {
        let text = v8::Local::<v8::String>::try_from(value).map_err(|_| {
            self.invalid_external(s, "InvalidArgument", format!("{name} must be a string"))
        })?;
        let len = bounded_utf8_len(s, text, limit).ok_or_else(|| {
            self.invalid_external(s, "TooLarge", format!("{name} exceeds {limit} UTF-8 bytes"))
        })?;
        strict_utf8(s, text, len).map_err(|_| {
            self.invalid_external(
                s,
                "InvalidUtf8",
                "text contains an unmatched UTF-16 surrogate",
            )
        })
    }

    fn zero_arg_handle<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        id: u64,
    ) -> JsResult<v8::Local<'s, v8::Function>> {
        let weak = Rc::downgrade(self);
        new_closure(s, move |s, _, _| {
            if let Some(work) = weak.upgrade() {
                let _ = work.cancel_external(s, id);
            }
        })
    }

    fn connect_socket<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        path: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_external(s)?;
        let path = self.bounded_text(s, path, MAX_PROGRAM_BYTES, "socket path")?;
        if !self.resolved.allows_socket(&path) {
            return Err(self.invalid_external(
                s,
                "PermissionDenied",
                format!("socket {path:?} is not authorized by capabilities.unixSockets or capabilities.namedSockets"),
            ));
        }
        SocketAddr::from_pathname(&path)
            .map_err(|error| self.invalid_external(s, "InvalidArgument", error.to_string()))?;
        let options = v8::Local::<v8::Object>::try_from(options).map_err(|_| {
            self.invalid_external(s, "InvalidArgument", "socket options must be an object")
        })?;
        let framing = get_prop(s, options, "framing")?;
        let framing = self.bounded_text(s, framing, 6, "framing")?;
        let framing = match framing.as_str() {
            "line" => Framing::Line,
            "length" => Framing::Length,
            _ => {
                return Err(self.invalid_external(
                    s,
                    "InvalidArgument",
                    "framing must be line or length",
                ));
            }
        };
        let message = get_prop(s, options, "onMessage")?;
        let message = self.read_callback(s, message, "onMessage")?;
        let image = self.optional_callback(s, options, "onBinaryImage")?;
        let accept_frames = get_prop(s, options, "acceptFrameStreams")?;
        let accept_frame_streams =
            !accept_frames.is_null_or_undefined() && expect_bool(s, accept_frames)?;
        let frame_stream = self.optional_callback(s, options, "onFrameStream")?;
        if (accept_frame_streams && framing != Framing::Length)
            || (frame_stream.is_some() && !accept_frame_streams)
        {
            return Err(self.invalid_external(
                s,
                "InvalidArgument",
                "frame streams require length framing and explicit opt-in",
            ));
        }
        let accept_raw = get_prop(s, options, "acceptRawImages")?;
        let accept_raw_images = !accept_raw.is_null_or_undefined() && expect_bool(s, accept_raw)?;
        let raw_image = self.optional_callback(s, options, "onRawImage")?;
        if (accept_raw_images && framing != Framing::Length)
            || (raw_image.is_some() && !accept_raw_images)
        {
            return Err(self.invalid_external(
                s,
                "InvalidArgument",
                "raw images require length framing and explicit opt-in",
            ));
        }
        let close = self.optional_callback(s, options, "onClose")?;
        if self
            .external
            .registrations
            .borrow()
            .values()
            .filter(|entry| matches!(entry, Registration::Socket { .. }))
            .count()
            >= MAX_SOCKETS
        {
            return Err(self.invalid_external(
                s,
                "QueueFull",
                "Unix socket registration limit reached",
            ));
        }
        let id = self.id(s)?;
        let object = v8::Object::new(s);
        let weak = Rc::downgrade(self);
        install_fn(s, object, "send", move |s, args| {
            owner(&weak, s)?.send_socket(s, id, args.get(0))?;
            Ok(v8::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, object, "sendDescriptorHandoff", move |s, args| {
            let specs = expect_array(s, args.get(1))?;
            owner(&weak, s)?.send_descriptor_handoff(s, id, args.get(0), specs)?;
            Ok(v8::undefined(s).into())
        })?;
        let close_handle = self.zero_arg_handle(s, id)?;
        set_method(s, object, "close", close_handle)?;
        let endpoint = if let Some(fixture) = &self.external.fixture {
            fixture
                .open_socket(
                    self.generation,
                    id,
                    &path,
                    framing,
                    accept_frame_streams,
                    self.external.package.as_deref(),
                )
                .map_err(|error| self.asset_error(s, AssetError::Contract(error)))?;
            Endpoint::Fixture
        } else {
            let socket = if accept_frame_streams {
                let changed = self.frame_streams.changed.clone();
                let wake = self.wake.clone();
                unix_socket::Socket::connect_frames(
                    path.as_str().into(),
                    self.frame_streams.budget.clone(),
                    self.frame_streams.modifiers(),
                    accept_raw_images,
                    Arc::new(move || {
                        changed.store(true, std::sync::atomic::Ordering::Release);
                        wake();
                    }),
                )
            } else if accept_raw_images {
                unix_socket::Socket::connect_raw_images(path.as_str().into(), self.wake.clone())
            } else {
                unix_socket::Socket::connect(path.as_str().into(), framing, self.wake.clone())
            };
            Endpoint::Live(socket.map_err(|error| thrown(s, &error.into()))?)
        };
        self.external.registrations.borrow_mut().insert(
            id,
            Registration::Socket {
                endpoint,
                framing,
                can_handoff: self.resolved.allows_descriptor_socket(&path),
                message: Some(message),
                image,
                raw_image,
                frame_stream,
                close,
            },
        );
        Ok(object)
    }

    fn send_socket(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        id: u64,
        value: v8::Local<'_, v8::Value>,
    ) -> JsResult<()> {
        let message =
            self.bounded_text(s, value, unix_socket::MAX_MESSAGE_BYTES, "socket message")?;
        let registrations = self.external.registrations.borrow();
        let Some(Registration::Socket {
            endpoint, framing, ..
        }) = registrations.get(&id)
        else {
            return Err(self.invalid_external(s, "Closed", "Unix socket is closed"));
        };
        match endpoint {
            Endpoint::Live(socket) => socket.send(&message).map_err(|error| thrown(s, &error)),
            Endpoint::Fixture => {
                framing
                    .validate_send(&message)
                    .map_err(|error| self.invalid_external(s, error.code, error.message))?;
                if let Some(fixture) = &self.external.fixture {
                    fixture
                        .socket_send(id, &message)
                        .map_err(|error| self.asset_error(s, AssetError::Contract(error)))?;
                }
                Ok(())
            }
        }
    }

    fn send_descriptor_handoff<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        id: u64,
        header: v8::Local<'s, v8::Value>,
        specs: v8::Local<'s, v8::Array>,
    ) -> JsResult<()> {
        self.require_external(s)?;
        let header_json = self.bounded_text(
            s,
            header,
            unix_socket::MAX_MESSAGE_BYTES,
            "handoff JSON header",
        )?;
        let specs = parse_array(
            s,
            specs,
            1,
            unix_socket::MAX_INFLIGHT_HANDOFF_FDS as u32,
            |s, value| {
                let spec = expect_object(s, value)?;
                let role = get_prop(s, spec, "role")?;
                let role = self.bounded_text(s, role, 19, "descriptor role")?;
                let role = match role.as_str() {
                    "regular-input" => DescriptorRole::RegularInput,
                    "archive-destination" => DescriptorRole::ArchiveDestinationDir,
                    _ => return Err(throw_type_error(s, "invalid handoff descriptor role")),
                };
                let source = get_prop(s, spec, "source")?;
                Ok((self.parse_descriptor_source(s, source, role)?, role))
            },
        )?;
        let registrations = self.external.registrations.borrow();
        let Some(Registration::Socket {
            endpoint,
            framing,
            can_handoff,
            ..
        }) = registrations.get(&id)
        else {
            return Err(throw_file_error(s, "Closed", "Unix socket is closed"));
        };
        if !can_handoff {
            return Err(throw_file_error(
                s,
                "E_CAPABILITY",
                "socket is not a descriptor handoff recipient",
            ));
        }
        if *framing != Framing::Length {
            return Err(throw_file_error(
                s,
                "InvalidMessage",
                "descriptor handoff requires length framing",
            ));
        }
        if header_json.len() + specs.len() + 2 > unix_socket::MAX_MESSAGE_BYTES {
            return Err(throw_file_error(
                s,
                "TooLarge",
                "descriptor handoff header exceeds the frame limit",
            ));
        }
        let batch = self.open_socket_handoff(s, specs)?;
        match (endpoint, batch) {
            (Endpoint::Live(socket), HandoffBatch::Live(descriptors)) => socket
                .send_handoff(header_json, descriptors)
                .map_err(|error| thrown(s, &error)),
            (Endpoint::Fixture, HandoffBatch::Fixture(descriptors)) => {
                if serde_json::from_str::<serde::de::IgnoredAny>(&header_json).is_err() {
                    return Err(throw_file_error(
                        s,
                        "InvalidMessage",
                        "handoff header is not valid JSON",
                    ));
                }
                self.external
                    .fixture
                    .as_ref()
                    .expect("fixture socket runtime")
                    .socket_handoff(
                        id,
                        &DescriptorHandoff {
                            header_json,
                            descriptors,
                        },
                    )
                    .map_err(|error| self.asset_error(s, AssetError::Contract(error)))
            }
            _ => Err(throw_file_error(
                s,
                "InvalidState",
                "socket endpoint mode does not match filesystem backend",
            )),
        }
    }

    fn read_callback<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Value>,
        name: &str,
    ) -> JsResult<Callback> {
        let callback = v8::Local::<v8::Function>::try_from(value).map_err(|_| {
            self.invalid_external(s, "InvalidArgument", format!("{name} must be a function"))
        })?;
        Ok(v8::Global::new(s, callback))
    }

    fn optional_callback<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
        name: &str,
    ) -> JsResult<Option<Callback>> {
        let callback = get_prop(s, options, name)?;
        if callback.is_undefined() {
            return Ok(None);
        }
        self.read_callback(s, callback, name).map(Some)
    }

    fn argv<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        args: v8::Local<'s, v8::Value>,
    ) -> JsResult<Vec<String>> {
        let args = v8::Local::<v8::Array>::try_from(args).map_err(|_| {
            self.invalid_external(s, "InvalidArgument", "command arguments must be an array")
        })?;
        let length = args.length();
        if length > MAX_COMMAND_ARGS {
            return Err(self.invalid_external(
                s,
                "TooLarge",
                "command arguments exceed 64 entries",
            ));
        }
        let mut argv = Vec::with_capacity(length as usize);
        let mut remaining = MAX_ARG_BYTES;
        for index in 0..length {
            let arg = args.get_index(s, index).ok_or(PendingException)?;
            let arg = self.bounded_text(s, arg, remaining, "command argument")?;
            if arg.contains('\0') {
                return Err(self.invalid_external(
                    s,
                    "InvalidArgument",
                    "command arguments cannot contain NUL",
                ));
            }
            remaining -= arg.len();
            argv.push(arg);
        }
        Ok(argv)
    }

    fn spawn_command<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        program: v8::Local<'s, v8::Value>,
        args: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_external(s)?;
        let program = self.bounded_text(s, program, MAX_PROGRAM_BYTES, "command program")?;
        if !self
            .external
            .capabilities
            .commands
            .iter()
            .any(|allowed| allowed == &program)
        {
            return Err(self.invalid_external(
                s,
                "PermissionDenied",
                format!("program {program:?} is not listed in capabilities.commands"),
            ));
        }
        command::validate_program(&program)
            .map_err(|error| self.invalid_external(s, "InvalidArgument", error.to_string()))?;
        let args = self.argv(s, args)?;
        let settings = if options.is_undefined() {
            None
        } else {
            Some(v8::Local::<v8::Object>::try_from(options).map_err(|_| {
                self.invalid_external(s, "InvalidArgument", "command options must be an object")
            })?)
        };
        let streaming = if let Some(settings) = settings {
            let stream = get_prop(s, settings, "stream")?;
            if stream.is_undefined() {
                false
            } else {
                v8::Local::<v8::Boolean>::try_from(stream)
                    .map_err(|_| {
                        self.invalid_external(s, "InvalidArgument", "stream must be a boolean")
                    })?
                    .value()
            }
        } else {
            false
        };
        let id = self.id(s)?;
        let streaming_callbacks = match settings.filter(|_| streaming) {
            Some(options) => Some(CommandCallbacks::Streaming {
                stdout: self.optional_callback(s, options, "onStdout")?,
                stderr: self.optional_callback(s, options, "onStderr")?,
                exit: self.optional_callback(s, options, "onExit")?,
                error: self.optional_callback(s, options, "onError")?,
            }),
            None => None,
        };
        let mode = if streaming_callbacks.is_some() {
            command::Mode::Stream
        } else {
            command::Mode::Buffered
        };
        let mut sources = Vec::new();
        if let Some(settings) = settings {
            let fds = get_prop(s, settings, "fds")?;
            if !fds.is_undefined() {
                let fds = v8::Local::<v8::Array>::try_from(fds)
                    .map_err(|_| throw_type_error(s, "command fds must be an array"))?;
                sources = parse_array(s, fds, 0, command::MAX_INPUT_FDS as u32, |s, value| {
                    self.parse_descriptor_source(s, value, DescriptorRole::RegularInput)
                })?;
            }
        }
        if !sources.is_empty()
            && !self
                .external
                .capabilities
                .descriptor_handoff
                .commands
                .iter()
                .any(|allowed| allowed == &program)
        {
            return Err(throw_file_error(
                s,
                "E_CAPABILITY",
                "program is not a descriptor handoff recipient",
            ));
        }
        // Option access can execute user code; admit only after it has returned.
        if self
            .external
            .registrations
            .borrow()
            .values()
            .filter(|entry| matches!(entry, Registration::Command { .. }))
            .count()
            >= MAX_PROCESSES
        {
            return Err(self.invalid_external(
                s,
                "QueueFull",
                "command registration limit reached",
            ));
        }
        let endpoint = match (
            &self.external.fixture,
            self.open_command_input_fds(s, sources)?,
        ) {
            (Some(fixture), CommandFdBatch::Fixture(paths)) => {
                fixture
                    .spawn_command(self.generation, id, &program, &args, mode, &paths)
                    .map_err(|error| self.asset_error(s, AssetError::Contract(error)))?;
                Endpoint::Fixture
            }
            (None, CommandFdBatch::Live(fds)) => Endpoint::Live(
                command::Process::spawn_with_fds(program, args, fds, mode, self.wake.clone())
                    .map_err(|error| thrown(s, &error.into()))?,
            ),
            _ => {
                return Err(throw_file_error(
                    s,
                    "InvalidState",
                    "command backend does not match filesystem backend",
                ));
            }
        };
        let object = v8::Object::new(s);
        let cancel = self.zero_arg_handle(s, id)?;
        set_method(s, object, "cancel", cancel)?;
        let callbacks = match streaming_callbacks {
            Some(callbacks) => {
                set_method(s, object, "kill", cancel)?;
                callbacks
            }
            None => {
                let (slot, promise, _) =
                    self.slots.alloc(s, SlotSpec::covered(ClockTag::Virtual))?;
                if let Err(err) = set_prop(s, object, "promise", promise.into()) {
                    self.slots.drop_silently(slot, &self.images);
                    return Err(err);
                }
                CommandCallbacks::Buffered(slot)
            }
        };
        self.external.registrations.borrow_mut().insert(
            id,
            Registration::Command {
                endpoint,
                callbacks,
            },
        );
        Ok(object)
    }

    fn register_control<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        handler: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Function>> {
        self.require_external(s)?;
        if !self.external.capabilities.control_channel {
            return Err(self.invalid_external(
                s,
                "PermissionDenied",
                "onControlMessage requires capabilities.controlChannel",
            ));
        }
        let handler = self.read_callback(s, handler, "control handler")?;
        if self.external.listener().is_some() {
            return Err(self.invalid_external(
                s,
                "QueueFull",
                "a session can register only one control handler",
            ));
        }
        let id = self.id(s)?;
        let unsubscribe = self.zero_arg_handle(s, id)?;
        if let Some(fixture) = &self.external.fixture {
            fixture
                .register_control(self.generation, id)
                .map_err(|error| self.asset_error(s, AssetError::Contract(error)))?;
        }
        self.external
            .registrations
            .borrow_mut()
            .insert(id, Registration::Control(Some(handler)));
        Ok(unsubscribe)
    }

    fn cancel_external(&self, s: &mut v8::PinScope<'_, '_>, id: u64) -> JsResult<()> {
        // Frame sockets keep their wire open for outstanding GPU credits, without joining here.
        let registration = self.external.cancel(id);
        self.frame_streams.close(id);
        if matches!(registration, Some(Registration::Socket { .. })) {
            self.frame_streams
                .changed
                .store(true, std::sync::atomic::Ordering::Release);
            (self.wake)();
        }
        match registration {
            Some(Registration::Socket {
                endpoint: Endpoint::Live(socket),
                ..
            }) => socket.retire(),
            Some(Registration::Command {
                endpoint,
                callbacks: CommandCallbacks::Buffered(slot),
            }) => {
                drop(endpoint);
                self.cancel_slot(s, slot, "command cancelled")?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether live ingress can deliver to this mounted generation.
    pub(crate) fn has_control_handler(&self) -> bool {
        self.mode.get() == Mode::Mounted
            && self.external.fixture.is_none()
            && self.external.listener().is_some()
    }

    /// Queue an inbound CLI request for a Bridge turn instead of executing inline.
    pub(crate) fn offer_control(&self, inbound: Inbound) {
        let listener = self
            .external
            .listener()
            .filter(|_| self.mode.get() == Mode::Mounted && self.external.fixture.is_none());
        let Some(id) = listener else {
            inbound.reply(Err("no active control handler".into()));
            return;
        };
        let mut queue = self.external.control.borrow_mut();
        if queue.len() >= MAX_CONTROL_QUEUE {
            inbound.reply(Err("control queue is full".into()));
        } else {
            queue.push_back((id, inbound));
            (self.wake)();
        }
    }

    /// Dequeue at most one external event for the next Bridge turn.
    pub(crate) fn next_external(&self) -> Option<Event> {
        if self.mode.get() != Mode::Mounted {
            return None;
        }
        self.external
            .ready
            .take()
            .or_else(|| self.external.take(self.generation))
    }

    /// Detect backlog without dropping an event already taken from a worker inbox.
    pub(super) fn has_external(&self) -> bool {
        if self.mode.get() != Mode::Mounted {
            return false;
        }
        let mut ready = self.external.ready.borrow_mut();
        if ready.is_some() {
            return true;
        }
        if let Some(fixture) = &self.external.fixture {
            return fixture.has_external(self.generation);
        }
        *ready = self.external.take(self.generation);
        ready.is_some()
    }

    /// Deliver one external event with no owner-state borrow held across user code.
    pub(crate) fn settle_external<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        event: Event,
    ) -> JsResult<()> {
        match event {
            Event::Frame(id, frame) => self.deliver_frame(s, id, frame),
            Event::Socket(id, event) => self.deliver_socket(s, id, event),
            Event::Command(id, event) => self.deliver_command(s, id, event),
            Event::LiveControl(id, inbound) => {
                if inbound.is_expired() {
                    inbound.reply(Err("control request expired before delivery".into()));
                    return Ok(());
                }
                control_response(self.control_reply(s, id, &inbound.args), |reply| {
                    inbound.reply(reply);
                    Ok(())
                })
            }
            Event::FixtureControl {
                listener,
                request,
                args,
            } => control_response(self.control_reply(s, listener, &args), |reply| {
                if let Some(fixture) = &self.external.fixture {
                    fixture
                        .external_reply(request, reply)
                        .map_err(|error| self.asset_error(s, AssetError::Contract(error)))?;
                }
                Ok(())
            }),
        }
    }

    fn deliver_socket(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'_, '_>,
        id: u64,
        event: unix_socket::Event,
    ) -> JsResult<()> {
        match event {
            unix_socket::Event::Message(text) => {
                let callback = match self.external.registrations.borrow().get(&id) {
                    Some(Registration::Socket {
                        message: Some(callback),
                        ..
                    }) => v8::Local::new(s, callback),
                    _ => return Ok(()),
                };
                let js_text = alloc_string(s, &text)?;
                invoke_callback(s, callback, js_text.into())
            }
            unix_socket::Event::Image(bytes) => {
                let callback = match self.external.registrations.borrow().get(&id) {
                    Some(Registration::Socket {
                        image: Some(callback),
                        ..
                    }) => v8::Local::new(s, callback),
                    _ => return Ok(()),
                };
                if !self.images.can_admit(ImagePool::SocketEncoded, bytes.len()) {
                    return self.socket_image_limit(s, id);
                }
                let image = self.lease_encoded_image(s, ImagePool::SocketEncoded, bytes)?;
                invoke_callback(s, callback, image.into())
            }
            unix_socket::Event::RawImage(image) => {
                let callback = match self.external.registrations.borrow().get(&id) {
                    Some(Registration::Socket {
                        raw_image: Some(callback),
                        ..
                    }) => v8::Local::new(s, callback),
                    _ => return Ok(()),
                };
                if !self
                    .images
                    .can_admit(ImagePool::SocketRaw, image.pixels.len())
                {
                    return self.socket_image_limit(s, id);
                }
                let delivery = v8::Object::new(s);
                let ticket = alloc_string(s, &image.ticket)?;
                set_prop(s, delivery, "ticket", ticket.into())?;
                let raster_key = alloc_string(s, &image.raster_key)?;
                set_prop(s, delivery, "rasterKey", raster_key.into())?;
                let width = v8::Integer::new_from_unsigned(s, image.width);
                set_prop(s, delivery, "width", width.into())?;
                let height = v8::Integer::new_from_unsigned(s, image.height);
                set_prop(s, delivery, "height", height.into())?;
                let handle = self.lease_raw_rgba_image(
                    s,
                    ImagePool::SocketRaw,
                    image.width,
                    image.height,
                    image.pixels,
                    image.premultiplied,
                )?;
                set_prop(s, delivery, "handle", handle.into())?;
                invoke_callback(s, callback, delivery.into())
            }
            unix_socket::Event::FrameStream(stream_id) => {
                let (stream, callback) = {
                    let registrations = self.external.registrations.borrow();
                    let Some(Registration::Socket {
                        endpoint: Endpoint::Live(socket),
                        frame_stream,
                        ..
                    }) = registrations.get(&id)
                    else {
                        return Ok(());
                    };
                    (
                        socket.frame_stream(stream_id),
                        frame_stream.as_ref().map(|cb| v8::Local::new(s, cb)),
                    )
                };
                let Some(stream) = stream else {
                    return Ok(());
                };
                let Some(callback) = callback else {
                    stream.close();
                    return Ok(());
                };
                let token = self.frame_streams.open_live(id, stream_id, stream);
                self.notify_frame_stream(s, token, stream_id, callback)
            }
            unix_socket::Event::Close(error) => {
                self.frame_streams.close(id);
                let registration = self.external.registrations.borrow_mut().remove(&id);
                self.finish_socket(s, registration, error)
            }
        }
    }

    fn socket_image_limit(&self, s: &mut v8::PinScope<'_, '_>, id: u64) -> JsResult<()> {
        self.frame_streams.close(id);
        self.finish_socket(
            s,
            self.external.cancel(id),
            Some(ServiceError {
                code: "TooLarge",
                message: "release socket image handles before receiving more images".into(),
            }),
        )
    }

    fn deliver_frame(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'_, '_>,
        socket: u64,
        frame: crate::frame_stream::SyntheticFrame,
    ) -> JsResult<()> {
        let callback = match self.external.registrations.borrow().get(&socket) {
            Some(Registration::Socket {
                frame_stream: Some(callback),
                ..
            }) => v8::Local::new(s, callback),
            _ => return Ok(()),
        };
        let stream_id = frame.stream_id;
        let token = match self.frame_streams.submit(socket, frame) {
            Ok(Some(token)) => token,
            Ok(None) => return Ok(()),
            Err(()) => {
                self.frame_streams.close(socket);
                return self.finish_socket(
                    s,
                    self.external.cancel(socket),
                    Some(ServiceError {
                        code: "E_PROTOCOL",
                        message: "session frame stream limit reached".into(),
                    }),
                );
            }
        };
        self.notify_frame_stream(s, token, stream_id, callback)
    }

    fn notify_frame_stream<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        token: u64,
        stream_id: u64,
        callback: v8::Local<'s, v8::Function>,
    ) -> JsResult<()> {
        let handle = v8::Object::new(s);
        let kind = alloc_string(s, "frame-stream")?;
        set_prop(s, handle, "kind", kind.into())?;
        let stream_id = v8::Number::new(s, stream_id as f64);
        set_prop(s, handle, "streamId", stream_id.into())?;
        let src = alloc_string(s, &self.frame_streams.src(token))?;
        set_prop(s, handle, "src", src.into())?;
        let width = Rc::downgrade(&self.frame_streams);
        let height = width.clone();
        let width_getter = new_closure(s, move |_, _, mut rv| {
            rv.set_uint32(
                width
                    .upgrade()
                    .map_or(0, |streams| streams.size(token).width),
            );
        })?;
        let height_getter = new_closure(s, move |_, _, mut rv| {
            rv.set_uint32(
                height
                    .upgrade()
                    .map_or(0, |streams| streams.size(token).height),
            );
        })?;
        for (name, getter) in [("width", width_getter), ("height", height_getter)] {
            let key = alloc_string(s, name)?;
            let mut desc =
                v8::PropertyDescriptor::new_from_get_set(getter.into(), v8::undefined(s).into());
            desc.set_enumerable(true);
            desc.set_configurable(true);
            if handle.define_property(s, key.into(), &desc) != Some(true) {
                return Err(PendingException);
            }
        }
        let weak = Rc::downgrade(self);
        install_fn(s, handle, "release", move |s, _| {
            if let Some(work) = weak.upgrade() {
                work.frame_streams.release(token);
                work.frame_streams
                    .changed
                    .store(true, std::sync::atomic::Ordering::Release);
                (work.wake)();
            }
            Ok(v8::undefined(s).into())
        })?;
        invoke_callback(s, callback, handle.into())
    }

    fn finish_socket(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        registration: Option<Registration>,
        error: Option<ServiceError>,
    ) -> JsResult<()> {
        let Some(Registration::Socket {
            endpoint, close, ..
        }) = registration
        else {
            return Ok(());
        };
        if let Endpoint::Live(socket) = endpoint {
            socket.retire();
        }
        let Some(callback) = close else {
            return Ok(());
        };
        let callback = v8::Local::new(s, &callback);
        let error = match error {
            Some(error) => service_error(s, error.code, &error.message)?.into(),
            None => v8::null(s).into(),
        };
        invoke_callback(s, callback, error)
    }

    fn deliver_command(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        id: u64,
        event: command::Event,
    ) -> JsResult<()> {
        let (text, callback) = match event {
            command::Event::Stdout(text) => {
                (text, self.command_line_callback(s, id, CommandPipe::Stdout))
            }
            command::Event::Stderr(text) => {
                (text, self.command_line_callback(s, id, CommandPipe::Stderr))
            }
            terminal => {
                let registration = self.external.registrations.borrow_mut().remove(&id);
                if let Some(Registration::Command {
                    endpoint,
                    callbacks,
                }) = registration
                {
                    drop(endpoint);
                    return self.finish_command(s, callbacks, terminal);
                }
                return Ok(());
            }
        };
        if let Some(callback) = callback {
            let text = alloc_string(s, &text)?;
            invoke_callback(s, callback, text.into())?;
        }
        Ok(())
    }

    fn command_line_callback<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        id: u64,
        pipe: CommandPipe,
    ) -> Option<v8::Local<'s, v8::Function>> {
        let registrations = self.external.registrations.borrow();
        let Registration::Command {
            callbacks: CommandCallbacks::Streaming { stdout, stderr, .. },
            ..
        } = registrations.get(&id)?
        else {
            return None;
        };
        let callback = match pipe {
            CommandPipe::Stdout => stdout,
            CommandPipe::Stderr => stderr,
        };
        callback.as_ref().map(|cb| v8::Local::new(s, cb))
    }

    fn finish_command(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        callbacks: CommandCallbacks,
        terminal: command::Event,
    ) -> JsResult<()> {
        match (callbacks, terminal) {
            (CommandCallbacks::Buffered(slot), command::Event::Output(output)) => {
                self.resolve_slot_with(s, slot, |s| {
                    let result = v8::Object::new(s);
                    let status = status_value(s, output.status);
                    set_prop(s, result, "status", status)?;
                    let stdout = alloc_string(s, &output.stdout)?;
                    set_prop(s, result, "stdout", stdout.into())?;
                    let stderr = alloc_string(s, &output.stderr)?;
                    set_prop(s, result, "stderr", stderr.into())?;
                    Ok(result.into())
                })?;
                Ok(())
            }
            (CommandCallbacks::Buffered(slot), command::Event::Error(error)) => {
                self.reject_slot_error(s, slot, error.code, &error.message)?;
                Ok(())
            }
            (CommandCallbacks::Buffered(slot), _) => {
                self.slots.drop_silently(slot, &self.images);
                Ok(())
            }
            (
                CommandCallbacks::Streaming {
                    exit: Some(callback),
                    ..
                },
                command::Event::Exit(status),
            ) => {
                let callback = v8::Local::new(s, &callback);
                let status = status_value(s, status);
                invoke_callback(s, callback, status)
            }
            (
                CommandCallbacks::Streaming {
                    error: Some(callback),
                    ..
                },
                command::Event::Error(error),
            ) => {
                let callback = v8::Local::new(s, &callback);
                let error = service_error(s, error.code, &error.message)?;
                invoke_callback(s, callback, error.into())
            }
            _ => Ok(()),
        }
    }

    fn control_reply(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        id: u64,
        args: &[String],
    ) -> JsResult<Result<String, String>> {
        let callback = match self.external.registrations.borrow().get(&id) {
            Some(Registration::Control(Some(callback))) => v8::Local::new(s, callback),
            _ => return Ok(Err("control handler unsubscribed".into())),
        };
        let array = v8::Array::new(s, 0);
        for (index, arg) in args.iter().enumerate() {
            let index = u32::try_from(index)
                .map_err(|_| throw_range_error(s, "control arguments exceed array limits"))?;
            let arg = alloc_string(s, arg)?;
            set_array_index(s, array, index, arg.into())?;
        }
        let receiver = v8::undefined(s).into();
        let value = callback
            .call(s, receiver, &[array.into()])
            .ok_or(PendingException)?;
        if value.is_promise() {
            return Ok(Err("control reply must be synchronous".into()));
        }
        if value.is_undefined() {
            return Ok(Ok(String::new()));
        }
        let (text, serialized) = match v8::Local::<v8::String>::try_from(value) {
            Ok(text) => (text, false),
            Err(_) => {
                v8::tc_scope!(let tc, s);
                match v8::json::stringify(tc, value) {
                    Some(text) => (text, true),
                    None if tc.has_caught() || tc.is_execution_terminating() => {
                        tc.rethrow();
                        return Err(PendingException);
                    }
                    None => return Ok(Err("control reply must be text or JSON".into())),
                }
            }
        };
        let Some(len) = bounded_utf8_len(s, text, MAX_REPLY_BYTES) else {
            return Ok(Err("control reply exceeds 64 KiB".into()));
        };
        let text = match strict_utf8(s, text, len) {
            Ok(text) => text,
            Err(_) => return Ok(Err("control reply is not UTF-8".into())),
        };
        // The V8 API converts a missing JSON result to the string "undefined".
        if serialized && text == "undefined" {
            return Ok(Err("control reply must be text or JSON".into()));
        }
        Ok(Ok(text))
    }
}

enum CommandPipe {
    Stdout,
    Stderr,
}

fn status_value<'s>(s: &mut v8::PinScope<'s, '_>, status: Option<i32>) -> v8::Local<'s, v8::Value> {
    match status {
        Some(status) => v8::Integer::new(s, status).into(),
        None => v8::null(s).into(),
    }
}

fn invoke_callback<'s>(
    s: &mut v8::PinScope<'s, '_>,
    callback: v8::Local<'s, v8::Function>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<()> {
    let receiver = v8::undefined(s).into();
    callback
        .call(s, receiver, &[value])
        .map(|_| ())
        .ok_or(PendingException)
}

fn bounded_utf8_len(
    s: &mut v8::PinScope<'_, '_>,
    text: v8::Local<'_, v8::String>,
    max: usize,
) -> Option<usize> {
    if text.length() > max {
        return None;
    }
    let len = text.utf8_length(s);
    (len <= max).then_some(len)
}

fn strict_utf8(
    s: &mut v8::PinScope<'_, '_>,
    text: v8::Local<'_, v8::String>,
    len: usize,
) -> Result<String, std::string::FromUtf8Error> {
    let mut bytes = vec![0; len];
    let written = text.write_utf8_v2(s, &mut bytes, v8::WriteFlags::empty(), None);
    bytes.truncate(written);
    String::from_utf8(bytes)
}
