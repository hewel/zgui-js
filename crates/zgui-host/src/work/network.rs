//! Owner-thread origin-allowlisted HTTP, SSE, and WebSocket bindings with staged deferral
//! and fair per-registration checkpoint delivery.
use super::{
    Mode, Work,
    coordinator::{ClockTag, PromiseSlot, SlotSpec, is_array_buffer_quota_error},
    expect_array, expect_f64, expect_function, expect_object, expect_string, install_fn,
    optional_string, owner, read_uint8_array, service_error, set_prop, string_to_utf8,
    throw_service_error,
};
use crate::assets::{
    AssetSource,
    fixture::{FixtureRuntime, NetworkDelivery},
};
use host_services::network::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_MAX_SSE_EVENT_BYTES, DEFAULT_MAX_WS_MESSAGE_BYTES,
    DEFAULT_MAX_WS_OUTBOUND_BYTES, EventStreamHandle, EventStreamSpec, HttpEvent, HttpHandle,
    HttpRequestSpec, HttpResponseHead, InboundPayload, MAX_REQUEST_BODY_BYTES, NetworkError,
    NetworkRuntime, OriginPolicy, OutboundPayload, SessionByteBudget, SseEvent, SseMessage,
    WebSocketEvent, WebSocketHandle, WebSocketSpec,
};
use js_runtime::{
    JsResult, PendingException, v8,
    v8_helpers::{
        alloc_bytes, alloc_string, get_prop, new_resolver, parse_json_bytes, reject, resolve,
        throw_type_error,
    },
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, VecDeque},
    ops::Bound::{Excluded, Included, Unbounded},
    rc::Rc,
    sync::Arc,
};

const MAX_CONCURRENT_HTTP: usize = 64;
const MAX_CONCURRENT_SSE: usize = 32;
const MAX_CONCURRENT_WS: usize = 32;
const MAX_MATERIALIZED_RESPONSE_BYTES: usize = DEFAULT_MAX_RESPONSE_BYTES;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_REDIRECTS: u8 = 5;

#[derive(Clone, Copy, Default)]
pub(crate) struct NetworkCounts {
    pub(crate) http_requests: usize,
    pub(crate) event_streams: usize,
    pub(crate) web_sockets: usize,
}

enum NetworkBackend {
    Live {
        runtime: OnceCell<NetworkRuntime>,
        budget: SessionByteBudget,
    },
    Preview {
        fixture: Rc<FixtureRuntime>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyDrainKind {
    Bytes,
    Text,
    Json,
}

struct PendingBodyDrain {
    kind: BodyDrainKind,
    accumulated: Vec<u8>,
    slot: PromiseSlot,
}

struct HttpEntry {
    head: Option<PromiseSlot>,
    chunk: Option<PromiseSlot>,
    drain: Option<PendingBodyDrain>,
    content_length: Option<u64>,
    handle: Option<HttpHandle>,
    staged_pulls: usize,
}

#[derive(Default)]
struct StreamCallbacks {
    on_open: Option<v8::Global<v8::Function>>,
    on_message: Option<v8::Global<v8::Function>>,
    on_error: Option<v8::Global<v8::Function>>,
    on_close: Option<v8::Global<v8::Function>>,
}

impl StreamCallbacks {
    fn new<'s>(
        s: &mut v8::PinScope<'s, '_>,
        callbacks: v8::Local<'s, v8::Object>,
    ) -> JsResult<Self> {
        let message = get_prop(s, callbacks, "onMessage")?;
        let on_message = expect_function(s, message)?;
        let on_open = optional_callback(s, callbacks, "onOpen")?;
        let on_error = optional_callback(s, callbacks, "onError")?;
        let on_close = optional_callback(s, callbacks, "onClose")?;
        Ok(Self {
            on_open: on_open.map(|f| v8::Global::new(s, f)),
            on_message: Some(v8::Global::new(s, on_message)),
            on_error: on_error.map(|f| v8::Global::new(s, f)),
            on_close: on_close.map(|f| v8::Global::new(s, f)),
        })
    }
}

struct SseEntry {
    callbacks: StreamCallbacks,
    handle: Option<EventStreamHandle>,
}

struct WsEntry {
    url: String,
    callbacks: StreamCallbacks,
    handle: Option<WebSocketHandle>,
    staged_bytes: usize,
    max_outbound_bytes: usize,
}

enum StagedOp {
    StartHttp { id: u64, spec: HttpRequestSpec },
    PullHttp { id: u64 },
    StartSse { id: u64, spec: EventStreamSpec },
    StartWs { id: u64, spec: WebSocketSpec },
    WsSendText { id: u64, text: String },
    WsSendBinary { id: u64, bytes: Vec<u8> },
    WsClose { id: u64, code: u16, reason: String },
}

pub(crate) enum NetworkEvent {
    HttpHead {
        generation: u64,
        id: u64,
        head: HttpResponseHead,
    },
    HttpChunk {
        generation: u64,
        id: u64,
        data: Vec<u8>,
    },
    HttpEnd {
        generation: u64,
        id: u64,
    },
    HttpError {
        generation: u64,
        id: u64,
        error: NetworkError,
    },
    SseOpen {
        generation: u64,
        id: u64,
        status: u16,
        url: String,
        headers: Vec<(String, String)>,
    },
    SseMessage {
        generation: u64,
        id: u64,
        message: SseMessage,
    },
    SseError {
        generation: u64,
        id: u64,
        error: NetworkError,
    },
    SseClose {
        generation: u64,
        id: u64,
    },
    WsOpen {
        generation: u64,
        id: u64,
        url: String,
        protocol: Option<String>,
    },
    WsText {
        generation: u64,
        id: u64,
        text: String,
    },
    WsBinary {
        generation: u64,
        id: u64,
        data: Vec<u8>,
    },
    WsError {
        generation: u64,
        id: u64,
        error: NetworkError,
    },
    WsClose {
        generation: u64,
        id: u64,
        code: u16,
        reason: String,
    },
}

pub(super) struct NetworkState {
    backend: NetworkBackend,
    policy: OriginPolicy,
    staging: Cell<bool>,
    staged_ops: RefCell<VecDeque<StagedOp>>,
    http: RefCell<BTreeMap<u64, HttpEntry>>,
    sse: RefCell<BTreeMap<u64, SseEntry>>,
    ws: RefCell<BTreeMap<u64, WsEntry>>,
    local_events: RefCell<VecDeque<NetworkEvent>>,
    ready: RefCell<Option<NetworkEvent>>,
    poll_cursor: Cell<u64>,
}

impl NetworkState {
    pub(super) fn new(capabilities: &crate::package::Capabilities, source: &AssetSource) -> Self {
        let policy = capabilities.network.to_origin_policy().unwrap_or_default();
        let backend = match source {
            AssetSource::Fixture(fixture) => NetworkBackend::Preview {
                fixture: fixture.clone(),
            },
            AssetSource::Live(_) => NetworkBackend::Live {
                runtime: OnceCell::new(),
                budget: SessionByteBudget::default(),
            },
        };
        Self {
            backend,
            policy,
            staging: Cell::new(false),
            staged_ops: RefCell::new(VecDeque::new()),
            http: RefCell::new(BTreeMap::new()),
            sse: RefCell::new(BTreeMap::new()),
            ws: RefCell::new(BTreeMap::new()),
            local_events: RefCell::new(VecDeque::new()),
            ready: RefCell::new(None),
            poll_cursor: Cell::new(0),
        }
    }

