//! Isolated background JavaScript compute workers.
//!
//! Each live worker owns a dedicated OS thread and a dedicated Ibex VM
//! with zero UI bridge, zero Solid graph, zero inherited host capabilities, and
//! no inbound native handles. Workers exchange bounded plain JSON values,
//! bounded binary `Uint8Array` payloads, or raw RGBA8 rasters (`postImagePixels`)
//! whose host `ImageHandle`s remain strictly bound to the producing worker's
//! lifetime. In deterministic preview mode, the exact same `WorkerEngine` runs
//! in lockstep quanta on the owner thread.

#![forbid(unsafe_code)]

use js_runtime::{
    Diagnostic, DiagnosticKind, JsResult, JsRuntime, PendingException, RejectionPolicy,
    RuntimeLimits,
    helpers::{
        alloc_bytes, alloc_string, get_prop, new_closure, parse_json_bytes, read_uint8_array,
        read_uint8_array_arc_vec, set_method, set_prop, throw_range_error, throw_type_error,
    },
    js,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fmt,
    ops::ControlFlow,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

pub const MAX_WORKERS_PER_SESSION: usize = 8;
pub const MIN_WORKER_HEAP_BYTES: usize = js_runtime::MIN_MEMORY_LIMIT_BYTES;
pub const DEFAULT_WORKER_HEAP_BYTES: usize = 32 * 1024 * 1024;
/// Default worker JS budget under the Extended profile.
pub const EXTENDED_DEFAULT_WORKER_HEAP_BYTES: usize = 64 * 1024 * 1024;
pub const STANDARD_MAX_WORKER_HEAP_BYTES: usize = 64 * 1024 * 1024;
pub const EXTENDED_MAX_WORKER_HEAP_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_WORKER_HEAP_BYTES: usize = EXTENDED_MAX_WORKER_HEAP_BYTES;
pub const DEFAULT_AGGREGATE_SESSION_HEAP_BYTES: usize = 128 * 1024 * 1024;
pub const EXTENDED_AGGREGATE_SESSION_HEAP_BYTES: usize = 256 * 1024 * 1024;
pub const WORKER_STACK_BYTES: usize = 1024 * 1024;
pub const WORKER_OS_THREAD_STACK_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_MESSAGE_DEPTH: usize = 32;
/// Maximum binary `Uint8Array` payload exchanged per worker message under the Standard profile.
pub const STANDARD_MAX_BINARY_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum binary `Uint8Array` payload exchanged per worker message under the Extended profile.
pub const EXTENDED_MAX_BINARY_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum raw RGBA8 raster payload produced by `postImagePixels` (matches `registerImagePixels`).
pub const MAX_WORKER_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum width or height accepted by `postImagePixels` (matches `registerImagePixels`).
pub const MAX_WORKER_IMAGE_DIMENSION: u32 = 8192;
pub const INBOUND_MAILBOX_CAPACITY: usize = 32;
pub const OUTBOUND_MAILBOX_CAPACITY: usize = 32;
/// Maximum queued payload bytes per mailbox direction under Standard.
pub const DEFAULT_STANDARD_MAILBOX_BYTES: usize = 32 * 1024 * 1024;
/// Maximum queued payload bytes per mailbox direction under Extended.
pub const DEFAULT_EXTENDED_MAILBOX_BYTES: usize = 64 * 1024 * 1024;

/// Default worker turn timeout under the Standard profile (10 s).
pub const STANDARD_WORKER_TURN_TIMEOUT: Duration = Duration::from_secs(10);
/// Default worker turn timeout under the Extended profile (30 s).
pub const EXTENDED_WORKER_TURN_TIMEOUT: Duration = Duration::from_secs(30);
/// Smallest configurable worker turn timeout in milliseconds (100 ms).
pub const MIN_WORKER_TURN_TIMEOUT_MS: u64 = 100;
/// Largest configurable worker turn timeout in milliseconds (300 s).
pub const MAX_WORKER_TURN_TIMEOUT_MS: u64 = 300_000;
/// Worker module initialization timeout (2 s).
pub const WORKER_INIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Worker teardown cleanup deadline (500 ms).
pub const WORKER_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

pub fn default_turn_timeout() -> Duration {
    STANDARD_WORKER_TURN_TIMEOUT
}

pub fn default_init_timeout() -> Duration {
    WORKER_INIT_TIMEOUT
}

/// Owned error reported by an isolated compute worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerError {
    pub code: &'static str,
    pub message: String,
    pub stack: Option<String>,
}

impl WorkerError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            stack: None,
        }
    }

    fn from_diagnostic(diagnostic: Diagnostic) -> Self {
        let code = match diagnostic.kind {
            DiagnosticKind::Interrupted | DiagnosticKind::BudgetExceeded => "E_WORKER_TIMEOUT",
            _ if diagnostic.is_oom() => "E_WORKER_OOM",
            _ => "E_WORKER_EXCEPTION",
        };
        Self {
            code,
            message: diagnostic.message,
            stack: diagnostic.stack,
        }
    }
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorkerError {}

/// Bounded payload exchanged across a compute worker mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerPayload {
    /// Serialized plain JSON value (<= 64 KiB, depth <= 32).
    Json(String),
    /// Copied `Uint8Array` bytes bounded by `ResourceProfile` (4 MiB Standard / 16 MiB Extended).
    Binary(Vec<u8>),
    /// Worker-produced tightly packed RGBA8 pixels registered directly as a
    /// worker-lifetime-bound native `ImageHandle` without entering the Owner-thread JS heap.
    ImagePixels {
        width: u32,
        height: u32,
        premultiplied: bool,
        pixels: Arc<Vec<u8>>,
    },
}

impl WorkerPayload {
    fn byte_len(&self) -> usize {
        match self {
            Self::Json(raw) => raw.len(),
            Self::Binary(bytes) => bytes.len(),
            Self::ImagePixels { pixels, .. } => pixels.len(),
        }
    }
}

fn inbound_full() -> WorkerError {
    WorkerError::new("E_BACKPRESSURE", "worker inbound mailbox is full")
}

fn outbound_full() -> WorkerError {
    WorkerError::new("E_BACKPRESSURE", "worker outbound mailbox is full")
}

/// Owner-thread inbound mailbox, also used before a staged worker is activated.
pub struct WorkerInbox {
    messages: VecDeque<WorkerPayload>,
    bytes: usize,
    limit_bytes: usize,
}

impl WorkerInbox {
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            messages: VecDeque::new(),
            bytes: 0,
            limit_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Enqueue a payload that has already passed per-message validation.
    pub fn push(&mut self, payload: WorkerPayload) -> Result<(), WorkerError> {
        let bytes = payload.byte_len();
        if self.len() == INBOUND_MAILBOX_CAPACITY || bytes > self.limit_bytes - self.bytes {
            return Err(inbound_full());
        }
        self.bytes += bytes;
        self.messages.push_back(payload);
        Ok(())
    }

    fn pop(&mut self) -> Option<WorkerPayload> {
        let payload = self.messages.pop_front()?;
        self.bytes -= payload.byte_len();
        Some(payload)
    }

    /// Drop all queued payloads and return their credits.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.bytes = 0;
    }

    pub fn into_messages(self) -> impl Iterator<Item = WorkerPayload> {
        self.messages.into_iter()
    }
}

/// Event delivered from a compute worker to its owning session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerEvent {
    Message(WorkerPayload),
    Error(WorkerError),
    Terminated,
}

/// Deterministic virtual clock and PRNG seed for preview lockstep execution.
#[derive(Clone, Copy, Debug)]
pub struct DeterministicWorkerEnv {
    pub initial_epoch_ms: u64,
    pub rng_seed: u64,
    /// Seed for deterministic `crypto` byte stream in virtual-time mode.
    /// `None` (live and wall-clock preview) keeps OS CSPRNG.
    pub crypto_seed: Option<u64>,
}

/// Configuration for a verified compute worker module.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub name: String,
    pub module_id: String,
    pub source: String,
    pub bytecode: Option<Vec<u8>>,
    pub heap_limit_bytes: usize,
    pub max_binary_message_bytes: usize,
    /// In-flight payload bytes allowed independently in each mailbox direction.
    pub mailbox_limit_bytes: usize,
    pub turn_timeout: Duration,
    pub init_timeout: Duration,
    pub deterministic_env: Option<DeterministicWorkerEnv>,
}

impl WorkerConfig {
    pub fn new(
        name: impl Into<String>,
        module_id: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            module_id: module_id.into(),
            source: source.into(),
            bytecode: None,
            heap_limit_bytes: DEFAULT_WORKER_HEAP_BYTES,
            max_binary_message_bytes: STANDARD_MAX_BINARY_MESSAGE_BYTES,
            mailbox_limit_bytes: DEFAULT_STANDARD_MAILBOX_BYTES,
            turn_timeout: default_turn_timeout(),
            init_timeout: default_init_timeout(),
            deterministic_env: None,
        }
    }

    #[must_use]
    pub fn with_bytecode(mut self, bytecode: Vec<u8>) -> Self {
        self.bytecode = Some(bytecode);
        self
    }

    #[must_use]
    pub fn effective_heap_bytes(&self) -> usize {
        self.heap_limit_bytes
            .clamp(MIN_WORKER_HEAP_BYTES, MAX_WORKER_HEAP_BYTES)
    }
}

struct ByteBudget {
    limit_bytes: usize,
    used_bytes: AtomicUsize,
}

impl ByteBudget {
    fn new(limit_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            limit_bytes,
            used_bytes: AtomicUsize::new(0),
        })
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Option<ByteReservation> {
        self.used_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|&total| total <= self.limit_bytes)
            })
            .ok()?;
        Some(ByteReservation {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

struct ByteReservation {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl Drop for ByteReservation {
    fn drop(&mut self) {
        self.budget
            .used_bytes
            .fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

struct QueuedPayload {
    payload: WorkerPayload,
    reservation: ByteReservation,
}

impl QueuedPayload {
    fn new(payload: WorkerPayload, budget: &Arc<ByteBudget>) -> Option<Self> {
        let reservation = budget.reserve(payload.byte_len())?;
        Some(Self {
            payload,
            reservation,
        })
    }

    fn into_payload(self) -> WorkerPayload {
        drop(self.reservation);
        self.payload
    }
}

enum QueuedEvent {
    Message(QueuedPayload),
    Error(WorkerError),
    Terminated,
}

impl QueuedEvent {
    fn into_event(self) -> WorkerEvent {
        match self {
            Self::Message(queued) => WorkerEvent::Message(queued.into_payload()),
            Self::Error(error) => WorkerEvent::Error(error),
            Self::Terminated => WorkerEvent::Terminated,
        }
    }
}

/// Aggregate session-wide heap reservation shared across all workers in one session.
#[derive(Clone)]
pub struct WorkerSessionMemoryBudget {
    inner: Arc<ByteBudget>,
    workers: Arc<LiveWorkers>,
}

impl Default for WorkerSessionMemoryBudget {
    fn default() -> Self {
        Self::standard()
    }
}

impl WorkerSessionMemoryBudget {
    #[must_use]
    pub fn standard() -> Self {
        Self::new(DEFAULT_AGGREGATE_SESSION_HEAP_BYTES)
    }

    #[must_use]
    pub fn extended() -> Self {
        Self::new(EXTENDED_AGGREGATE_SESSION_HEAP_BYTES)
    }

    pub fn new(limit_bytes: usize) -> Self {
        Self {
            inner: ByteBudget::new(limit_bytes),
            workers: Arc::default(),
        }
    }

    pub fn try_reserve(&self, bytes: usize) -> Result<WorkerMemoryLease, WorkerError> {
        self.inner
            .reserve(bytes)
            .map(|reservation| WorkerMemoryLease {
                _reservation: reservation,
            })
            .ok_or_else(|| {
                WorkerError::new(
                    "E_RESOURCE_LIMIT",
                    format!(
                        "aggregate session worker heap budget ({} bytes) exceeded",
                        self.inner.limit_bytes
                    ),
                )
            })
    }

    pub fn reserved_bytes(&self) -> usize {
        self.inner.used_bytes.load(Ordering::Acquire)
    }

    /// Live workers still shutting down after an owner cancellation request.
    pub fn cancelling_workers(&self) -> usize {
        self.workers.cancelling.load(Ordering::Acquire)
    }
}

/// RAII reservation held until the worker's isolate is disposed.
pub struct WorkerMemoryLease {
    _reservation: ByteReservation,
}

/// Validates an inbound owner-to-worker payload against JSON or profile binary limits.
pub fn validate_inbound_payload(
    payload: &WorkerPayload,
    max_binary_bytes: usize,
) -> Result<(), WorkerError> {
    match payload {
        WorkerPayload::Json(raw) => validate_json_payload(raw),
        WorkerPayload::Binary(bytes) => {
            if bytes.len() > max_binary_bytes {
                Err(WorkerError::new(
                    "E_PAYLOAD_INVALID",
                    format!("worker binary message exceeds {max_binary_bytes} byte limit"),
                ))
            } else {
                Ok(())
            }
        }
        WorkerPayload::ImagePixels { .. } => Err(WorkerError::new(
            "E_PAYLOAD_INVALID",
            "image pixel payloads are only valid from worker to owner",
        )),
    }
}

/// Validates JSON syntax, byte size, and nesting depth without decoding strings or numbers.
pub fn validate_json_payload(raw: &str) -> Result<(), WorkerError> {
    if raw.len() > MAX_MESSAGE_BYTES {
        return Err(WorkerError::new(
            "E_PAYLOAD_INVALID",
            format!("worker message exceeds {MAX_MESSAGE_BYTES} byte limit"),
        ));
    }
    let mut json = JsonValidator(raw.as_bytes());
    let result = json.value(0).and_then(|()| {
        json.skip_whitespace();
        if json.0.is_empty() {
            Ok(())
        } else {
            Err(JsonError::Syntax)
        }
    });
    result.map_err(|err| {
        let message = match err {
            JsonError::Syntax => format!(
                "worker message must be valid JSON (near byte {})",
                raw.len() - json.0.len()
            ),
            JsonError::Depth => {
                format!("worker message exceeds maximum nesting depth of {MAX_MESSAGE_DEPTH}")
            }
        };
        WorkerError::new("E_PAYLOAD_INVALID", message)
    })
}

enum JsonError {
    Syntax,
    Depth,
}

struct JsonValidator<'a>(&'a [u8]);

impl JsonValidator<'_> {
    fn skip_whitespace(&mut self) {
        while matches!(self.0.first(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.0 = &self.0[1..];
        }
    }

    fn consume(&mut self, byte: u8) -> bool {
        if let Some(rest) = self.0.strip_prefix(&[byte]) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), JsonError> {
        self.consume(byte).then_some(()).ok_or(JsonError::Syntax)
    }

    fn value(&mut self, depth: usize) -> Result<(), JsonError> {
        if depth > MAX_MESSAGE_DEPTH {
            return Err(JsonError::Depth);
        }
        self.skip_whitespace();
        let literal: &[u8] = match self.0.first() {
            Some(b'"') => return self.string(),
            Some(b'-' | b'0'..=b'9') => return self.number(),
            Some(b'[') => return self.container(b']', depth),
            Some(b'{') => return self.container(b'}', depth),
            Some(b't') => b"true",
            Some(b'f') => b"false",
            Some(b'n') => b"null",
            _ => return Err(JsonError::Syntax),
        };
        self.0 = self.0.strip_prefix(literal).ok_or(JsonError::Syntax)?;
        Ok(())
    }

    fn container(&mut self, end: u8, depth: usize) -> Result<(), JsonError> {
        self.0 = &self.0[1..];
        self.skip_whitespace();
        if self.consume(end) {
            return Ok(());
        }
        loop {
            if end == b'}' {
                self.string()?;
                self.skip_whitespace();
                self.expect(b':')?;
            }
            self.value(depth + 1)?;
            self.skip_whitespace();
            if self.consume(end) {
                return Ok(());
            }
            self.expect(b',')?;
            self.skip_whitespace();
        }
    }

    fn string(&mut self) -> Result<(), JsonError> {
        self.expect(b'"')?;
        // Input is already UTF-8. Check escapes without decoding UTF-16 code units:
        // JSON.parse accepts unpaired surrogates, both in values and in keys.
        while let Some((&byte, rest)) = self.0.split_first() {
            self.0 = rest;
            match byte {
                b'"' => return Ok(()),
                0..=0x1f => return Err(JsonError::Syntax),
                b'\\' => match self.0 {
                    [
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't',
                        rest @ ..,
                    ] => {
                        self.0 = rest;
                    }
                    [b'u', hex @ ..]
                        if hex
                            .get(..4)
                            .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) =>
                    {
                        self.0 = &hex[4..];
                    }
                    _ => return Err(JsonError::Syntax),
                },
                _ => {}
            }
        }
        Err(JsonError::Syntax)
    }

    fn number(&mut self) -> Result<(), JsonError> {
        self.consume(b'-');
        if !self.consume(b'0') {
            self.digits()?;
        }
        if self.consume(b'.') {
            self.digits()?;
        }
        if self.consume(b'e') || self.consume(b'E') {
            if !self.consume(b'+') {
                self.consume(b'-');
            }
            self.digits()?;
        }
        Ok(())
    }

    fn digits(&mut self) -> Result<(), JsonError> {
        let start = self.0.len();
        while self.0.first().is_some_and(u8::is_ascii_digit) {
            self.0 = &self.0[1..];
        }
        (self.0.len() != start)
            .then_some(())
            .ok_or(JsonError::Syntax)
    }
}

/// Serialize plain JS data to bounded JSON. Each own property value is read once;
/// neither mutable global intrinsics nor `toJSON` methods are used.
///
/// # Errors
/// Throws for unsupported values, cycles, or exceeded limits. Exceptions from
/// property getters propagate unchanged.
pub fn serialize_plain_js_payload<'s>(
    s: &mut js::Scope<'s, '_>,
    value: js::Local<'s, js::Value>,
) -> JsResult<String> {
    if value.is_undefined() {
        return Err(throw_type_error(
            s,
            "worker message payload cannot be undefined",
        ));
    }
    let mut serializer = PlainPayload {
        object_prototype: s.object_prototype(),
        array_prototype: s.array_prototype(),
        visited_entries: 0,
        out: String::new(),
    };
    serializer.value(s, value, &Ancestors::Root)?;
    Ok(serializer.out)
}

enum Ancestors<'s> {
    Root,
    Node {
        obj: js::Local<'s, js::Object>,
        parent: &'s Ancestors<'s>,
        depth: usize,
    },
}

impl Ancestors<'_> {
    fn depth(&self) -> usize {
        match self {
            Self::Root => 0,
            Self::Node { depth, .. } => *depth,
        }
    }

    fn contains(&self, s: &js::Scope<'_, '_>, obj: js::Local<'_, js::Object>) -> bool {
        let mut ancestors = self;
        while let Self::Node {
            obj: ancestor,
            parent,
            ..
        } = ancestors
        {
            if ancestor.strict_equals(s, obj.into()) {
                return true;
            }
            ancestors = parent;
        }
        false
    }
}

struct PlainPayload<'s> {
    object_prototype: js::Local<'s, js::Value>,
    array_prototype: js::Local<'s, js::Value>,
    visited_entries: usize,
    out: String,
}

impl PlainPayload<'_> {
    fn visit_entry(&mut self, s: &mut js::Scope<'_, '_>) -> JsResult<()> {
        if self.visited_entries == MAX_MESSAGE_BYTES {
            return Err(throw_range_error(s, "worker message exceeds byte limit"));
        }
        self.visited_entries += 1;
        Ok(())
    }

    fn check_capacity(&self, s: &mut js::Scope<'_, '_>, bytes: usize) -> JsResult<()> {
        if bytes > MAX_MESSAGE_BYTES - self.out.len() {
            return Err(throw_range_error(s, "worker message exceeds byte limit"));
        }
        Ok(())
    }

    fn append(&mut self, s: &mut js::Scope<'_, '_>, text: &str) -> JsResult<()> {
        self.check_capacity(s, text.len())?;
        self.out.push_str(text);
        Ok(())
    }

    fn string<'s>(
        &mut self,
        s: &mut js::Scope<'s, '_>,
        value: js::Local<'s, js::String>,
    ) -> JsResult<()> {
        // UTF-16 length is a cheap lower bound; reject oversized ropes before flattening.
        self.check_capacity(s, value.length(s).saturating_add(2))?;
        self.check_capacity(s, value.utf8_length(s).saturating_add(2))?;
        self.stringify_primitive(s, value.into())
    }

    fn stringify_primitive<'s>(
        &mut self,
        s: &mut js::Scope<'s, '_>,
        value: js::Local<'s, js::Value>,
    ) -> JsResult<()> {
        // Native JSON escaping preserves lone surrogates and does not consult
        // toJSON for primitive strings or numbers.
        let encoded = js::json::stringify(s, value).ok_or(PendingException)?;
        self.check_capacity(s, encoded.utf8_length(s))?;
        encoded.with_utf8(s, |text| self.out.push_str(text));
        Ok(())
    }

    fn value<'s>(
        &mut self,
        s: &mut js::Scope<'s, '_>,
        value: js::Local<'s, js::Value>,
        ancestors: &Ancestors<'_>,
    ) -> JsResult<()> {
        let depth = ancestors.depth();
        if depth > MAX_MESSAGE_DEPTH {
            return Err(throw_range_error(
                s,
                "worker message exceeds maximum nesting depth",
            ));
        }
        if value.is_null() {
            return self.append(s, "null");
        }
        if value.is_boolean() {
            return self.append(s, if value.is_true() { "true" } else { "false" });
        }
        if let Ok(text) = js::Local::<js::String>::try_from(value) {
            return self.string(s, text);
        }
        if let Ok(number) = js::Local::<js::Number>::try_from(value) {
            if !number.value().is_finite() {
                return Err(throw_type_error(s, "worker message numbers must be finite"));
            }
            return self.stringify_primitive(s, value);
        }
        if !value.is_plain_data(s) {
            let reason = if value.is_host_handle(s) {
                "worker message cannot transfer host handles"
            } else {
                "worker message must contain only plain JSON data"
            };
            return Err(throw_type_error(s, reason));
        }
        let obj = js::Local::<js::Object>::try_from(value)
            .map_err(|_| throw_type_error(s, "worker message must contain only plain JSON data"))?;
        if ancestors.contains(s, obj) {
            return Err(throw_type_error(
                s,
                "worker message cannot contain circular references",
            ));
        }
        let proto = obj.get_prototype(s).ok_or(PendingException)?;
        let ancestors = Ancestors::Node {
            obj,
            parent: ancestors,
            depth: depth + 1,
        };
        if let Ok(array) = js::Local::<js::Array>::try_from(value) {
            if proto.strict_equals(s, self.array_prototype) {
                self.array(s, array, &ancestors)
            } else {
                Err(throw_type_error(
                    s,
                    "worker message arrays must be plain Arrays",
                ))
            }
        } else if proto.strict_equals(s, self.object_prototype) || proto.is_null() {
            self.object(s, obj, &ancestors)
        } else {
            Err(throw_type_error(
                s,
                "worker message cannot transfer host handles or class instances",
            ))
        }
    }

    fn array<'s>(
        &mut self,
        s: &mut js::Scope<'s, '_>,
        array: js::Local<'s, js::Array>,
        ancestors: &Ancestors<'_>,
    ) -> JsResult<()> {
        let len = array.length(s);
        self.check_capacity(s, len as usize)?;
        self.append(s, "[")?;
        for i in 0..len {
            let item_scope = &mut s.child();
            self.visit_entry(item_scope)?;
            if !array.has_own_index(item_scope, i).ok_or(PendingException)? {
                return Err(throw_type_error(
                    item_scope,
                    "worker message cannot contain sparse arrays",
                ));
            }
            let item = array.get_index(item_scope, i).ok_or(PendingException)?;
            if item.is_undefined() {
                return Err(throw_type_error(
                    item_scope,
                    "worker message arrays cannot contain undefined",
                ));
            }
            if i != 0 {
                self.append(item_scope, ",")?;
            }
            self.value(item_scope, item, ancestors)?;
        }
        self.append(s, "]")
    }

    fn object<'s>(
        &mut self,
        s: &mut js::Scope<'s, '_>,
        obj: js::Local<'s, js::Object>,
        ancestors: &Ancestors<'_>,
    ) -> JsResult<()> {
        let keys = obj.own_keys(s).ok_or(PendingException)?;
        self.append(s, "{")?;
        let mut first = true;
        for i in 0..keys.length(s) {
            let item_scope = &mut s.child();
            self.visit_entry(item_scope)?;
            let key = keys.get_index(item_scope, i).ok_or(PendingException)?;
            let key = js::Local::<js::String>::try_from(key).map_err(|_| PendingException)?;
            // A previous getter may have deleted this key. Don't fall back to its prototype.
            if !obj
                .has_own_property(item_scope, key)
                .ok_or(PendingException)?
            {
                continue;
            }
            let value = obj.get(item_scope, key.into()).ok_or(PendingException)?;
            if value.is_undefined() {
                continue;
            }
            if !first {
                self.append(item_scope, ",")?;
            }
            first = false;
            self.string(item_scope, key)?;
            self.append(item_scope, ":")?;
            self.value(item_scope, value, ancestors)?;
        }
        self.append(s, "}")
    }
}