    pub(super) fn begin_staged_mount(&self) {
        self.staging.set(true);
    }

    pub(super) fn commit_staged_mount(&self, generation: u64, wake: &Arc<dyn Fn() + Send + Sync>) {
        self.staging.set(false);
        let ops: Vec<StagedOp> = self.staged_ops.borrow_mut().drain(..).collect();
        let mut woke = false;
        for op in ops {
            woke = true;
            match op {
                StagedOp::StartHttp { id, spec } => {
                    if !self.http.borrow().contains_key(&id) {
                        continue;
                    }
                    self.dispatch_http(generation, id, spec, wake);
                }
                StagedOp::PullHttp { id } => {
                    if !self.http.borrow().contains_key(&id) {
                        continue;
                    }
                    self.dispatch_http_pull(id);
                }
                StagedOp::StartSse { id, spec } => {
                    if !self.sse.borrow().contains_key(&id) {
                        continue;
                    }
                    self.dispatch_sse(generation, id, spec, wake);
                }
                StagedOp::StartWs { id, spec } => {
                    if !self.ws.borrow().contains_key(&id) {
                        continue;
                    }
                    self.dispatch_ws(generation, id, spec, wake);
                }
                StagedOp::WsSendText { id, text } => {
                    let _ = self.dispatch_ws_send_text(id, text);
                }
                StagedOp::WsSendBinary { id, bytes } => {
                    let _ = self.dispatch_ws_send_binary(id, bytes);
                }
                StagedOp::WsClose { id, code, reason } => {
                    self.dispatch_ws_close(id, code, reason);
                }
            }
        }
        if woke {
            wake();
        }
    }

    fn dispatch_http(
        &self,
        generation: u64,
        id: u64,
        spec: HttpRequestSpec,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) {
        match &self.backend {
            NetworkBackend::Live { runtime, budget } => {
                let rt = runtime.get_or_init(NetworkRuntime::new);
                match rt.http_request(spec, self.policy.clone(), budget.clone(), wake.clone()) {
                    Ok(handle) => {
                        if let Some(entry) = self.http.borrow_mut().get_mut(&id) {
                            let pulls = entry.staged_pulls;
                            entry.staged_pulls = 0;
                            for _ in 0..pulls {
                                handle.request_next_chunk();
                            }
                            entry.handle = Some(handle);
                        }
                    }
                    Err(error) => {
                        self.local_events
                            .borrow_mut()
                            .push_back(NetworkEvent::HttpError {
                                generation,
                                id,
                                error,
                            });
                    }
                }
            }
            NetworkBackend::Preview { fixture } => {
                if let Err(failure) = fixture.start_http_fixture(
                    generation,
                    id,
                    &spec.method,
                    &spec.url,
                    &spec.body,
                    spec.max_response_bytes,
                ) {
                    self.local_events
                        .borrow_mut()
                        .push_back(NetworkEvent::HttpError {
                            generation,
                            id,
                            error: NetworkError::new(failure.code, failure.message),
                        });
                } else if let Some(entry) = self.http.borrow_mut().get_mut(&id) {
                    let pulls = entry.staged_pulls;
                    entry.staged_pulls = 0;
                    for _ in 0..pulls {
                        let _ = fixture.pull_http_fixture_chunk(id);
                    }
                }
            }
        }
    }

    fn dispatch_http_pull(&self, id: u64) {
        match &self.backend {
            NetworkBackend::Live { .. } => {
                if let Some(entry) = self.http.borrow().get(&id)
                    && let Some(handle) = &entry.handle
                {
                    handle.request_next_chunk();
                }
            }
            NetworkBackend::Preview { fixture } => {
                let _ = fixture.pull_http_fixture_chunk(id);
            }
        }
    }

    fn dispatch_sse(
        &self,
        generation: u64,
        id: u64,
        spec: EventStreamSpec,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) {
        match &self.backend {
            NetworkBackend::Live { runtime, budget } => {
                let rt = runtime.get_or_init(NetworkRuntime::new);
                match rt.open_event_stream(spec, self.policy.clone(), budget.clone(), wake.clone())
                {
                    Ok(handle) => {
                        if let Some(entry) = self.sse.borrow_mut().get_mut(&id) {
                            entry.handle = Some(handle);
                        }
                    }
                    Err(error) => {
                        self.local_events
                            .borrow_mut()
                            .push_back(NetworkEvent::SseError {
                                generation,
                                id,
                                error,
                            });
                    }
                }
            }
            NetworkBackend::Preview { fixture } => {
                if let Err(failure) = fixture.start_sse_fixture(generation, id, &spec.url) {
                    self.local_events
                        .borrow_mut()
                        .push_back(NetworkEvent::SseError {
                            generation,
                            id,
                            error: NetworkError::new(failure.code, failure.message),
                        });
                }
            }
        }
    }

    fn dispatch_ws(
        &self,
        generation: u64,
        id: u64,
        spec: WebSocketSpec,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) {
        match &self.backend {
            NetworkBackend::Live { runtime, budget } => {
                let rt = runtime.get_or_init(NetworkRuntime::new);
                match rt.connect_websocket(spec, self.policy.clone(), budget.clone(), wake.clone())
                {
                    Ok(handle) => {
                        if let Some(entry) = self.ws.borrow_mut().get_mut(&id) {
                            entry.handle = Some(handle);
                        }
                    }
                    Err(error) => {
                        self.local_events
                            .borrow_mut()
                            .push_back(NetworkEvent::WsError {
                                generation,
                                id,
                                error,
                            });
                    }
                }
            }
            NetworkBackend::Preview { fixture } => {
                if let Err(failure) = fixture.start_ws_fixture(generation, id, &spec.url) {
                    self.local_events
                        .borrow_mut()
                        .push_back(NetworkEvent::WsError {
                            generation,
                            id,
                            error: NetworkError::new(failure.code, failure.message),
                        });
                }
            }
        }
    }

    fn dispatch_ws_send_text(&self, id: u64, text: String) -> Result<(), NetworkError> {
        match &self.backend {
            NetworkBackend::Live { .. } => {
                let ws = self.ws.borrow();
                let Some(entry) = ws.get(&id) else {
                    return Err(NetworkError::new("E_CLOSED", "WebSocket is closed"));
                };
                let Some(handle) = &entry.handle else {
                    return Err(NetworkError::new("E_CLOSED", "WebSocket is not connected"));
                };
                handle.try_send(OutboundPayload::Text(text)).map(|_| ())
            }
            NetworkBackend::Preview { fixture } => fixture.send_ws_fixture_text(id, text),
        }
    }