/// Single-threaded worker engine shared by live and deterministic lockstep execution.
struct WorkerEngine {
    runtime: JsRuntime,
    deadline: Rc<Cell<Instant>>,
    cancel: Arc<AtomicBool>,
    outbound: Rc<RefCell<WorkerOutbox>>,
    virtual_now_ms: Option<Arc<AtomicU64>>,
    poisoned: bool,
}

struct WorkerTurn<'a>(&'a mut WorkerEngine);

impl Drop for WorkerTurn<'_> {
    fn drop(&mut self) {
        self.0.runtime.clear_enclosing_deadline();
    }
}

struct WorkerOutbox {
    pending: VecDeque<QueuedPayload>,
    budget: Arc<ByteBudget>,
    overflow: bool,
}

impl WorkerEngine {
    fn with_deadline<T>(
        &mut self,
        start: Instant,
        timeout: Duration,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        self.deadline
            .set(start.checked_add(timeout).unwrap_or(start));
        self.runtime
            .set_enclosing_deadline(Rc::clone(&self.deadline));
        let turn = WorkerTurn(self);
        run(turn.0)
    }

    fn initialize(
        config: &WorkerConfig,
        cancel: Arc<AtomicBool>,
        lease: WorkerMemoryLease,
        outbound_budget: Arc<ByteBudget>,
    ) -> Result<(Self, Vec<QueuedEvent>), WorkerError> {
        let start = Instant::now();
        let heap = config.effective_heap_bytes();
        let limits = RuntimeLimits {
            allow_eval: false,
            entry_timeout: config.turn_timeout,
            mount_timeout: config.init_timeout,
            bootstrap_timeout: config.init_timeout,
            cleanup_timeout: WORKER_CLEANUP_TIMEOUT,
            job_timeout: config.turn_timeout,
            memory_limit_bytes: heap,
            stack_limit_bytes: WORKER_STACK_BYTES,
            diagnostic_timeout: Duration::from_millis(25),
            max_diagnostic_bytes: 8 * 1024,
            max_tracked_rejections: 64,
        };
        let mut runtime = JsRuntime::with_cancel_handle(limits, Arc::clone(&cancel))
            .map_err(WorkerError::from_diagnostic)?;
        runtime.attach_lifetime_guard(lease);
        let outbound = Rc::new(RefCell::new(WorkerOutbox {
            pending: VecDeque::new(),
            budget: outbound_budget,
            overflow: false,
        }));
        let virtual_now_ms = config
            .deterministic_env
            .map(|env| Arc::new(AtomicU64::new(env.initial_epoch_ms)));

        let mut engine = Self {
            runtime,
            deadline: Rc::new(Cell::new(start)),
            cancel,
            outbound,
            virtual_now_ms,
            poisoned: false,
        };
        let events = engine.with_deadline(start, config.init_timeout, |engine| {
            let runtime = &mut engine.runtime;
            runtime
                .with_context(|s| {
                    install_worker_globals(
                        s,
                        Rc::clone(&engine.outbound),
                        config.max_binary_message_bytes,
                        config.deterministic_env.zip(engine.virtual_now_ms.clone()),
                    )
                })
                .map_err(WorkerError::from_diagnostic)?;

            if let Some(bytecode) = &config.bytecode {
                runtime.load_named_bytecode_module(&config.module_id, &config.module_id, bytecode)
            } else {
                runtime.load_module(&config.module_id, &config.source)
            }
            .map_err(WorkerError::from_diagnostic)?;
            Ok::<_, WorkerError>(engine.pump_and_collect())
        })?;
        Ok((engine, events))
    }

    fn set_virtual_now_ms(&self, now_ms: u64) {
        if let Some(cell) = &self.virtual_now_ms {
            cell.store(now_ms, Ordering::Relaxed);
        }
    }

    fn deliver_message(&mut self, payload: WorkerPayload) -> Vec<QueuedEvent> {
        let timeout = self.runtime.limits().entry_timeout;
        self.with_deadline(Instant::now(), timeout, |engine| {
            engine.invoke_and_collect(payload)
        })
    }

    fn invoke_and_collect(&mut self, payload: WorkerPayload) -> Vec<QueuedEvent> {
        if self.poisoned || self.cancel.load(Ordering::Acquire) {
            return vec![QueuedEvent::Terminated];
        }
        if matches!(payload, WorkerPayload::ImagePixels { .. }) {
            return vec![QueuedEvent::Error(WorkerError::new(
                "E_PAYLOAD_INVALID",
                "image pixel payloads are only valid from worker to owner",
            ))];
        }
        let invoke =
            self.runtime.with_module(move |s, module| {
                let value = match payload {
                    WorkerPayload::Json(raw) => parse_json_bytes(s, raw.as_bytes())?,
                    WorkerPayload::Binary(bytes) => alloc_bytes(s, &bytes)?.into(),
                    WorkerPayload::ImagePixels { .. } => unreachable!(),
                };
                let exported = get_prop(s, module, "onMessage")?;
                let handler =
                    if let Ok(handler) = js::Local::<js::Function>::try_from(exported) {
                        handler
                    } else {
                        let global = s.global();
                        js::Local::<js::Function>::try_from(get_prop(s, global, "onmessage")?)
                    .map_err(|_| throw_type_error(
                        s,
                        "worker must export onMessage(payload) or assign self.onmessage",
                    ))?
                    };
                let receiver = js::undefined(s);
                handler
                    .call(s, receiver.into(), &[value])
                    .ok_or(PendingException)?;
                Ok(())
            });

        let diagnostic = invoke.err();
        if diagnostic.as_ref().is_some_and(Diagnostic::is_fatal_oom) {
            let mut events = Vec::new();
            self.collect_phase(&mut events, diagnostic);
            return events;
        }

        let mut events = self.pump_and_collect();
        if let Some(diag) = diagnostic
            && !matches!(events.as_slice(), [QueuedEvent::Terminated])
        {
            events.insert(0, QueuedEvent::Error(WorkerError::from_diagnostic(diag)));
        }
        events
    }

    fn pump_and_collect(&mut self) -> Vec<QueuedEvent> {
        if self.cancel.load(Ordering::Acquire) {
            self.outbound.borrow_mut().pending.clear();
            return vec![QueuedEvent::Terminated];
        }
        let mut events = Vec::new();
        if !self.drain_jobs(&mut events) || Instant::now() >= self.deadline.get() {
            return events;
        }
        let result = self.runtime.pump_platform_tasks_until(self.deadline.get());
        // A throwing cleanup can also have posted messages and queued jobs.
        let follow_up = !matches!(result, Ok(false));
        if self.collect_phase(&mut events, result.err())
            && follow_up
            && Instant::now() < self.deadline.get()
        {
            self.drain_jobs(&mut events);
        }
        events
    }

    fn drain_jobs(&mut self, events: &mut Vec<QueuedEvent>) -> bool {
        let diagnostics = self.runtime.pump_jobs().diagnostics;
        if !self.collect_phase(events, diagnostics) {
            return false;
        }
        let rejection = self.runtime.drain_rejections(RejectionPolicy::Strict).err();
        if !self.collect_phase(events, rejection) {
            return false;
        }
        if self.runtime.checkpoint_due() {
            // Diagnostic getters can post messages and schedule jobs. Run one checkpoint
            // without reentering rejection formatting, which could schedule more work.
            let diagnostics = self.runtime.pump_jobs().diagnostics;
            return self.collect_phase(events, diagnostics);
        }
        true
    }

    /// Collect events even if this phase poisoned the isolate, but never enter it again.
    fn collect_phase(
        &mut self,
        events: &mut Vec<QueuedEvent>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
    ) -> bool {
        if self.cancel.load(Ordering::Acquire) {
            self.outbound.borrow_mut().pending.clear();
            events.clear();
            events.push(QueuedEvent::Terminated);
            return false;
        }
        let mut outbound = self.outbound.borrow_mut();
        events.extend(outbound.pending.drain(..).map(QueuedEvent::Message));
        if std::mem::take(&mut outbound.overflow) {
            events.push(QueuedEvent::Error(outbound_full()));
        }
        for diag in diagnostics {
            let fatal = diag.is_fatal_oom();
            events.push(QueuedEvent::Error(WorkerError::from_diagnostic(diag)));
            if fatal {
                self.poisoned = true;
                events.push(QueuedEvent::Terminated);
                return false;
            }
        }
        true
    }
}

fn parse_worker_image_dimension(
    s: &mut js::Scope<'_, '_>,
    value: js::Local<'_, js::Value>,
) -> JsResult<u32> {
    let number = js::Local::<js::Number>::try_from(value)
        .map_err(|_| throw_type_error(s, "worker image dimensions must be numbers"))?
        .value();
    if !(1.0..=f64::from(MAX_WORKER_IMAGE_DIMENSION)).contains(&number) || number.fract() != 0.0 {
        return Err(throw_range_error(
            s,
            "worker image dimensions must be integers between 1 and 8192",
        ));
    }
    Ok(number as u32)
}

fn parse_worker_image_premultiplied<'s>(
    s: &mut js::Scope<'s, '_>,
    options: js::Local<'s, js::Value>,
) -> JsResult<bool> {
    if options.is_null_or_undefined() {
        return Ok(false);
    }
    let object = js::Local::<js::Object>::try_from(options)
        .ok()
        .filter(|obj| !obj.is_array() && !obj.is_function())
        .ok_or_else(|| throw_type_error(s, "postImagePixels options must be an object"))?;
    let flag = get_prop(s, object, "premultiplied")?;
    if flag.is_undefined() || flag.is_boolean() {
        return Ok(flag.is_true());
    }
    Err(throw_type_error(
        s,
        "postImagePixels options.premultiplied must be a boolean",
    ))
}

fn push_worker_outbound(
    s: &mut js::Scope<'_, '_>,
    outbound: &RefCell<WorkerOutbox>,
    payload: WorkerPayload,
) -> JsResult<()> {
    {
        let mut queue = outbound.borrow_mut();
        if queue.pending.len() < OUTBOUND_MAILBOX_CAPACITY
            && let Some(queued) = QueuedPayload::new(payload, &queue.budget)
        {
            queue.pending.push_back(queued);
            return Ok(());
        }
        queue.overflow = true;
    }
    Err(throw_range_error(
        s,
        "worker outbound mailbox capacity exceeded",
    ))
}

fn decode_worker_message<'s>(
    s: &mut js::Scope<'s, '_>,
    payload: js::Local<'s, js::Value>,
    max_binary_message_bytes: usize,
) -> JsResult<WorkerPayload> {
    if let Ok(view) = js::Local::<js::Uint8Array>::try_from(payload) {
        let bytes = read_uint8_array(s, view, max_binary_message_bytes, "worker binary message")?;
        return Ok(WorkerPayload::Binary(bytes));
    }
    let raw = serialize_plain_js_payload(s, payload)?;
    validate_json_payload(&raw).map_err(|err| throw_range_error(s, &err.message))?;
    Ok(WorkerPayload::Json(raw))
}

fn decode_worker_image<'s>(
    s: &mut js::Scope<'s, '_>,
    args: js::FunctionCallbackArguments<'s>,
) -> JsResult<WorkerPayload> {
    if !(3..=4).contains(&args.length()) {
        return Err(throw_type_error(
            s,
            "postImagePixels requires a Uint8Array, width, height, and optional options",
        ));
    }
    let width = parse_worker_image_dimension(s, args.get(1))?;
    let height = parse_worker_image_dimension(s, args.get(2))?;
    let expected_len = width as usize * height as usize * 4;
    if expected_len > MAX_WORKER_IMAGE_BYTES {
        return Err(throw_range_error(
            s,
            "worker RGBA8 image exceeds 8 MiB limit",
        ));
    }
    // An options getter can detach the buffer; read it before taking the snapshot.
    let premultiplied = parse_worker_image_premultiplied(s, args.get(3))?;
    let view = js::Local::<js::Uint8Array>::try_from(args.get(0))
        .map_err(|_| throw_type_error(s, "postImagePixels bytes must be a Uint8Array"))?;
    let pixels = read_uint8_array_arc_vec(
        s,
        view,
        MAX_WORKER_IMAGE_BYTES,
        "worker image pixels",
        |s, len| {
            if len != expected_len {
                return Err(throw_range_error(
                    s,
                    "worker RGBA8 image bytes must contain exactly four bytes per pixel",
                ));
            }
            Ok(())
        },
    )?;
    Ok(WorkerPayload::ImagePixels {
        width,
        height,
        premultiplied,
        pixels,
    })
}