    fn dispatch_ws_send_binary(&self, id: u64, bytes: Vec<u8>) -> Result<(), NetworkError> {
        match &self.backend {
            NetworkBackend::Live { .. } => {
                let ws = self.ws.borrow();
                let Some(entry) = ws.get(&id) else {
                    return Err(NetworkError::new("E_CLOSED", "WebSocket is closed"));
                };
                let Some(handle) = &entry.handle else {
                    return Err(NetworkError::new("E_CLOSED", "WebSocket is not connected"));
                };
                handle.try_send(OutboundPayload::Binary(bytes)).map(|_| ())
            }
            NetworkBackend::Preview { fixture } => fixture.send_ws_fixture_binary(id, bytes),
        }
    }

    fn dispatch_ws_close(&self, id: u64, code: u16, reason: String) {
        if let Some(entry) = self.ws.borrow_mut().remove(&id)
            && let Some(handle) = entry.handle
        {
            handle.close(code, reason);
        }
        if let NetworkBackend::Preview { fixture } = &self.backend {
            fixture.cancel_network_fixture(id);
        }
    }

    pub(super) fn counts(&self) -> NetworkCounts {
        NetworkCounts {
            http_requests: self.http.borrow().len(),
            event_streams: self.sse.borrow().len(),
            web_sockets: self.ws.borrow().len(),
        }
    }

    pub(super) fn pending_count(&self, generation: u64) -> usize {
        self.staged_ops.borrow().len()
            + self.local_events.borrow().len()
            + usize::from(self.ready.borrow().is_some())
            + match &self.backend {
                NetworkBackend::Preview { fixture } => {
                    fixture.pending_network_deliveries(generation)
                }
                NetworkBackend::Live { .. } => 0,
            }
    }

    pub(super) fn clear(&self, generation: u64) {
        self.staging.set(false);
        self.staged_ops.borrow_mut().clear();
        self.local_events.borrow_mut().clear();
        self.ready.borrow_mut().take();
        for (_, entry) in std::mem::take(&mut *self.http.borrow_mut()) {
            if let Some(handle) = entry.handle {
                handle.cancel();
            }
        }
        for (_, entry) in std::mem::take(&mut *self.sse.borrow_mut()) {
            if let Some(handle) = entry.handle {
                handle.close();
            }
        }
        for (_, entry) in std::mem::take(&mut *self.ws.borrow_mut()) {
            if let Some(handle) = entry.handle {
                handle.close(1001, String::new());
            }
        }
        if let NetworkBackend::Preview { fixture } = &self.backend {
            fixture.cancel_network_generation(generation);
        }
    }

    pub(super) fn clear_v8_handles(&self) {
        for entry in self.sse.borrow_mut().values_mut() {
            entry.callbacks = StreamCallbacks::default();
        }
        for entry in self.ws.borrow_mut().values_mut() {
            entry.callbacks = StreamCallbacks::default();
        }
    }

    pub(super) fn has_events(&self, generation: u64) -> bool {
        let mut ready = self.ready.borrow_mut();
        if ready.is_some() || !self.local_events.borrow().is_empty() {
            return true;
        }
        match &self.backend {
            NetworkBackend::Preview { fixture } => fixture.has_network_delivery(generation),
            NetworkBackend::Live { .. } => {
                *ready = self.poll_live_round_robin(generation);
                ready.is_some()
            }
        }
    }

    pub(super) fn next_event(&self, generation: u64) -> Option<NetworkEvent> {
        if let Some(ev) = self.ready.borrow_mut().take() {
            return Some(ev);
        }
        if let Some(ev) = self.local_events.borrow_mut().pop_front() {
            return Some(ev);
        }
        match &self.backend {
            NetworkBackend::Preview { fixture } => fixture.take_network().map(from_delivery),
            NetworkBackend::Live { .. } => self.poll_live_round_robin(generation),
        }
    }

    /// Fair per-registration round-robin poll across active HTTP, SSE, and WebSocket handles.
    fn poll_live_round_robin(&self, generation: u64) -> Option<NetworkEvent> {
        enum PollKind {
            Http,
            Sse,
            Ws,
        }

        let after = self.poll_cursor.get();
        let http = self.http.borrow();
        let sse = self.sse.borrow();
        let ws = self.ws.borrow();
        for (lower, upper) in [(Excluded(after), Unbounded), (Unbounded, Included(after))] {
            let mut http = http.range((lower, upper)).peekable();
            let mut sse = sse.range((lower, upper)).peekable();
            let mut ws = ws.range((lower, upper)).peekable();
            loop {
                let next = [
                    http.peek().map(|&(&id, _)| (id, PollKind::Http)),
                    sse.peek().map(|&(&id, _)| (id, PollKind::Sse)),
                    ws.peek().map(|&(&id, _)| (id, PollKind::Ws)),
                ]
                .into_iter()
                .flatten()
                .min_by_key(|&(id, _)| id);
                let Some((id, kind)) = next else {
                    break;
                };
                let event = match kind {
                    PollKind::Http => http
                        .next()
                        .and_then(|(_, e)| e.handle.as_ref()?.try_recv())
                        .map(|ev| match ev {
                            HttpEvent::Head(head) => NetworkEvent::HttpHead {
                                generation,
                                id,
                                head,
                            },
                            HttpEvent::Chunk { data, .. } => NetworkEvent::HttpChunk {
                                generation,
                                id,
                                data,
                            },
                            HttpEvent::End => NetworkEvent::HttpEnd { generation, id },
                            HttpEvent::Error(error) => NetworkEvent::HttpError {
                                generation,
                                id,
                                error,
                            },
                        }),
                    PollKind::Sse => sse
                        .next()
                        .and_then(|(_, e)| e.handle.as_ref()?.try_recv())
                        .map(|ev| match ev {
                            SseEvent::Open {
                                status,
                                url,
                                headers,
                            } => NetworkEvent::SseOpen {
                                generation,
                                id,
                                status,
                                url,
                                headers,
                            },
                            SseEvent::Message { message, .. } => NetworkEvent::SseMessage {
                                generation,
                                id,
                                message,
                            },
                            SseEvent::Error(error) => NetworkEvent::SseError {
                                generation,
                                id,
                                error,
                            },
                            SseEvent::Close => NetworkEvent::SseClose { generation, id },
                        }),
                    PollKind::Ws => ws.next().and_then(|(_, e)| {
                        let event = e.handle.as_ref()?.try_recv()?;
                        Some(match event {
                            WebSocketEvent::Open { protocol } => NetworkEvent::WsOpen {
                                generation,
                                id,
                                url: e.url.clone(),
                                protocol,
                            },
                            WebSocketEvent::Message {
                                payload: InboundPayload::Text(text),
                                ..
                            } => NetworkEvent::WsText {
                                generation,
                                id,
                                text,
                            },
                            WebSocketEvent::Message {
                                payload: InboundPayload::Binary(data),
                                ..
                            } => NetworkEvent::WsBinary {
                                generation,
                                id,
                                data,
                            },
                            WebSocketEvent::Error(error) => NetworkEvent::WsError {
                                generation,
                                id,
                                error,
                            },
                            WebSocketEvent::Close { code, reason, .. } => NetworkEvent::WsClose {
                                generation,
                                id,
                                code,
                                reason,
                            },
                        })
                    }),
                };
                if event.is_some() {
                    self.poll_cursor.set(id);
                    return event;
                }
            }
        }
        None
    }
}

fn from_delivery(delivery: NetworkDelivery) -> NetworkEvent {
    match delivery {
        NetworkDelivery::HttpHead {
            generation,
            id,
            head,
        } => NetworkEvent::HttpHead {
            generation,
            id,
            head,
        },
        NetworkDelivery::HttpChunk {
            generation,
            id,
            data,
        } => NetworkEvent::HttpChunk {
            generation,
            id,
            data,
        },
        NetworkDelivery::HttpEnd { generation, id } => NetworkEvent::HttpEnd { generation, id },
        NetworkDelivery::HttpError {
            generation,
            id,
            error,
        } => NetworkEvent::HttpError {
            generation,
            id,
            error,
        },
        NetworkDelivery::SseOpen {
            generation,
            id,
            status,
            url,
            headers,
        } => NetworkEvent::SseOpen {
            generation,
            id,
            status,
            url,
            headers,
        },
        NetworkDelivery::SseMessage {
            generation,
            id,
            message,
        } => NetworkEvent::SseMessage {
            generation,
            id,
            message,
        },
        NetworkDelivery::SseError {
            generation,
            id,
            error,
        } => NetworkEvent::SseError {
            generation,
            id,
            error,
        },
        NetworkDelivery::SseClose { generation, id } => NetworkEvent::SseClose { generation, id },
        NetworkDelivery::WsOpen {
            generation,
            id,
            url,
            protocol,
        } => NetworkEvent::WsOpen {
            generation,
            id,
            url,
            protocol,
        },
        NetworkDelivery::WsText {
            generation,
            id,
            text,
        } => NetworkEvent::WsText {
            generation,
            id,
            text,
        },
        NetworkDelivery::WsBinary {
            generation,
            id,
            data,
        } => NetworkEvent::WsBinary {
            generation,
            id,
            data,
        },
        NetworkDelivery::WsError {
            generation,
            id,
            error,
        } => NetworkEvent::WsError {
            generation,
            id,
            error,
        },
        NetworkDelivery::WsClose {
            generation,
            id,
            code,
            reason,
        } => NetworkEvent::WsClose {
            generation,
            id,
            code,
            reason,
        },
    }
}

fn throw_network_error(s: &mut v8::PinScope<'_, '_>, err: &NetworkError) -> PendingException {
    throw_service_error(s, err.code, &err.message)
}

fn optional_number_prop<'s>(
    s: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    key: &str,
) -> JsResult<Option<f64>> {
    let value = get_prop(s, obj, key)?;
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        expect_f64(s, value).map(Some)
    }
}

fn optional_callback<'s>(
    s: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    key: &str,
) -> JsResult<Option<v8::Local<'s, v8::Function>>> {
    let value = get_prop(s, obj, key)?;
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        expect_function(s, value).map(Some)
    }
}

fn parse_headers<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<Vec<(String, String)>> {
    if value.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if let Ok(array) = v8::Local::<v8::Array>::try_from(value) {
        for idx in 0..array.length() {
            let item = array.get_index(s, idx).ok_or(PendingException)?;
            let pair = v8::Local::<v8::Array>::try_from(item).map_err(|_| {
                throw_type_error(s, "headers array entries must be [name, value] tuples")
            })?;
            if pair.length() != 2 {
                return Err(throw_type_error(s, "headers tuple must have length 2"));
            }
            let key = pair.get_index(s, 0).ok_or(PendingException)?;
            let key = expect_string(s, key)?;
            let val = pair.get_index(s, 1).ok_or(PendingException)?;
            out.push((key, expect_string(s, val)?));
        }
    } else if let Ok(obj) = v8::Local::<v8::Object>::try_from(value) {
        let names = obj
            .get_own_property_names(
                s,
                v8::GetPropertyNamesArgsBuilder::new()
                    .property_filter(
                        v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_SYMBOLS,
                    )
                    .key_conversion(v8::KeyConversionMode::ConvertToString)
                    .build(),
            )
            .ok_or(PendingException)?;
        for idx in 0..names.length() {
            let key = names.get_index(s, idx).ok_or(PendingException)?;
            let val = obj.get(s, key).ok_or(PendingException)?;
            if !val.is_null_or_undefined() {
                out.push((expect_string(s, key)?, expect_string(s, val)?));
            }
        }
    } else {
        return Err(throw_type_error(
            s,
            "headers must be an object or array of [name, value] pairs",
        ));
    }
    Ok(out)
}

fn parse_body(s: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>) -> JsResult<Vec<u8>> {
    if value.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let limit_error = |s: &mut v8::PinScope<'_, '_>| {
        throw_service_error(
            s,
            "E_LIMIT",
            &format!("request body exceeds limit of {MAX_REQUEST_BODY_BYTES} bytes"),
        )
    };
    if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
        let len = text.utf8_length(s);
        if len > MAX_REQUEST_BODY_BYTES {
            return Err(limit_error(s));
        }
        return string_to_utf8(s, text, len).map(String::into_bytes);
    }
    if let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(value) {
        if view.byte_length() > MAX_REQUEST_BODY_BYTES {
            return Err(limit_error(s));
        }
        return read_uint8_array(s, view, MAX_REQUEST_BODY_BYTES, "request body Uint8Array");
    }
    Err(throw_type_error(
        s,
        "request body must be a string or Uint8Array",
    ))
}

fn set_text<'s>(
    s: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    key: &str,
    text: &str,
) -> JsResult<()> {
    let text = alloc_string(s, text)?;
    set_prop(s, obj, key, text.into())
}

fn headers_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    headers: &[(String, String)],
) -> JsResult<v8::Local<'s, v8::Object>> {
    let obj = v8::Object::new(s);
    for (key, val) in headers {
        set_text(s, obj, key, val)?;
    }
    Ok(obj)
}

fn body_value<'s>(
    s: &mut v8::PinScope<'s, '_>,
    kind: BodyDrainKind,
    bytes: &[u8],
) -> JsResult<v8::Local<'s, v8::Value>> {
    match kind {
        BodyDrainKind::Bytes => alloc_bytes(s, bytes).map(Into::into),
        BodyDrainKind::Text => alloc_string(s, &String::from_utf8_lossy(bytes)).map(Into::into),
        BodyDrainKind::Json => parse_json_bytes(s, String::from_utf8_lossy(bytes).as_bytes()),
    }
}