fn install_worker_globals(
    s: &mut js::Scope<'_, '_>,
    outbound: Rc<RefCell<WorkerOutbox>>,
    max_binary_message_bytes: usize,
    deterministic: Option<(DeterministicWorkerEnv, Arc<AtomicU64>)>,
) -> JsResult<()> {
    let globals = s.global();

    let post_out = Rc::clone(&outbound);
    let post = new_closure(s, move |s, args, _| {
        if let Ok(payload) = decode_worker_message(s, args.get(0), max_binary_message_bytes) {
            let _ = push_worker_outbound(s, &post_out, payload);
        }
    })?;
    set_method(s, globals, "postMessage", post)?;

    let post_image = new_closure(s, move |s, args, _| {
        if let Ok(payload) = decode_worker_image(s, args) {
            let _ = push_worker_outbound(s, &outbound, payload);
        }
    })?;
    set_method(s, globals, "postImagePixels", post_image)?;
    set_prop(s, globals, "self", globals.into())?;
    let performance = alloc_string(s, "performance")?;
    if !globals.delete(s, performance).ok_or(PendingException)? {
        return Err(throw_type_error(
            s,
            "cannot remove worker performance global",
        ));
    }

    let console = js::Object::new(s)?;
    for level in ["log", "info", "warn", "error", "debug"] {
        let noop = new_closure(s, |_, _, _| {})?;
        set_method(s, console, level, noop)?;
    }
    set_prop(s, globals, "console", console.into())?;

    if let Some((env, now_cell)) = deterministic {
        js_runtime::set_preview_time(
            s,
            Some(Arc::new(move || now_cell.load(Ordering::Relaxed) as i64)),
        );

        let rng_state = Cell::new(env.rng_seed ^ 0x9e37_79b9_7f4a_7c15);
        let math = js::Local::<js::Object>::try_from(get_prop(s, globals, "Math")?)
            .map_err(|_| throw_type_error(s, "expected Math object"))?;
        let random = new_closure(s, move |_, _, mut rv| {
            let mut state = rng_state.get();
            let bits = js_runtime::splitmix64_next(&mut state) >> 11;
            rng_state.set(state);
            rv.set_double(bits as f64 / (1u64 << 53) as f64);
        })?;
        set_method(s, math, "random", random)?;
        if let Some(seed) = env.crypto_seed {
            js_runtime::set_deterministic_crypto(s, Rc::new(Cell::new(seed)))?;
        }
    }
    Ok(())
}

/// Execution state independent of whether the owner has drained the mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WorkerLifecycleState {
    Running,
    Cancelling,
    Exited,
}

#[derive(Default)]
struct LiveWorkers {
    cancelling: AtomicUsize,
    reaper: Mutex<Option<mpsc::Sender<thread::JoinHandle<()>>>>,
}

impl LiveWorkers {
    fn reaper(&self) -> Result<mpsc::Sender<thread::JoinHandle<()>>, WorkerError> {
        let mut slot = self.reaper.lock().expect("worker reaper lock");
        if let Some(sender) = slot.as_ref() {
            return Ok(sender.clone());
        }
        let (tx, rx) = mpsc::channel::<thread::JoinHandle<()>>();
        thread::Builder::new()
            .name("zgui-worker-reaper".into())
            .spawn(move || {
                for worker in rx {
                    let _ = worker.join();
                }
            })
            .map_err(|err| WorkerError::new("E_RESOURCE_LIMIT", err.to_string()))?;
        *slot = Some(tx.clone());
        Ok(tx)
    }
}

struct WorkerExit {
    state: AtomicU8,
    workers: Arc<LiveWorkers>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    exited: Condvar,
}

impl WorkerExit {
    fn request_cancel(&self) {
        use WorkerLifecycleState::{Cancelling, Running};

        // Publish the charge before the worker can observe Cancelling and refund it.
        self.workers.cancelling.fetch_add(1, Ordering::Relaxed);
        if self
            .state
            .compare_exchange(
                Running as u8,
                Cancelling as u8,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_err()
        {
            self.workers.cancelling.fetch_sub(1, Ordering::Release);
        }
    }
}

struct WorkerExitGuard {
    exit: Arc<WorkerExit>,
    reaper: mpsc::Sender<thread::JoinHandle<()>>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        use WorkerLifecycleState::{Cancelling, Exited};

        let mut slot = self.exit.thread.lock().expect("worker thread lock");
        let worker = slot.take().expect("worker registered before exit");
        if self.exit.state.swap(Exited as u8, Ordering::AcqRel) == Cancelling as u8 {
            self.exit.workers.cancelling.fetch_sub(1, Ordering::Release);
        }
        self.exit.exited.notify_all();
        let _ = self.reaper.send(worker);
    }
}

/// Live OS-thread-backed isolated compute worker handle.
/// Dropping or terminating closes admission immediately, requests a VM interrupt,
/// and never blocks the owner thread on `thread::join`.
pub struct LiveWorkerHandle {
    exit: Arc<WorkerExit>,
    inbound: Option<SyncSender<QueuedPayload>>,
    inbound_budget: Arc<ByteBudget>,
    outbound: Option<Receiver<QueuedEvent>>,
    peeked: Option<QueuedEvent>,
    terminal_error: Arc<Mutex<Option<WorkerError>>>,
    cancel: Arc<AtomicBool>,
    max_binary_message_bytes: usize,
    closed: bool,
}

impl LiveWorkerHandle {
    pub fn spawn(
        config: WorkerConfig,
        budget: &WorkerSessionMemoryBudget,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, WorkerError> {
        let heap = config.effective_heap_bytes();
        let max_binary_message_bytes = config.max_binary_message_bytes;
        let lease = budget.try_reserve(heap)?;
        let inbound_budget = ByteBudget::new(config.mailbox_limit_bytes);
        let outbound_budget = ByteBudget::new(config.mailbox_limit_bytes);
        let (in_tx, in_rx) = mpsc::sync_channel(INBOUND_MAILBOX_CAPACITY);
        let (out_tx, out_rx) = mpsc::sync_channel(OUTBOUND_MAILBOX_CAPACITY);
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let terminal_error = Arc::new(Mutex::new(None));
        let thread_error = Arc::clone(&terminal_error);
        let thread_name = format!("zgui-worker-{}", config.name);

        let reaper = budget.workers.reaper()?;
        let exit = Arc::new(WorkerExit {
            state: AtomicU8::new(WorkerLifecycleState::Running as u8),
            workers: Arc::clone(&budget.workers),
            thread: Mutex::new(None),
            exited: Condvar::new(),
        });
        let thread_exit = Arc::clone(&exit);
        // Even an immediate startup failure must hand its own handle to the reaper.
        let mut slot = exit.thread.lock().expect("worker thread lock");
        let worker = thread::Builder::new()
            .name(thread_name)
            .stack_size(WORKER_OS_THREAD_STACK_BYTES)
            .spawn(move || {
                let _guard = WorkerExitGuard {
                    exit: thread_exit,
                    reaper,
                };
                let error = run_worker_thread(
                    config,
                    &thread_cancel,
                    lease,
                    &in_rx,
                    &out_tx,
                    outbound_budget,
                    wake.as_ref(),
                );
                if let Some(error) = error {
                    *thread_error.lock().expect("worker terminal error lock") = Some(error);
                }
                // Disconnect outbound before inbound so any caller observing E_WORKER_CLOSED from
                // post_message immediately sees the terminal error and Terminated via try_recv.
                drop(out_tx);
                drop(in_rx);
                // The owner may already have drained the last event. Wake it for disconnection.
                if !thread_cancel.load(Ordering::Acquire) {
                    wake();
                }
            })
            .map_err(|err| {
                WorkerError::new(
                    "E_RESOURCE_LIMIT",
                    format!("failed to spawn worker thread: {err}"),
                )
            })?;
        *slot = Some(worker);
        drop(slot);

        Ok(Self {
            exit,
            inbound: Some(in_tx),
            inbound_budget,
            outbound: Some(out_rx),
            peeked: None,
            terminal_error,
            cancel,
            max_binary_message_bytes,
            closed: false,
        })
    }

    pub fn post_message(&mut self, payload: WorkerPayload) -> Result<(), WorkerError> {
        if self.closed {
            return Err(WorkerError::new("E_WORKER_CLOSED", "worker is terminated"));
        }
        let Some(tx) = &self.inbound else {
            return Err(WorkerError::new("E_WORKER_CLOSED", "worker is terminated"));
        };
        validate_inbound_payload(&payload, self.max_binary_message_bytes)?;
        let queued = QueuedPayload::new(payload, &self.inbound_budget).ok_or_else(inbound_full)?;
        match tx.try_send(queued) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(inbound_full()),
            Err(TrySendError::Disconnected(_)) => {
                self.inbound = None;
                Err(WorkerError::new("E_WORKER_CLOSED", "worker has exited"))
            }
        }
    }

    /// Check for a deliverable event without releasing its mailbox byte charge.
    pub fn has_events(&mut self) -> bool {
        if self.peeked.is_none() {
            self.peeked = self.poll_event();
        }
        self.peeked.is_some()
    }

    /// Whether an earlier readiness check buffered an event for delivery.
    pub fn has_peeked_event(&self) -> bool {
        self.peeked.is_some()
    }

    pub fn try_recv(&mut self) -> Option<WorkerEvent> {
        let event = self.peeked.take().or_else(|| self.poll_event())?;
        if matches!(event, QueuedEvent::Terminated) {
            self.closed = true;
            self.inbound = None;
            self.outbound = None;
        }
        Some(event.into_event())
    }