fn completed_drain<'s>(
    s: &mut v8::PinScope<'s, '_>,
    kind: BodyDrainKind,
) -> JsResult<v8::Local<'s, v8::Promise>> {
    let resolver = new_resolver(s)?;
    let outcome = {
        v8::tc_scope!(let tc, s);
        tc.set_capture_message(false);
        let result = body_value(tc, kind, &[]);
        if tc.has_terminated() {
            tc.rethrow();
            return Err(PendingException);
        }
        match result {
            Ok(value) => Ok(value),
            Err(PendingException) => {
                let caught = tc.exception().ok_or(PendingException)?;
                if is_array_buffer_quota_error(tc, caught) || tc.has_terminated() {
                    tc.rethrow();
                    return Err(PendingException);
                }
                tc.reset();
                Err(caught)
            }
        }
    };
    match outcome {
        Ok(value) => resolve(s, resolver, value)?,
        Err(caught) => reject(s, resolver, caught)?,
    }
    Ok(resolver.get_promise(s))
}

fn call_callback<'s>(
    s: &mut v8::PinScope<'s, '_>,
    callback: v8::Local<'s, v8::Function>,
    args: &[v8::Local<'s, v8::Value>],
) -> JsResult<()> {
    let receiver = v8::undefined(s);
    callback
        .call(s, receiver.into(), args)
        .ok_or(PendingException)?;
    Ok(())
}

impl Work {
    pub(crate) fn begin_staged_network(&self) {
        self.network.begin_staged_mount();
    }

    pub(crate) fn commit_staged_network(&self) {
        self.network
            .commit_staged_mount(self.generation, &self.wake);
    }

    pub(crate) fn next_network_event(&self) -> Option<NetworkEvent> {
        if self.mode.get() != Mode::Mounted {
            return None;
        }
        self.network.next_event(self.generation)
    }