    fn poll_event(&mut self) -> Option<QueuedEvent> {
        if self.closed {
            return None;
        }
        let rx = self.outbound.as_ref()?;
        match rx.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // The producer publishes the terminal error before dropping its sender.
                // Only consult the slot after disconnection, when all queued events have drained.
                if let Some(error) = self
                    .terminal_error
                    .lock()
                    .expect("worker terminal error lock")
                    .take()
                {
                    return Some(QueuedEvent::Error(error));
                }
                Some(QueuedEvent::Terminated)
            }
        }
    }

    pub fn terminate(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.exit.request_cancel();
        self.cancel.store(true, Ordering::Release);
        self.inbound = None;
        self.outbound = None;
        self.peeked = None;
    }

    /// Reports execution state, including shutdown after admission closes.
    pub fn lifecycle_state(&self) -> WorkerLifecycleState {
        use WorkerLifecycleState::{Cancelling, Exited, Running};

        match self.exit.state.load(Ordering::Acquire) {
            state if state == Running as u8 => Running,
            state if state == Cancelling as u8 => Cancelling,
            _ => Exited,
        }
    }

    /// Wait for VM disposal and exit accounting, not the asynchronous OS join.
    /// For shutdown diagnostics only; never call from an interactive turn.
    pub fn wait_for_exit(&self, timeout: Duration) -> bool {
        let slot = self.exit.thread.lock().expect("worker thread lock");
        let (slot, _) = self
            .exit
            .exited
            .wait_timeout_while(slot, timeout, |slot| slot.is_some())
            .expect("worker thread lock");
        slot.is_none()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for LiveWorkerHandle {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn run_worker_thread(
    config: WorkerConfig,
    cancel: &Arc<AtomicBool>,
    lease: WorkerMemoryLease,
    in_rx: &Receiver<QueuedPayload>,
    out_tx: &SyncSender<QueuedEvent>,
    outbound_budget: Arc<ByteBudget>,
    wake: &dyn Fn(),
) -> Option<WorkerError> {
    let send_events = |mut events: Vec<QueuedEvent>| {
        let terminated = matches!(events.last(), Some(QueuedEvent::Terminated));
        let terminal = if terminated {
            events.pop();
            match events.pop_if(|event| matches!(event, QueuedEvent::Error(_))) {
                Some(QueuedEvent::Error(error)) => Some(error),
                _ => None,
            }
        } else {
            None
        };
        for event in events {
            if cancel.load(Ordering::Acquire) {
                return ControlFlow::Break(None);
            }
            match out_tx.try_send(event) {
                Ok(()) => wake(),
                Err(TrySendError::Disconnected(_)) => return ControlFlow::Break(None),
                Err(TrySendError::Full(_)) => {
                    return ControlFlow::Break(terminal.or_else(|| Some(outbound_full())));
                }
            }
        }
        if terminated {
            ControlFlow::Break(terminal)
        } else {
            ControlFlow::Continue(())
        }
    };

    let (mut engine, init_events) =
        match WorkerEngine::initialize(&config, Arc::clone(cancel), lease, outbound_budget) {
            Ok(pair) => pair,
            Err(error) => return Some(error),
        };
    if let ControlFlow::Break(error) = send_events(init_events) {
        return error;
    }

    while let Ok(queued) = in_rx.recv() {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        if let ControlFlow::Break(error) =
            send_events(engine.deliver_message(queued.into_payload()))
        {
            return error;
        }
    }
    None
}

/// Deterministic lockstep compute worker for preview mode.
/// Executes the same verified module in a Ibex VM without a dedicated worker thread.
pub struct LockstepWorker {
    config: Option<WorkerConfig>,
    engine: Option<WorkerEngine>,
    lease: Option<WorkerMemoryLease>,
    cancel: Arc<AtomicBool>,
    max_binary_message_bytes: usize,
    inbound: WorkerInbox,
    outbound: VecDeque<QueuedEvent>,
    outbound_budget: Arc<ByteBudget>,
    initialized: bool,
    closed: bool,
}

impl LockstepWorker {
    pub fn new(
        config: WorkerConfig,
        budget: &WorkerSessionMemoryBudget,
    ) -> Result<Self, WorkerError> {
        let heap = config.effective_heap_bytes();
        let max_binary_message_bytes = config.max_binary_message_bytes;
        let mailbox_limit = config.mailbox_limit_bytes;
        let lease = budget.try_reserve(heap)?;
        Ok(Self {
            config: Some(config),
            engine: None,
            lease: Some(lease),
            cancel: Arc::new(AtomicBool::new(false)),
            max_binary_message_bytes,
            inbound: WorkerInbox::new(mailbox_limit),
            outbound: VecDeque::new(),
            outbound_budget: ByteBudget::new(mailbox_limit),
            initialized: false,
            closed: false,
        })
    }

    pub fn post_message(&mut self, payload: WorkerPayload) -> Result<(), WorkerError> {
        if self.closed {
            return Err(WorkerError::new("E_WORKER_CLOSED", "worker is terminated"));
        }
        validate_inbound_payload(&payload, self.max_binary_message_bytes)?;
        self.inbound.push(payload)
    }

    pub fn has_pending_quantum(&self) -> bool {
        !self.closed && (!self.initialized || !self.inbound.is_empty())
    }

    pub fn has_outbound(&self) -> bool {
        !self.outbound.is_empty()
    }

    /// Executes at most one deterministic worker quantum (initialization or one inbound message).
    pub fn step_quantum(&mut self, virtual_now_ms: u64) -> bool {
        if self.closed || self.cancel.load(Ordering::Acquire) {
            return false;
        }
        if !self.initialized {
            self.initialized = true;
            let Some(mut config) = self.config.take() else {
                return false;
            };
            let Some(lease) = self.lease.take() else {
                return false;
            };
            if let Some(env) = &mut config.deterministic_env {
                env.initial_epoch_ms = virtual_now_ms;
            }
            match WorkerEngine::initialize(
                &config,
                Arc::clone(&self.cancel),
                lease,
                Arc::clone(&self.outbound_budget),
            ) {
                Ok((engine, events)) => {
                    self.engine = Some(engine);
                    self.push_outbound(events);
                }
                Err(err) => {
                    self.push_outbound(vec![QueuedEvent::Error(err), QueuedEvent::Terminated]);
                }
            }
            return true;
        }
        let Some(payload) = self.inbound.pop() else {
            return false;
        };
        let Some(engine) = self.engine.as_mut() else {
            return false;
        };
        engine.set_virtual_now_ms(virtual_now_ms);
        let events = engine.deliver_message(payload);
        self.push_outbound(events);
        true
    }

    fn push_outbound(&mut self, mut events: Vec<QueuedEvent>) {
        if matches!(events.last(), Some(QueuedEvent::Terminated)) {
            let terminated = events.pop();
            let error = if matches!(events.last(), Some(QueuedEvent::Error(_))) {
                events.pop()
            } else {
                None
            };
            // Keep the terminal events deliverable even if the mailbox is full.
            let capacity = OUTBOUND_MAILBOX_CAPACITY - 1 - usize::from(error.is_some());
            self.outbound.truncate(capacity);
            self.outbound
                .extend(events.into_iter().take(capacity - self.outbound.len()));
            self.outbound.extend(error);
            self.outbound.extend(terminated);
            self.close();
            return;
        }
        for event in events {
            if self.outbound.len() >= OUTBOUND_MAILBOX_CAPACITY {
                self.outbound.pop_back();
                self.outbound.push_back(QueuedEvent::Error(outbound_full()));
                break;
            }
            self.outbound.push_back(event);
        }
    }

    pub fn try_recv(&mut self) -> Option<WorkerEvent> {
        self.outbound.pop_front().map(QueuedEvent::into_event)
    }

    pub fn terminate(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.outbound.clear();
        self.close();
    }

    fn close(&mut self) {
        self.closed = true;
        self.inbound.clear();
        self.config = None;
        self.engine = None;
        self.lease = None;
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for LockstepWorker {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_worker_runs_isolated_and_exchanges_bounded_messages() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new(
            "calc",
            "workers/calc.mjs",
            r#"
                export function onMessage(msg) {
                    const isolated =
                        typeof globalThis.__zgui === "undefined" &&
                        typeof globalThis.__zguiServices === "undefined" &&
                        typeof globalThis.__zguiDevState === "undefined" &&
                        typeof globalThis.setTimeout === "undefined" &&
                        typeof globalThis.performance === "undefined" &&
                        typeof globalThis.print === "undefined" &&
                        typeof globalThis.__ibex_now_ms === "undefined" &&
                        self === globalThis;
                    console.debug("worker", msg);
                    postMessage({ sum: msg.a + msg.b, isolated });
                }
            "#,
        );
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mut handle = LiveWorkerHandle::spawn(config, &budget, wake).expect("spawn worker");
        handle
            .post_message(WorkerPayload::Json(r#"{"a":19,"b":23}"#.into()))
            .expect("post message");

        let deadline = Instant::now() + Duration::from_secs(3);
        let reply = loop {
            if let Some(event) = handle.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker reply"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            reply,
            WorkerEvent::Message(WorkerPayload::Json(r#"{"sum":42,"isolated":true}"#.into()))
        );
        handle.terminate();
    }

    #[test]
    fn live_worker_peek_does_not_refund_outbound_bytes() {
        let budget = WorkerSessionMemoryBudget::default();
        let mut config = WorkerConfig::new(
            "peek",
            "peek.mjs",
            "export function onMessage(x) { try { postMessage(x); } catch (e) { if (!(e instanceof RangeError)) throw e; } }",
        );
        config.mailbox_limit_bytes = 10;
        let (wake_tx, wake_rx) = mpsc::channel();
        let mut worker = LiveWorkerHandle::spawn(
            config,
            &budget,
            Arc::new(move || {
                let _ = wake_tx.send(());
            }),
        )
        .unwrap();
        let message = WorkerPayload::Binary(vec![1; 6]);
        let wait = || wake_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        worker.post_message(message.clone()).unwrap();
        wait();
        assert!(worker.has_events());
        assert!(worker.has_events());
        worker.post_message(message.clone()).unwrap();
        wait(); // The second send was attempted before the owner dequeues the first.
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(message.clone()))
        );
        assert!(
            matches!(worker.try_recv(), Some(WorkerEvent::Error(e)) if e.code == "E_BACKPRESSURE")
        );

        worker.post_message(message.clone()).unwrap();
        wait();
        assert_eq!(worker.try_recv(), Some(WorkerEvent::Message(message)));
    }

    #[test]
    fn live_worker_delivers_backpressure_and_termination_after_full_outbound_backlog() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new(
            "overflow",
            "workers/overflow.mjs",
            format!(
                "for (let i = 0; i < {OUTBOUND_MAILBOX_CAPACITY}; i++) postMessage(i);
                 export function onMessage() {{ postMessage('overflow'); }}"
            ),
        );
        let (wake_tx, wake_rx) = mpsc::channel();
        let mut worker = LiveWorkerHandle::spawn(
            config,
            &budget,
            Arc::new(move || {
                let _ = wake_tx.send(());
            }),
        )
        .unwrap();
        worker
            .post_message(WorkerPayload::Json("null".into()))
            .unwrap();
        // Don't consume any messages until the worker has attempted to write to the full channel.
        for _ in 0..=OUTBOUND_MAILBOX_CAPACITY {
            wake_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        for i in 0..OUTBOUND_MAILBOX_CAPACITY {
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Message(WorkerPayload::Json(i.to_string())))
            );
        }
        let mut event = worker.try_recv();
        if event.is_none() {
            wake_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            event = worker.try_recv();
        }
        assert!(
            matches!(&event, Some(WorkerEvent::Error(error)) if error.code == "E_BACKPRESSURE"),
            "{event:?}"
        );
        assert_eq!(worker.try_recv(), Some(WorkerEvent::Terminated));
        assert!(worker.is_closed());
        assert_eq!(worker.try_recv(), None);
    }

    #[test]
    fn live_worker_terminate_interrupts_infinite_loop_without_blocking() {
        let budget = WorkerSessionMemoryBudget::default();
        let mut config = WorkerConfig::new(
            "spin",
            "workers/spin.mjs",
            r#"export function onMessage() { for (;;) {} }"#,
        );
        config.turn_timeout = Duration::from_secs(10);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mut handle = LiveWorkerHandle::spawn(config, &budget, wake).expect("spawn spin worker");
        handle
            .post_message(WorkerPayload::Json("{}".into()))
            .expect("post spin");
        thread::sleep(Duration::from_millis(20));
        assert_eq!(handle.lifecycle_state(), WorkerLifecycleState::Running);
        assert_eq!(budget.reserved_bytes(), DEFAULT_WORKER_HEAP_BYTES);

        let start = Instant::now();
        handle.terminate();
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "terminate blocked UI thread"
        );

        assert!(matches!(
            handle.lifecycle_state(),
            WorkerLifecycleState::Cancelling | WorkerLifecycleState::Exited
        ));
        assert!(handle.wait_for_exit(Duration::from_secs(2)));
        assert_eq!(handle.lifecycle_state(), WorkerLifecycleState::Exited);
        assert_eq!(budget.cancelling_workers(), 0);
        assert_eq!(budget.reserved_bytes(), 0);
    }

    #[test]
    fn cancellation_keeps_the_lease_until_the_worker_can_exit() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new("held", "held.mjs", "postMessage(1)");
        let (ready, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let wake = Arc::new(move || {
            ready.send(()).unwrap();
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
        });
        let mut handle = LiveWorkerHandle::spawn(config, &budget, wake).unwrap();
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.terminate();
        handle.terminate();
        assert_eq!(handle.lifecycle_state(), WorkerLifecycleState::Cancelling);
        assert!(!handle.wait_for_exit(Duration::ZERO));
        assert_eq!(budget.cancelling_workers(), 1);
        assert_eq!(budget.reserved_bytes(), DEFAULT_WORKER_HEAP_BYTES);
        release.send(()).unwrap();
        assert!(handle.wait_for_exit(Duration::from_secs(2)));
        assert_eq!(budget.cancelling_workers(), 0);
        assert_eq!(budget.reserved_bytes(), 0);
    }

    #[test]
    fn worker_panic_releases_the_lease_and_does_not_stop_reclamation() {
        let budget = WorkerSessionMemoryBudget::new(DEFAULT_WORKER_HEAP_BYTES);
        for _ in 0..3 {
            let config = WorkerConfig::new("panic", "panic.mjs", "postMessage(1)");
            let mut worker =
                LiveWorkerHandle::spawn(config, &budget, Arc::new(|| panic!("wake"))).unwrap();
            assert!(worker.wait_for_exit(Duration::from_secs(2)));
            worker.terminate();
            assert_eq!(worker.lifecycle_state(), WorkerLifecycleState::Exited);
            assert_eq!(budget.cancelling_workers(), 0);
            assert_eq!(budget.reserved_bytes(), 0);
        }
    }

    #[test]
    fn initialization_and_first_checkpoint_share_the_init_deadline() {
        let mut config = WorkerConfig::new(
            "init",
            "init.mjs",
            r#"
            function burn() {
                const end = Date.now() + 70;
                while (Date.now() < end) {}
            }
            burn();
            Promise.resolve().then(() => { burn(); postMessage(1); });
            "#,
        );
        config.init_timeout = Duration::from_millis(100);
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::default()).unwrap();
        assert!(worker.step_quantum(0));
        let event = worker.try_recv();
        assert!(
            matches!(&event, Some(WorkerEvent::Error(err)) if err.code == "E_WORKER_TIMEOUT"),
            "{event:?}"
        );
    }

    #[test]
    fn worker_handler_and_promise_share_one_turn_deadline() {
        let mut config = WorkerConfig::new(
            "deadline",
            "deadline.mjs",
            r#"
            function burn() {
                const end = Date.now() + 70;
                while (Date.now() < end) {}
            }
            export function onMessage(slow) {
                if (slow) burn();
                Promise.resolve().then(() => {
                    if (slow) burn();
                    postMessage(slow);
                });
            }
            "#,
        );
        config.turn_timeout = Duration::from_millis(100);
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::default()).unwrap();
        assert!(worker.step_quantum(0));
        worker
            .post_message(WorkerPayload::Json("true".into()))
            .unwrap();
        assert!(worker.step_quantum(1));
        let event = worker.try_recv();
        assert!(
            matches!(&event, Some(WorkerEvent::Error(err)) if err.code == "E_WORKER_TIMEOUT"),
            "{event:?}"
        );
        assert_eq!(worker.try_recv(), None);

        worker
            .post_message(WorkerPayload::Json("false".into()))
            .unwrap();
        assert!(worker.step_quantum(2));
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(WorkerPayload::Json("false".into())))
        );
    }

    #[test]
    fn startup_error_remains_readable_after_admission_closes() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new("startup", "startup.mjs", "throw Error('startup failed')");
        let assert_startup_error = |event| {
            assert!(
                matches!(&event, Some(WorkerEvent::Error(err))
                    if err.code == "E_WORKER_EXCEPTION" && err.message == "startup failed"),
                "{event:?}"
            );
        };

        let mut live = LiveWorkerHandle::spawn(config.clone(), &budget, Arc::new(|| {})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match live.post_message(WorkerPayload::Json("null".into())) {
                Err(err) if err.code == "E_WORKER_CLOSED" => break,
                Err(err) => assert_eq!(err.code, "E_BACKPRESSURE"),
                Ok(()) => {}
            }
            assert!(Instant::now() < deadline, "worker did not close admission");
            thread::sleep(Duration::from_millis(1));
        }
        assert_startup_error(live.try_recv());
        assert_eq!(live.try_recv(), Some(WorkerEvent::Terminated));
        assert_eq!(live.try_recv(), None);

        let mut lockstep = LockstepWorker::new(config, &budget).unwrap();
        assert!(lockstep.step_quantum(0));
        assert!(lockstep.is_closed());
        assert!(lockstep.has_outbound());
        assert_startup_error(lockstep.try_recv());
        assert_eq!(lockstep.try_recv(), Some(WorkerEvent::Terminated));
        assert!(!lockstep.has_outbound());
    }

    #[test]
    fn worker_rejects_guest_dynamic_code() {
        let config = WorkerConfig::new(
            "dynamic",
            "dynamic.mjs",
            r#"
                export function onMessage() {
                    for (const compile of [() => eval("1+1"), () => new Function("return 1")]) {
                        try { compile(); postMessage("allowed"); }
                        catch (error) { postMessage(error.name); }
                    }
                }
            "#,
        );
        let mut worker = LockstepWorker::new(config, &WorkerSessionMemoryBudget::default()).unwrap();
        assert!(worker.step_quantum(0));
        worker.post_message(WorkerPayload::Json("0".into())).unwrap();
        assert!(worker.step_quantum(1));
        for _ in 0..2 {
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Message(WorkerPayload::Json(r#""TypeError""#.into())))
            );
        }
    }

    #[test]
    fn worker_finalization_delivers_messages_and_cleanup_jobs() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new(
            "cleanup",
            "cleanup.mjs",
            r#"
                globalThis.registry = new FinalizationRegistry(held => {
                    postMessage(held);
                    Promise.resolve().then(() => postMessage(held + 1));
                });
                registry.register({}, 41);
                export function onMessage() {}
            "#,
        );
        let mut worker = LockstepWorker::new(config, &budget).unwrap();
        assert!(worker.step_quantum(0));
        worker
            .engine
            .as_mut()
            .unwrap()
            .runtime
            .collect_memory_usage_bytes()
            .unwrap();
        worker
            .post_message(WorkerPayload::Json("0".into()))
            .unwrap();
        assert!(worker.step_quantum(1));
        for expected in ["41", "42"] {
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Message(WorkerPayload::Json(expected.into())))
            );
        }
        assert_eq!(worker.try_recv(), None);
    }

    #[test]
    fn lockstep_worker_is_deterministic_and_enforces_limits() {
        let budget = WorkerSessionMemoryBudget::new(MIN_WORKER_HEAP_BYTES);
        let mut config = WorkerConfig::new(
            "det",
            "workers/det.mjs",
            r#"
                export function onMessage(msg) {
                    postMessage({
                        seq: msg.seq,
                        now: Date.now(),
                        rand: Math.floor(Math.random() * 1000000),
                    });
                }
            "#,
        );
        config.heap_limit_bytes = MIN_WORKER_HEAP_BYTES;
        config.deterministic_env = Some(DeterministicWorkerEnv {
            initial_epoch_ms: 1_700_000_000_000,
            rng_seed: 42,
            crypto_seed: Some(42u64 ^ js_runtime::CRYPTO_STREAM_TAG),
        });

        let mut w1 = LockstepWorker::new(config.clone(), &budget).expect("w1");
        // The session budget fits exactly one minimum-size worker.
        let err = LockstepWorker::new(config.clone(), &budget)
            .err()
            .expect("cap");
        assert_eq!(err.code, "E_RESOURCE_LIMIT");

        assert!(w1.step_quantum(1_700_000_000_000));
        w1.post_message(WorkerPayload::Json(r#"{"seq":1}"#.into()))
            .expect("post");
        assert!(w1.step_quantum(1_700_000_000_500));
        let ev1 = w1.try_recv().expect("ev1");
        w1.terminate();
        assert_eq!(budget.reserved_bytes(), 0);

        // Re-running with the same seed and timestamps yields byte-identical output.
        let mut w2 = LockstepWorker::new(config, &budget).expect("w2");
        assert!(w2.step_quantum(1_700_000_000_000));
        w2.post_message(WorkerPayload::Json(r#"{"seq":1}"#.into()))
            .expect("post");
        assert!(w2.step_quantum(1_700_000_000_500));
        let ev2 = w2.try_recv().expect("ev2");
        assert_eq!(ev1, ev2);
    }

    #[test]
    fn worker_enforces_mailbox_and_payload_limits() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new(
            "echo",
            "workers/echo.mjs",
            "export function onMessage(x) { postMessage(x); }",
        );
        let mut worker = LockstepWorker::new(config, &budget).expect("worker");
        let oversized = format!("\"{}\"", "a".repeat(MAX_MESSAGE_BYTES + 16));
        assert_eq!(
            worker
                .post_message(WorkerPayload::Json(oversized))
                .unwrap_err()
                .code,
            "E_PAYLOAD_INVALID"
        );
        assert_eq!(
            worker
                .post_message(WorkerPayload::Binary(vec![
                    0u8;
                    STANDARD_MAX_BINARY_MESSAGE_BYTES
                        + 1
                ]))
                .unwrap_err()
                .code,
            "E_PAYLOAD_INVALID"
        );

        for i in 0..INBOUND_MAILBOX_CAPACITY {
            worker
                .post_message(WorkerPayload::Json(format!("{i}")))
                .expect("within cap");
        }
        assert_eq!(
            worker
                .post_message(WorkerPayload::Json("999".into()))
                .unwrap_err()
                .code,
            "E_BACKPRESSURE"
        );
    }

    #[test]
    fn mailbox_byte_backpressure_precedes_the_message_cap_and_refunds_on_receive() {
        let budget = WorkerSessionMemoryBudget::default();
        let mut config = WorkerConfig::new(
            "echo",
            "echo.mjs",
            "export function onMessage(x) { try { postMessage(x); } catch (e) { if (!(e instanceof RangeError)) throw e; } }",
        );
        config.mailbox_limit_bytes = 10;
        let mut worker = LockstepWorker::new(config, &budget).unwrap();
        let message = WorkerPayload::Binary(vec![1; 6]);
        let tail = WorkerPayload::Binary(vec![2; 4]);
        worker.post_message(message.clone()).unwrap();
        assert_eq!(
            worker.post_message(message.clone()).unwrap_err().code,
            "E_BACKPRESSURE"
        );
        worker.post_message(tail.clone()).unwrap(); // exactly 10 bytes
        assert!(worker.step_quantum(0)); // initialize
        assert!(worker.step_quantum(1)); // move 6 bytes from inbound to outbound
        worker.post_message(message.clone()).unwrap();
        assert!(worker.step_quantum(2)); // fills outbound to exactly 10 bytes
        assert!(worker.step_quantum(3)); // outbound byte limit, only two messages queued
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(message.clone()))
        );
        assert_eq!(worker.try_recv(), Some(WorkerEvent::Message(tail)));
        assert!(
            matches!(worker.try_recv(), Some(WorkerEvent::Error(e)) if e.code == "E_BACKPRESSURE")
        );
        worker.post_message(message.clone()).unwrap();
        assert!(worker.step_quantum(4));
        assert_eq!(worker.try_recv(), Some(WorkerEvent::Message(message)));
        assert_eq!(worker.try_recv(), None);
    }

    #[test]
    fn worker_exchanges_large_binary_uint8array_and_image_pixels() {
        let budget = WorkerSessionMemoryBudget::default();
        let config = WorkerConfig::new(
            "bin",
            "workers/bin.mjs",
            r#"
                export function onMessage(payload) {
                    if (payload instanceof Uint8Array) {
                        const out = new Uint8Array(payload.byteLength);
                        for (let i = 0; i < payload.byteLength; i++) {
                            out[i] = (payload[i] + 1) & 0xff;
                        }
                        postMessage(out);
                        return;
                    }
                    if (payload && payload.makeImage) {
                        const storage = new Uint8Array(64 * 32 * 4 + 2);
                        const rgba = storage.subarray(1, -1);
                        rgba.fill(200);
                        postImagePixels(rgba, 64, 32, { premultiplied: true });
                    }
                }
            "#,
        );
        let mut worker = LockstepWorker::new(config, &budget).expect("worker");
        assert!(worker.step_quantum(0));

        // Exchange 128 KiB (> 64 KiB JSON limit) directly as a Uint8Array.
        let input: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
        worker
            .post_message(WorkerPayload::Binary(input.clone()))
            .expect("post 128 KiB binary");
        assert!(worker.step_quantum(10));
        let WorkerEvent::Message(WorkerPayload::Binary(reply)) =
            worker.try_recv().expect("binary reply")
        else {
            panic!("expected binary worker reply");
        };
        assert_eq!(reply.len(), input.len());
        assert_eq!(reply[0], input[0].wrapping_add(1));
        assert_eq!(
            reply[reply.len() - 1],
            input[input.len() - 1].wrapping_add(1)
        );

        // Emit raw RGBA8 raster via postImagePixels.
        worker
            .post_message(WorkerPayload::Json(r#"{"makeImage":true}"#.into()))
            .expect("post makeImage");
        assert!(worker.step_quantum(20));
        let WorkerEvent::Message(WorkerPayload::ImagePixels {
            width,
            height,
            premultiplied,
            pixels,
        }) = worker.try_recv().expect("image reply")
        else {
            panic!("expected ImagePixels reply");
        };
        assert_eq!(
            (width, height, premultiplied, pixels.len()),
            (64, 32, true, 8192)
        );
        assert!(pixels.iter().all(|&b| b == 200));
        worker.terminate();
    }

    #[test]
    fn standard_pool_admits_four_default_workers_and_extended_supports_large_live_workers() {
        let std_budget = WorkerSessionMemoryBudget::standard();
        let cfg_default = WorkerConfig::new("a", "workers/a.mjs", "export function onMessage() {}");
        assert_eq!(cfg_default.heap_limit_bytes, 32 * 1024 * 1024);
        let _workers: [_; 4] = std::array::from_fn(|_| {
            LockstepWorker::new(cfg_default.clone(), &std_budget)
                .expect("four default workers fit the Standard pool")
        });
        assert_eq!(
            LockstepWorker::new(cfg_default, &std_budget)
                .err()
                .expect("fifth exceeds the 128 MiB Standard pool")
                .code,
            "E_RESOURCE_LIMIT"
        );

        // The Extended session budget permits a 128 MiB worker to allocate 48 MiB of buffer memory
        // and recurse on its dedicated 4 MiB OS thread stack.
        let ext_budget = WorkerSessionMemoryBudget::extended();
        let mut heavy = WorkerConfig::new(
            "heavy",
            "workers/heavy.mjs",
            r#"
                function recurse(n) {
                    const a = n + 1, b = n + 2, c = n + 3, d = n + 4;
                    return n <= 0 ? (a + b + c + d) : 1 + recurse(n - 1);
                }
                function overflow() { return 1 + overflow(); }
                export function onMessage(msg) {
                    if (msg.overflow) return overflow();
                    const buf = new Uint8Array(48 * 1024 * 1024);
                    buf[0] = 7;
                    buf[buf.length - 1] = 9;
                    const depth = recurse(msg.depth);
                    postMessage({ bytes: buf.byteLength, sum: buf[0] + buf[buf.length - 1], depth });
                }
            "#,
        );
        heavy.heap_limit_bytes = EXTENDED_MAX_WORKER_HEAP_BYTES;
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mut handle =
            LiveWorkerHandle::spawn(heavy, &ext_budget, wake).expect("spawn 128 MiB live worker");
        handle
            .post_message(WorkerPayload::Json(r#"{"depth":400}"#.into()))
            .expect("post heavy task");

        let deadline = Instant::now() + Duration::from_secs(3);
        let reply = loop {
            if let Some(event) = handle.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for heavy worker"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            reply,
            WorkerEvent::Message(WorkerPayload::Json(format!(
                r#"{{"bytes":{},"sum":16,"depth":410}}"#,
                48 * 1024 * 1024
            ))),
        );

        // Exceeding the 1 MiB JS stack limit throws without overflowing the OS thread stack.
        handle
            .post_message(WorkerPayload::Json(r#"{"overflow":true}"#.into()))
            .expect("post overflow check");
        let overflow = loop {
            if let Some(event) = handle.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for stack overflow reply"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(
            matches!(&overflow, WorkerEvent::Error(err) if err.message.contains("stack")),
            "expected clean JS stack overflow error, got: {overflow:?}",
        );
        handle.terminate();
    }

    #[test]
    fn worker_crypto_uses_seed_when_configured_and_csprng_otherwise() {
        let budget = WorkerSessionMemoryBudget::default();
        let script = r#"
            export function onMessage() {
                let timeoutName = null;
                try { AbortSignal.timeout(10); } catch (e) { timeoutName = e.name; }
                postMessage({ uuid: crypto.randomUUID(), rand: Math.random(), timeoutName, noTimers: typeof setTimeout === "undefined" });
            }
        "#;
        let run = |crypto_seed: Option<u64>| -> serde_json::Value {
            let mut cfg = WorkerConfig::new("w", "workers/w.mjs", script);
            cfg.deterministic_env = Some(DeterministicWorkerEnv {
                initial_epoch_ms: 0,
                rng_seed: 99,
                crypto_seed,
            });
            let mut w = LockstepWorker::new(cfg, &budget).unwrap();
            assert!(w.step_quantum(0));
            w.post_message(WorkerPayload::Json("{}".into())).unwrap();
            assert!(w.step_quantum(0));
            let WorkerEvent::Message(WorkerPayload::Json(raw)) = w.try_recv().unwrap() else {
                panic!("expected worker message");
            };
            w.terminate();
            serde_json::from_str(&raw).unwrap()
        };
        let seed = Some(42u64 ^ js_runtime::CRYPTO_STREAM_TAG);
        let det_a = run(seed);
        let det_b = run(seed);
        assert_eq!(det_a, det_b);
        assert_eq!(det_a["timeoutName"], "NotSupportedError");
        assert_eq!(det_a["noTimers"], true);
        assert_ne!(run(None)["uuid"], run(None)["uuid"]);
    }

    fn serialize(runtime: &mut JsRuntime, source: &str) -> Result<String, Diagnostic> {
        runtime.with_context(|s| {
            let value = s.eval(source, "<worker-test>")?;
            serialize_plain_js_payload(s, value)
        })
    }

    #[test]
    fn plain_payload_preserves_order_and_reads_getters_once() {
        let mut runtime = JsRuntime::new(RuntimeLimits::standard()).unwrap();
        let raw = serialize(
            &mut runtime,
            r#"
            (() => {
                const define = Object.defineProperty;
                const shared = { value: -0 };
                const msg = {
                    9: true, 1: false,
                    get once() {
                        define(this, "once", { value: 1n });
                        return shared;
                    },
                    other: shared,
                    omitted: undefined,
                    array: [null, "é💡", 1.5, 1e-7, 1e21, 1e20],
                    empty: Object.create(null),
                    loneSurrogate: "\uD800",
                    [Symbol("ignored")]: 1n,
                };
                Object.defineProperty(msg, "toJSON", { get() { throw Error("toJSON read"); } });
                globalThis.Object = globalThis.Array = null;
                globalThis.JSON.stringify = () => { throw Error("stringify called"); };
                return msg;
            })()
        "#,
        )
        .unwrap();
        assert_eq!(
            raw,
            r#"{"1":false,"9":true,"once":{"value":0},"other":{"value":0},"array":[null,"é💡",1.5,1e-7,1e+21,100000000000000000000],"empty":{},"loneSurrogate":"\ud800"}"#
        );
    }

    #[test]
    fn plain_payload_rejects_non_data_values_even_with_spoofed_prototypes() {
        let mut runtime = JsRuntime::new(RuntimeLimits::standard()).unwrap();
        for source in [
            "undefined",
            "[undefined]",
            "[,]",
            "NaN",
            "Infinity",
            "-Infinity",
            "() => {}",
            "1n",
            "Symbol()",
            "new Proxy({}, { getPrototypeOf() { throw Error('proxy trap'); } })",
            "new (class {})()",
            "new URL('https://example.com/')",
            "Object.setPrototypeOf([], null)",
        ] {
            let err = serialize(&mut runtime, source).expect_err(source);
            assert_eq!(err.kind, DiagnosticKind::Exception, "{source}: {err}");
            assert!(err.message.starts_with("worker message"), "{source}: {err}");
        }
        for source in [
            "new Date()",
            "/./",
            "new Map()",
            "new Set()",
            "new Map().entries()",
            "new Set().values()",
            "new WeakMap()",
            "new WeakSet()",
            "new WeakRef({})",
            "Promise.resolve()",
            "new ArrayBuffer(4)",
            "new SharedArrayBuffer(4)",
            "new Uint8Array(4)",
            "new DataView(new ArrayBuffer(4))",
            "new Error()",
            "(function() { return arguments })()",
            "(function*(){})()",
            "Object(1)",
            "Object(true)",
            "Object('s')",
            "Object(Symbol())",
            "Object(1n)",
        ] {
            let source = format!("Object.setPrototypeOf({source}, Object.prototype)");
            let err = serialize(&mut runtime, &source).expect_err(&source);
            assert!(err.message.starts_with("worker message"), "{source}: {err}");
        }
        let err = runtime
            .with_context(|s| {
                let branded = js_runtime::new_branded(s, js_runtime::Brand::Url, ())?;
                let proto = js::null(s);
                assert_eq!(branded.set_prototype(s, proto.into()), Some(true));
                serialize_plain_js_payload(s, branded.into())
            })
            .unwrap_err();
        assert!(err.message.contains("host handles"), "{err}");

        runtime
            .load_module("namespace.mjs", "export const value = 1;")
            .unwrap();
        let err = runtime
            .with_module(|s, module| serialize_plain_js_payload(s, module.into()))
            .unwrap_err();
        assert!(err.message.contains("plain JSON data"), "{err}");

        let err = serialize(&mut runtime, "Array.prototype[0] = 42; [,]").unwrap_err();
        assert!(err.message.contains("sparse arrays"), "{err}");
    }

    #[test]
    fn plain_payload_enforces_depth_cycles_and_utf8_byte_limits() {
        let mut runtime = JsRuntime::new(RuntimeLimits::standard()).unwrap();
        let bounded = format!("'é'.repeat({})", (MAX_MESSAGE_BYTES - 2) / 2);
        assert_eq!(
            serialize(&mut runtime, &bounded).unwrap().len(),
            MAX_MESSAGE_BYTES
        );
        for source in [
            format!("'é'.repeat({})", MAX_MESSAGE_BYTES / 2),
            format!(r#"'\u0000'.repeat({})"#, MAX_MESSAGE_BYTES / 6 + 1),
            format!("({{ a: {bounded} }})"),
            format!("new Array({})", MAX_MESSAGE_BYTES + 1),
        ] {
            let err = serialize(&mut runtime, &source).expect_err(&source);
            assert_eq!(err.message, "worker message exceeds byte limit", "{source}");
        }
        let nested = |depth| format!("let x = 0; for (let i = 0; i < {depth}; i++) x = [x]; x");
        assert_eq!(
            serialize(&mut runtime, &nested(MAX_MESSAGE_DEPTH)).unwrap(),
            format!(
                "{}0{}",
                "[".repeat(MAX_MESSAGE_DEPTH),
                "]".repeat(MAX_MESSAGE_DEPTH)
            )
        );
        let err = serialize(
            &mut runtime,
            &format!("{{ {} }}", nested(MAX_MESSAGE_DEPTH + 1)),
        )
        .unwrap_err();
        assert_eq!(err.message, "worker message exceeds maximum nesting depth");
        let err = serialize(
            &mut runtime,
            "const cycle = {}; cycle.back = [cycle]; cycle",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "worker message cannot contain circular references"
        );
    }

    #[test]
    fn plain_payload_rejects_oversized_strings_without_poisoning_the_worker() {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            memory_limit_bytes: MIN_WORKER_HEAP_BYTES,
            entry_timeout: Duration::from_secs(2),
            ..RuntimeLimits::standard()
        })
        .unwrap();
        let err = serialize(
            &mut runtime,
            &format!("'a'.repeat({})", MAX_MESSAGE_BYTES + 1),
        )
        .unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Exception);
        assert_eq!(err.message, "worker message exceeds byte limit");
        // Ibex stores flat strings. A 64 MiB repeat exceeds the engine's own
        // limit before serialization runs; this must also be recoverable.
        let err = serialize(&mut runtime, "'a'.repeat(64 * 1024 * 1024)").unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Exception);
        assert_eq!(serialize(&mut runtime, "'alive'").unwrap(), "\"alive\"");
    }

    #[test]
    fn plain_payload_counts_properties_omitted_as_undefined() {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            entry_timeout: Duration::from_secs(2),
            ..RuntimeLimits::standard()
        })
        .unwrap();
        let undefined_properties = |count| {
            format!(
                "(() => {{ const obj = Object.create(null); for (let i = 0; i < {count}; i++) obj[i] = undefined; return obj; }})()"
            )
        };
        assert_eq!(
            serialize(&mut runtime, &undefined_properties(MAX_MESSAGE_BYTES)).unwrap(),
            "{}"
        );
        let err =
            serialize(&mut runtime, &undefined_properties(MAX_MESSAGE_BYTES + 1)).unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::Exception);
        assert_eq!(err.message, "worker message exceeds byte limit");
    }

    #[test]
    fn worker_round_trips_lone_surrogates() {
        let config = WorkerConfig::new(
            "echo",
            "echo.mjs",
            "export function onMessage(value) { postMessage(value); }",
        );
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::default()).unwrap();
        assert!(worker.step_quantum(0));
        let mut owner = JsRuntime::new(RuntimeLimits::standard()).unwrap();
        let raw = serialize(
            &mut owner,
            r#"({loneSurrogate: "\uD800", "\uDFFF": "key"})"#,
        )
        .unwrap();
        worker.post_message(WorkerPayload::Json(raw)).unwrap();
        assert!(worker.step_quantum(1));
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(WorkerPayload::Json(
                r#"{"loneSurrogate":"\ud800","\udfff":"key"}"#.into()
            )))
        );
    }

    #[test]
    fn json_payload_validates_syntax_and_exact_depth() {
        for raw in [
            "",
            "01",
            "+1",
            "1.",
            ".1",
            "-.1",
            "1e+",
            "NaN",
            "Infinity",
            "[1,]",
            r#"{"x":0,}"#,
            "{true:0}",
            "\"a\u{001f}b\"",
            r#""\uD80""#,
            r#""\uD80g""#,
            r#""\x00""#,
            "false null",
            "null\x0c",
            "[true false]",
        ] {
            let err = validate_json_payload(raw).expect_err(raw);
            assert_eq!(err.code, "E_PAYLOAD_INVALID", "{raw:?}");
            assert!(err.message.contains("valid JSON"), "{raw:?}: {err}");
        }
        validate_json_payload(concat!(
            " \t\r\n",
            r#"{"\uD800":[null,true,false,-0,1.25e-2,-1E+99,1e999,{},[],"💡\"\\\/\b\f\n\r\t\uDFFF"]}"#
        ))
        .unwrap();
        let nested = |levels| format!("{}0{}", "[".repeat(levels), "]".repeat(levels));
        validate_json_payload(&nested(MAX_MESSAGE_DEPTH)).unwrap();
        let err = validate_json_payload(&nested(MAX_MESSAGE_DEPTH + 1)).unwrap_err();
        assert_eq!(err.code, "E_PAYLOAD_INVALID");
        assert!(err.message.contains("nesting depth"));
    }

    #[test]
    fn terminating_lockstep_worker_inside_another_runtime_defers_lease_release() {
        let budget = WorkerSessionMemoryBudget::standard();
        let config = WorkerConfig::new("retire", "retire.mjs", "export function onMessage() {}");
        let mut worker = LockstepWorker::new(config, &budget).unwrap();
        assert!(worker.step_quantum(0));
        assert_eq!(worker.try_recv(), None);

        let worker = RefCell::new(worker);
        let retained_budget = budget.clone();
        let mut outer = JsRuntime::new(RuntimeLimits::standard()).unwrap();
        outer
            .with_context(|s| {
                let terminate = new_closure(s, move |_, _, _| {
                    let mut worker = worker.borrow_mut();
                    worker.terminate();
                    assert!(worker.is_closed());
                    assert_eq!(retained_budget.reserved_bytes(), DEFAULT_WORKER_HEAP_BYTES);
                })?;
                let receiver = js::undefined(s);
                terminate
                    .call(s, receiver.into(), &[])
                    .ok_or(PendingException)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(budget.reserved_bytes(), 0);
    }

    #[test]
    fn worker_loads_ibex_bytecode_and_rejects_invalid_containers_without_source_fallback() {
        let budget = WorkerSessionMemoryBudget::standard();
        let source = "export function onMessage(msg) { postMessage(msg + 1); }";
        let bytecode = js_runtime::compile_module_bytecode("cached.mjs", source).unwrap();
        let config = WorkerConfig::new("cached", "cached.mjs", "postMessage('source fallback')");
        let mut worker =
            LockstepWorker::new(config.clone().with_bytecode(bytecode.clone()), &budget).unwrap();
        assert!(worker.step_quantum(0));
        assert_eq!(worker.try_recv(), None);
        worker
            .post_message(WorkerPayload::Json("41".into()))
            .unwrap();
        assert!(worker.step_quantum(1));
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(WorkerPayload::Json("42".into())))
        );
        worker.terminate();

        let mut malformed = bytecode;
        malformed.pop();
        let wrong_origin = js_runtime::compile_module_bytecode("other.mjs", source).unwrap();
        for (bytecode, expected_message) in [
            (malformed, "lengths do not match container size"),
            (wrong_origin, "logical origin"),
        ] {
            let mut worker =
                LockstepWorker::new(config.clone().with_bytecode(bytecode), &budget).unwrap();
            assert!(worker.step_quantum(0));
            let event = worker.try_recv();
            assert!(
                matches!(&event, Some(WorkerEvent::Error(err))
                    if err.code == "E_WORKER_EXCEPTION" && err.message.contains(expected_message)),
                "{event:?}"
            );
            assert_eq!(worker.try_recv(), Some(WorkerEvent::Terminated));
            assert_eq!(budget.reserved_bytes(), 0);
        }
    }

    #[test]
    fn worker_reports_checkpoint_timeout_buffer_oom_and_unhandled_rejection() {
        let config = WorkerConfig::new(
            "faults",
            "faults.mjs",
            r#"
            export const onMessage = null;
            self.onmessage = msg => {
                switch (msg) {
                    case "timeout":
                        function spin() { Promise.resolve().then(spin); }
                        spin();
                        break;
                    case "oom":
                        new ArrayBuffer(32 * 1024 * 1024);
                        break;
                    case "exception":
                        throw new Error("out of memory");
                    case "rejection":
                        Promise.reject(new Error("worker promise rejected"));
                        break;
                    default:
                        Promise.resolve(msg).then(postMessage);
                }
            };
        "#,
        );
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::standard()).unwrap();
        assert!(worker.step_quantum(0));
        assert_eq!(worker.try_recv(), None);
        for (mode, code, message) in [
            ("timeout", "E_WORKER_TIMEOUT", "timeout"),
            (
                "oom",
                "E_WORKER_OOM",
                "ArrayBuffer allocation limit exceeded",
            ),
            ("exception", "E_WORKER_EXCEPTION", "out of memory"),
            ("rejection", "E_WORKER_EXCEPTION", "worker promise rejected"),
        ] {
            worker
                .post_message(WorkerPayload::Json(format!(r#""{mode}""#)))
                .unwrap();
            assert!(worker.step_quantum(1));
            let error = worker.try_recv();
            assert!(
                matches!(&error, Some(WorkerEvent::Error(err))
                if err.code == code && err.message.contains(message)),
                "{mode}: {error:?}"
            );
            assert_eq!(worker.try_recv(), None, "{mode}");

            worker
                .post_message(WorkerPayload::Json("42".into()))
                .unwrap();
            assert!(worker.step_quantum(2));
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Message(WorkerPayload::Json("42".into())))
            );
            assert_eq!(worker.try_recv(), None);
        }
    }

    #[test]
    fn managed_heap_oom_reports_once_and_releases_the_worker_lease() {
        let budget = WorkerSessionMemoryBudget::new(MIN_WORKER_HEAP_BYTES);
        let mut config = WorkerConfig::new(
            "heap",
            "heap.mjs",
            r#"
            function exhaustHeap() {
                const kept = [];
                while (true) kept.push(Array(128).fill(42));
            }
            export function onMessage([inCheckpoint, messageCount]) {
                for (let i = 0; i < messageCount; i++) postMessage(i);
                if (inCheckpoint) Promise.resolve().then(exhaustHeap);
                else exhaustHeap();
            }
            "#,
        );
        config.heap_limit_bytes = MIN_WORKER_HEAP_BYTES;
        config.turn_timeout = Duration::from_secs(2);
        for (in_checkpoint, message_count) in [(false, 1), (true, OUTBOUND_MAILBOX_CAPACITY)] {
            let mut worker = LockstepWorker::new(config.clone(), &budget).unwrap();
            assert!(worker.step_quantum(0));
            worker
                .post_message(WorkerPayload::Json(format!(
                    "[{in_checkpoint},{message_count}]"
                )))
                .unwrap();
            assert!(worker.step_quantum(1));
            assert!(worker.is_closed(), "inCheckpoint={in_checkpoint}");
            assert!(worker.has_outbound());
            assert_eq!(budget.reserved_bytes(), 0);
            assert_eq!(
                worker
                    .post_message(WorkerPayload::Json("null".into()))
                    .unwrap_err()
                    .code,
                "E_WORKER_CLOSED"
            );
            for i in 0..message_count.min(OUTBOUND_MAILBOX_CAPACITY - 2) {
                assert_eq!(
                    worker.try_recv(),
                    Some(WorkerEvent::Message(WorkerPayload::Json(i.to_string())))
                );
            }
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Error(WorkerError::new(
                    "E_WORKER_OOM",
                    "out of memory"
                )))
            );
            assert_eq!(worker.try_recv(), Some(WorkerEvent::Terminated));
            assert_eq!(worker.try_recv(), None);
        }
    }

    #[test]
    fn rejection_getter_delivers_messages_and_follow_up_jobs_in_the_same_quantum() {
        let config = WorkerConfig::new(
            "rejection",
            "rejection.mjs",
            r#"
            export function onMessage() {
                const error = new Error();
                Object.defineProperty(error, "stack", { value: "" });
                Object.defineProperty(error, "message", {
                    get() {
                        postMessage("getter");
                        Promise.resolve("job").then(postMessage);
                        return "unhandled";
                    }
                });
                Promise.reject(error);
            }
            "#,
        );
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::default()).unwrap();
        assert!(worker.step_quantum(0));
        worker
            .post_message(WorkerPayload::Json("null".into()))
            .unwrap();
        assert!(worker.step_quantum(1));
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(WorkerPayload::Json(
                r#""getter""#.into()
            )))
        );
        let event = worker.try_recv();
        assert!(
            matches!(&event, Some(WorkerEvent::Error(err))
                if err.code == "E_WORKER_EXCEPTION" && err.message == "unhandled"),
            "{event:?}"
        );
        assert_eq!(
            worker.try_recv(),
            Some(WorkerEvent::Message(WorkerPayload::Json(r#""job""#.into())))
        );
        assert_eq!(worker.try_recv(), None);
    }

    #[test]
    fn worker_image_checks_arguments_and_snapshots_after_options() {
        let config = WorkerConfig::new(
            "image",
            "image.mjs",
            r#"
            export function onMessage() {
                const bytes = new Uint8Array([0, 1, 2, 3, 4, 5]).subarray(1, 5);
                const failures = [];
                for (const args of [
                    [bytes, 1], [bytes, 1, 1, null, null], [bytes, Object(1), 1],
                    [bytes, NaN, 1], [bytes, Infinity, 1], [bytes, 1.5, 1], [bytes, 0, 1],
                    [bytes, 8193, 1], [bytes, 8192, 8192], [bytes, 2, 1], [[], 1, 1],
                    [bytes, 1, 1, []], [bytes, 1, 1, () => {}],
                    [bytes, 1, 1, { premultiplied: Object(true) }],
                ]) {
                    try { postImagePixels(...args); } catch (error) { failures.push(error.name); }
                }
                postImagePixels(bytes, 1, 1);
                postImagePixels(bytes, 1, 1, null);
                postImagePixels(bytes, 1, 1, { get premultiplied() { bytes[0] = 9; return true; } });
                try {
                    postImagePixels(bytes, 1, 1, {
                        get premultiplied() { bytes.buffer.transfer(); return false; },
                    });
                } catch (error) { failures.push(error.message); }
                postMessage(failures);
            }
        "#,
        );
        let mut worker =
            LockstepWorker::new(config, &WorkerSessionMemoryBudget::standard()).unwrap();
        assert!(worker.step_quantum(0));
        worker
            .post_message(WorkerPayload::Json("null".into()))
            .unwrap();
        assert!(worker.step_quantum(1));
        for (premultiplied, pixels) in [
            (false, [1, 2, 3, 4]),
            (false, [1, 2, 3, 4]),
            (true, [9, 2, 3, 4]),
        ] {
            assert_eq!(
                worker.try_recv(),
                Some(WorkerEvent::Message(WorkerPayload::ImagePixels {
                    width: 1,
                    height: 1,
                    premultiplied,
                    pixels: Arc::new(pixels.to_vec()),
                }))
            );
        }
        let Some(WorkerEvent::Message(WorkerPayload::Json(raw))) = worker.try_recv() else {
            panic!("expected image validation results");
        };
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&raw).unwrap(),
            [
                "TypeError",
                "TypeError",
                "TypeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "TypeError",
                "TypeError",
                "TypeError",
                "TypeError",
                "worker image pixels has a detached ArrayBuffer",
            ]
        );
        assert_eq!(worker.try_recv(), None);
    }
}