    pub(super) fn install_network<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "httpRequest", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            Ok(owner(&weak, s)?.start_http(s, options)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openEventStream", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            let callbacks = expect_object(s, args.get(1))?;
            Ok(owner(&weak, s)?.start_sse(s, options, callbacks)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "connectWebSocket", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            let callbacks = expect_object(s, args.get(1))?;
            Ok(owner(&weak, s)?.start_ws(s, options, callbacks)?.into())
        })
    }

    fn start_http<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        if self.network.http.borrow().len() >= MAX_CONCURRENT_HTTP {
            return Err(throw_service_error(
                s,
                "E_LIMIT",
                "concurrent HTTP request limit reached",
            ));
        }
        let url = get_prop(s, options, "url")?;
        let url = expect_string(s, url)?;
        let method = get_prop(s, options, "method")?;
        let method = optional_string(s, method)?.unwrap_or_else(|| "GET".into());
        let headers = get_prop(s, options, "headers")?;
        let headers = parse_headers(s, headers)?;
        let body = get_prop(s, options, "body")?;
        let body = parse_body(s, body)?;
        let timeout_ms = optional_number_prop(s, options, "timeoutMs")?
            .map(|n| n.clamp(100.0, 300_000.0) as u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let max_response_bytes = optional_number_prop(s, options, "maxResponseBytes")?
            .map(|n| n.max(1.0) as usize)
            .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES);
        let max_redirects = optional_number_prop(s, options, "maxRedirects")?
            .map(|n| n.clamp(0.0, 10.0) as u8)
            .unwrap_or(DEFAULT_MAX_REDIRECTS);

        // Pre-DNS / pre-fixture origin policy authorization (user gesture never grants network authority).
        self.network
            .policy
            .authorize_http(&url)
            .map_err(|err| throw_network_error(s, &err))?;

        let id = self.id(s)?;
        let (head_slot, head_promise, _) =
            self.slots.alloc(s, SlotSpec::covered(ClockTag::Virtual))?;
        let spec = HttpRequestSpec {
            method,
            url,
            headers,
            body,
            timeout_ms,
            max_response_bytes,
            max_redirects,
        };
        self.network.http.borrow_mut().insert(
            id,
            HttpEntry {
                head: Some(head_slot),
                chunk: None,
                drain: None,
                content_length: None,
                handle: None,
                staged_pulls: 0,
            },
        );
        if self.network.staging.get() {
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::StartHttp { id, spec });
        } else {
            self.network
                .dispatch_http(self.generation, id, spec, &self.wake);
        }

        let handle_obj = v8::Object::new(s);
        set_prop(s, handle_obj, "headPromise", head_promise.into())?;
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "readChunk", move |s, _| {
            Ok(owner(&weak, s)?.pull_http_chunk(s, id)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "drainBody", move |s, args| {
            let kind = expect_string(s, args.get(0))?;
            Ok(owner(&weak, s)?.drain_http_body(s, id, &kind)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "cancel", move |s, _| {
            if let Some(owner) = weak.upgrade() {
                owner.cancel_http(s, id)?;
            }
            Ok(v8::undefined(s).into())
        })?;
        Ok(handle_obj)
    }

    fn pull_http_chunk<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        id: u64,
    ) -> JsResult<v8::Local<'s, v8::Promise>> {
        let mut map = self.network.http.borrow_mut();
        let Some(entry) = map.get_mut(&id) else {
            drop(map);
            let resolver = new_resolver(s)?;
            let value = v8::null(s);
            resolve(s, resolver, value.into())?;
            return Ok(resolver.get_promise(s));
        };
        if entry.chunk.is_some() || entry.drain.is_some() {
            drop(map);
            return Err(throw_service_error(
                s,
                "E_PROTOCOL",
                "concurrent readChunk calls on the same HTTP response are not allowed",
            ));
        }
        let (chunk_slot, promise, _) = self.slots.alloc(s, SlotSpec::covered(ClockTag::Virtual))?;
        entry.chunk = Some(chunk_slot);
        if self.network.staging.get() {
            entry.staged_pulls += 1;
            drop(map);
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::PullHttp { id });
        } else {
            drop(map);
            self.network.dispatch_http_pull(id);
        }
        Ok(promise)
    }

    fn drain_http_body<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        id: u64,
        raw_kind: &str,
    ) -> JsResult<v8::Local<'s, v8::Promise>> {
        let kind = match raw_kind {
            "bytes" => BodyDrainKind::Bytes,
            "text" => BodyDrainKind::Text,
            "json" => BodyDrainKind::Json,
            _ => {
                return Err(throw_type_error(
                    s,
                    "drainBody kind must be 'bytes', 'text', or 'json'",
                ));
            }
        };
        let mut map = self.network.http.borrow_mut();
        let Some(entry) = map.get_mut(&id) else {
            drop(map);
            return completed_drain(s, kind);
        };
        if entry.chunk.is_some() || entry.drain.is_some() {
            drop(map);
            return Err(throw_service_error(
                s,
                "E_PROTOCOL",
                "concurrent body reads on the same HTTP response are not allowed",
            ));
        }
        if entry
            .content_length
            .is_some_and(|len| len > MAX_MATERIALIZED_RESPONSE_BYTES as u64)
        {
            let removed = map.remove(&id).expect("entry exists");
            drop(map);
            if let Some(head) = removed.head {
                self.slots.drop_silently(head, &self.images);
            }
            if let Some(handle) = removed.handle {
                handle.cancel();
            }
            if let NetworkBackend::Preview { fixture } = &self.network.backend {
                fixture.cancel_network_fixture(id);
            }
            let resolver = new_resolver(s)?;
            let js_err = service_error(
                s,
                "E_LIMIT",
                &format!(
                    "HTTP whole-body materialization exceeds {MAX_MATERIALIZED_RESPONSE_BYTES} bytes; consume large responses incrementally with readChunk()"
                ),
            )?;
            reject(s, resolver, js_err.into())?;
            return Ok(resolver.get_promise(s));
        }
        let (drain_slot, promise, _) = self.slots.alloc(s, SlotSpec::covered(ClockTag::Virtual))?;
        entry.drain = Some(PendingBodyDrain {
            kind,
            accumulated: Vec::new(),
            slot: drain_slot,
        });
        if self.network.staging.get() {
            entry.staged_pulls += 1;
            drop(map);
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::PullHttp { id });
        } else {
            drop(map);
            self.network.dispatch_http_pull(id);
        }
        Ok(promise)
    }

    fn cancel_http(&self, s: &mut v8::PinScope<'_, '_>, id: u64) -> JsResult<()> {
        let removed = self.network.http.borrow_mut().remove(&id);
        let Some(entry) = removed else {
            return Ok(());
        };
        if let Some(handle) = entry.handle {
            handle.cancel();
        }
        if let NetworkBackend::Preview { fixture } = &self.network.backend {
            fixture.cancel_network_fixture(id);
        }
        if let Some(head) = entry.head {
            self.cancel_slot(s, head, "HTTP request cancelled")?;
        }
        if let Some(chunk) = entry.chunk {
            self.cancel_slot(s, chunk, "HTTP request cancelled")?;
        }
        if let Some(drain) = entry.drain {
            self.cancel_slot(s, drain.slot, "HTTP request cancelled")?;
        }
        Ok(())
    }

    fn start_sse<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
        callbacks: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        if self.network.sse.borrow().len() >= MAX_CONCURRENT_SSE {
            return Err(throw_service_error(
                s,
                "E_LIMIT",
                "concurrent event stream limit reached",
            ));
        }
        let url = get_prop(s, options, "url")?;
        let url = expect_string(s, url)?;
        let headers = get_prop(s, options, "headers")?;
        let headers = parse_headers(s, headers)?;
        let last_event_id = get_prop(s, options, "lastEventId")?;
        let last_event_id = optional_string(s, last_event_id)?;
        let timeout_ms = optional_number_prop(s, options, "timeoutMs")?
            .map(|n| n.clamp(100.0, 300_000.0) as u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let max_event_bytes = optional_number_prop(s, options, "maxEventBytes")?
            .map(|n| n.max(1.0) as usize)
            .unwrap_or(DEFAULT_MAX_SSE_EVENT_BYTES);
        let max_redirects = optional_number_prop(s, options, "maxRedirects")?
            .map(|n| n.clamp(0.0, 10.0) as u8)
            .unwrap_or(DEFAULT_MAX_REDIRECTS);

        let callbacks = StreamCallbacks::new(s, callbacks)?;

        self.network
            .policy
            .authorize_http(&url)
            .map_err(|err| throw_network_error(s, &err))?;

        let id = self.id(s)?;
        let spec = EventStreamSpec {
            url,
            headers,
            last_event_id,
            timeout_ms,
            max_event_bytes,
            max_redirects,
        };
        self.network.sse.borrow_mut().insert(
            id,
            SseEntry {
                callbacks,
                handle: None,
            },
        );
        if self.network.staging.get() {
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::StartSse { id, spec });
        } else {
            self.network
                .dispatch_sse(self.generation, id, spec, &self.wake);
        }

        let handle_obj = v8::Object::new(s);
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "close", move |s, _| {
            if let Some(owner) = weak.upgrade() {
                owner.close_sse(id);
            }
            Ok(v8::undefined(s).into())
        })?;
        Ok(handle_obj)
    }

    fn close_sse(&self, id: u64) {
        if let Some(entry) = self.network.sse.borrow_mut().remove(&id)
            && let Some(handle) = entry.handle
        {
            handle.close();
        }
        if let NetworkBackend::Preview { fixture } = &self.network.backend {
            fixture.cancel_network_fixture(id);
        }
    }

    fn start_ws<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
        callbacks: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        if self.network.ws.borrow().len() >= MAX_CONCURRENT_WS {
            return Err(throw_service_error(
                s,
                "E_LIMIT",
                "concurrent WebSocket limit reached",
            ));
        }
        let url = get_prop(s, options, "url")?;
        let url = expect_string(s, url)?;
        let headers = get_prop(s, options, "headers")?;
        let headers = parse_headers(s, headers)?;
        let protocols_value = get_prop(s, options, "protocols")?;
        let mut protocols = Vec::new();
        if !protocols_value.is_null_or_undefined() {
            let array = expect_array(s, protocols_value)?;
            for idx in 0..array.length() {
                let item = array.get_index(s, idx).ok_or(PendingException)?;
                protocols.push(expect_string(s, item)?);
            }
        }
        let timeout_ms = optional_number_prop(s, options, "timeoutMs")?
            .map(|n| n.clamp(100.0, 300_000.0) as u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        let max_message_bytes = optional_number_prop(s, options, "maxMessageBytes")?
            .map(|n| n.max(1.0) as usize)
            .unwrap_or(DEFAULT_MAX_WS_MESSAGE_BYTES);
        let max_outbound_bytes = optional_number_prop(s, options, "maxOutboundBytes")?
            .map(|n| n.max(1.0) as usize)
            .unwrap_or(DEFAULT_MAX_WS_OUTBOUND_BYTES);

        let callbacks = StreamCallbacks::new(s, callbacks)?;

        self.network
            .policy
            .authorize_ws(&url)
            .map_err(|err| throw_network_error(s, &err))?;

        let id = self.id(s)?;
        let spec = WebSocketSpec {
            url: url.clone(),
            headers,
            protocols,
            timeout_ms,
            max_message_bytes,
            max_outbound_bytes,
        };
        self.network.ws.borrow_mut().insert(
            id,
            WsEntry {
                url,
                callbacks,
                handle: None,
                staged_bytes: 0,
                max_outbound_bytes,
            },
        );
        if self.network.staging.get() {
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::StartWs { id, spec });
        } else {
            self.network
                .dispatch_ws(self.generation, id, spec, &self.wake);
        }

        let handle_obj = v8::Object::new(s);
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "sendText", move |s, args| {
            let text = expect_string(s, args.get(0))?;
            owner(&weak, s)?.ws_send_text(s, id, text)?;
            Ok(v8::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "sendBinary", move |s, args| {
            owner(&weak, s)?.ws_send_binary(s, id, args.get(0))?;
            Ok(v8::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, handle_obj, "close", move |s, args| {
            let code = if args.length() > 0 {
                expect_f64(s, args.get(0))?.clamp(1000.0, 4999.0) as u16
            } else {
                1000
            };
            let reason = if args.length() > 1 {
                expect_string(s, args.get(1))?
            } else {
                String::new()
            };
            if let Some(owner) = weak.upgrade() {
                owner.ws_close(id, code, reason);
            }
            Ok(v8::undefined(s).into())
        })?;
        Ok(handle_obj)
    }

    fn ws_send_text(&self, s: &mut v8::PinScope<'_, '_>, id: u64, text: String) -> JsResult<()> {
        if self.network.staging.get() {
            let mut map = self.network.ws.borrow_mut();
            let Some(entry) = map.get_mut(&id) else {
                drop(map);
                return Err(throw_service_error(s, "E_CLOSED", "WebSocket is closed"));
            };
            if entry.staged_bytes.saturating_add(text.len()) > entry.max_outbound_bytes {
                drop(map);
                return Err(throw_service_error(
                    s,
                    "E_BACKPRESSURE",
                    "WebSocket outbound send queue is full",
                ));
            }
            entry.staged_bytes += text.len();
            drop(map);
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::WsSendText { id, text });
            return Ok(());
        }
        self.network
            .dispatch_ws_send_text(id, text)
            .map_err(|err| throw_network_error(s, &err))
    }

    fn ws_send_binary(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        id: u64,
        value: v8::Local<'_, v8::Value>,
    ) -> JsResult<()> {
        let view = v8::Local::<v8::Uint8Array>::try_from(value)
            .map_err(|_| throw_type_error(s, "WebSocket binary payload must be a Uint8Array"))?;
        if self.network.staging.get() {
            let mut map = self.network.ws.borrow_mut();
            let Some(entry) = map.get_mut(&id) else {
                drop(map);
                return Err(throw_service_error(s, "E_CLOSED", "WebSocket is closed"));
            };
            let remaining = entry.max_outbound_bytes.saturating_sub(entry.staged_bytes);
            if view.byte_length() > remaining {
                drop(map);
                return Err(throw_service_error(
                    s,
                    "E_BACKPRESSURE",
                    "WebSocket outbound send queue is full",
                ));
            }
            let bytes = read_uint8_array(s, view, remaining, "WebSocket binary Uint8Array")?;
            entry.staged_bytes += bytes.len();
            drop(map);
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::WsSendBinary { id, bytes });
            return Ok(());
        }
        // Live transport and preview fixtures enforce their own outbound queue limits.
        let bytes = read_uint8_array(s, view, usize::MAX, "WebSocket binary Uint8Array")?;
        self.network
            .dispatch_ws_send_binary(id, bytes)
            .map_err(|err| throw_network_error(s, &err))
    }

    fn ws_close(&self, id: u64, code: u16, reason: String) {
        if self.network.staging.get() {
            self.network.ws.borrow_mut().remove(&id);
            self.network
                .staged_ops
                .borrow_mut()
                .push_back(StagedOp::WsClose { id, code, reason });
        } else {
            self.network.dispatch_ws_close(id, code, reason);
        }
    }

    /// Settles one network event, checking session generation and live registration
    /// immediately before invoking JS so retired or cancelled streams receive zero callbacks.
    pub(crate) fn settle_network_event<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        event: NetworkEvent,
    ) -> JsResult<()> {
        if self.mode.get() != Mode::Mounted {
            return Ok(());
        }
        match event {
            NetworkEvent::HttpHead {
                generation,
                id,
                head,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let content_length = head
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<u64>().ok());
                let slot = self
                    .network
                    .http
                    .borrow_mut()
                    .get_mut(&id)
                    .and_then(|entry| {
                        entry.content_length = content_length;
                        entry.head.take()
                    });
                let Some(slot) = slot else {
                    return Ok(());
                };
                self.resolve_slot_with(s, slot, |s| {
                    let obj = v8::Object::new(s);
                    let status = v8::Integer::new(s, i32::from(head.status));
                    set_prop(s, obj, "status", status.into())?;
                    set_text(s, obj, "statusText", &head.status_text)?;
                    set_text(s, obj, "url", &head.url)?;
                    let redirected = v8::Boolean::new(s, head.redirected);
                    set_prop(s, obj, "redirected", redirected.into())?;
                    let headers = headers_to_js(s, &head.headers)?;
                    set_prop(s, obj, "headers", headers.into())?;
                    Ok(obj.into())
                })?;
                Ok(())
            }
            NetworkEvent::HttpChunk {
                generation,
                id,
                data,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                enum ChunkAction {
                    None,
                    ResolveChunk(PromiseSlot),
                    ContinueDrain,
                    OverflowDrain(Box<HttpEntry>),
                }
                let action = {
                    let mut map = self.network.http.borrow_mut();
                    match map.get_mut(&id) {
                        None => ChunkAction::None,
                        Some(entry) if entry.drain.is_some() => {
                            let overflow = entry.drain.as_ref().is_some_and(|drain| {
                                drain.accumulated.len().saturating_add(data.len())
                                    > MAX_MATERIALIZED_RESPONSE_BYTES
                            });
                            if overflow {
                                ChunkAction::OverflowDrain(Box::new(
                                    map.remove(&id).expect("entry exists"),
                                ))
                            } else {
                                entry
                                    .drain
                                    .as_mut()
                                    .expect("drain present")
                                    .accumulated
                                    .extend_from_slice(&data);
                                ChunkAction::ContinueDrain
                            }
                        }
                        Some(entry) => match entry.chunk.take() {
                            Some(slot) => ChunkAction::ResolveChunk(slot),
                            None => ChunkAction::None,
                        },
                    }
                };
                match action {
                    ChunkAction::None => Ok(()),
                    ChunkAction::ResolveChunk(slot) => {
                        self.resolve_slot_with(s, slot, |s| alloc_bytes(s, &data).map(Into::into))?;
                        Ok(())
                    }
                    ChunkAction::ContinueDrain => {
                        self.network.dispatch_http_pull(id);
                        Ok(())
                    }
                    ChunkAction::OverflowDrain(entry) => {
                        if let Some(handle) = entry.handle {
                            handle.cancel();
                        }
                        if let NetworkBackend::Preview { fixture } = &self.network.backend {
                            fixture.cancel_network_fixture(id);
                        }
                        if let Some(head) = entry.head {
                            self.slots.drop_silently(head, &self.images);
                        }
                        if let Some(chunk) = entry.chunk {
                            self.slots.drop_silently(chunk, &self.images);
                        }
                        if let Some(drain) = entry.drain {
                            self.reject_slot_error(
                                s,
                                drain.slot,
                                "E_LIMIT",
                                &format!(
                                    "HTTP whole-body materialization exceeds {MAX_MATERIALIZED_RESPONSE_BYTES} bytes; consume large responses incrementally with readChunk()"
                                ),
                            )?;
                        }
                        Ok(())
                    }
                }
            }
            NetworkEvent::HttpEnd { generation, id } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.http.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(head) = entry.head {
                    self.slots.drop_silently(head, &self.images);
                }
                if let Some(chunk) = entry.chunk {
                    let value = v8::null(s);
                    self.resolve_slot_value(s, chunk, value.into())?;
                }
                if let Some(drain) = entry.drain {
                    if drain.kind == BodyDrainKind::Json {
                        self.settle_slot_with(s, drain.slot, |_, s, _| {
                            body_value(s, drain.kind, &drain.accumulated)
                                .map(super::coordinator::Settled::Resolve)
                        })?;
                    } else {
                        self.resolve_slot_with(s, drain.slot, |s| {
                            body_value(s, drain.kind, &drain.accumulated)
                        })?;
                    }
                }
                Ok(())
            }
            NetworkEvent::HttpError {
                generation,
                id,
                error,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.http.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(head) = entry.head {
                    self.reject_slot_error(s, head, error.code, &error.message)?;
                }
                if let Some(chunk) = entry.chunk {
                    self.reject_slot_error(s, chunk, error.code, &error.message)?;
                }
                if let Some(drain) = entry.drain {
                    if error.code == "E_LIMIT" {
                        self.reject_slot_error(
                            s,
                            drain.slot,
                            "E_LIMIT",
                            &format!(
                                "HTTP whole-body materialization exceeds {MAX_MATERIALIZED_RESPONSE_BYTES} bytes; pass maxResponseBytes and consume large responses incrementally with readChunk()"
                            ),
                        )?;
                    } else {
                        self.reject_slot_error(s, drain.slot, error.code, &error.message)?;
                    }
                }
                Ok(())
            }
            NetworkEvent::SseOpen {
                generation,
                id,
                status,
                url,
                headers,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let cb = self
                    .network
                    .sse
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.callbacks.on_open.as_ref())
                    .map(|f| v8::Local::new(s, f));
                let Some(cb) = cb else {
                    return Ok(());
                };
                let info = v8::Object::new(s);
                let status = v8::Integer::new(s, i32::from(status));
                set_prop(s, info, "status", status.into())?;
                set_text(s, info, "url", &url)?;
                let headers = headers_to_js(s, &headers)?;
                set_prop(s, info, "headers", headers.into())?;
                call_callback(s, cb, &[info.into()])
            }
            NetworkEvent::SseMessage {
                generation,
                id,
                message,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let cb = self
                    .network
                    .sse
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.callbacks.on_message.as_ref())
                    .map(|f| v8::Local::new(s, f));
                let Some(cb) = cb else {
                    return Ok(());
                };
                let obj = v8::Object::new(s);
                set_text(s, obj, "event", &message.event)?;
                set_text(s, obj, "data", &message.data)?;
                if let Some(ev_id) = message.id {
                    set_text(s, obj, "id", &ev_id)?;
                }
                if let Some(retry_ms) = message.retry_ms {
                    let retry_ms = v8::Number::new(s, retry_ms as f64);
                    set_prop(s, obj, "retryMs", retry_ms.into())?;
                }
                call_callback(s, cb, &[obj.into()])
            }
            NetworkEvent::SseError {
                generation,
                id,
                error,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.sse.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(on_error) = entry.callbacks.on_error {
                    let cb = v8::Local::new(s, &on_error);
                    let js_err = service_error(s, error.code, &error.message)?;
                    call_callback(s, cb, &[js_err.into()])?;
                }
                Ok(())
            }
            NetworkEvent::SseClose { generation, id } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.sse.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(on_close) = entry.callbacks.on_close {
                    let cb = v8::Local::new(s, &on_close);
                    call_callback(s, cb, &[])?;
                }
                Ok(())
            }
            NetworkEvent::WsOpen {
                generation,
                id,
                url,
                protocol,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let cb = self
                    .network
                    .ws
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.callbacks.on_open.as_ref())
                    .map(|f| v8::Local::new(s, f));
                let Some(cb) = cb else {
                    return Ok(());
                };
                let info = v8::Object::new(s);
                set_text(s, info, "url", &url)?;
                let proto = match protocol {
                    Some(p) => alloc_string(s, &p)?.into(),
                    None => v8::null(s).into(),
                };
                set_prop(s, info, "protocol", proto)?;
                call_callback(s, cb, &[info.into()])
            }
            NetworkEvent::WsText {
                generation,
                id,
                text,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let cb = self
                    .network
                    .ws
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.callbacks.on_message.as_ref())
                    .map(|f| v8::Local::new(s, f));
                let Some(cb) = cb else {
                    return Ok(());
                };
                let msg = v8::Object::new(s);
                set_text(s, msg, "kind", "text")?;
                set_text(s, msg, "data", &text)?;
                call_callback(s, cb, &[msg.into()])
            }
            NetworkEvent::WsBinary {
                generation,
                id,
                data,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let cb = self
                    .network
                    .ws
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.callbacks.on_message.as_ref())
                    .map(|f| v8::Local::new(s, f));
                let Some(cb) = cb else {
                    return Ok(());
                };
                let msg = v8::Object::new(s);
                set_text(s, msg, "kind", "binary")?;
                let bytes = alloc_bytes(s, &data)?;
                set_prop(s, msg, "data", bytes.into())?;
                call_callback(s, cb, &[msg.into()])
            }
            NetworkEvent::WsError {
                generation,
                id,
                error,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.ws.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(on_error) = entry.callbacks.on_error {
                    let cb = v8::Local::new(s, &on_error);
                    let js_err = service_error(s, error.code, &error.message)?;
                    call_callback(s, cb, &[js_err.into()])?;
                }
                Ok(())
            }
            NetworkEvent::WsClose {
                generation,
                id,
                code,
                reason,
            } => {
                if generation != self.generation {
                    return Ok(());
                }
                let removed = self.network.ws.borrow_mut().remove(&id);
                let Some(entry) = removed else {
                    return Ok(());
                };
                if let Some(on_close) = entry.callbacks.on_close {
                    let cb = v8::Local::new(s, &on_close);
                    let info = v8::Object::new(s);
                    let code = v8::Integer::new(s, i32::from(code));
                    set_prop(s, info, "code", code.into())?;
                    set_text(s, info, "reason", &reason)?;
                    call_callback(s, cb, &[info.into()])?;
                }
                Ok(())
            }
        }
    }
}
