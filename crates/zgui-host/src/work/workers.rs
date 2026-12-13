//! Owner-thread isolated compute worker bindings with staged reload deferral,
//! live OS-thread workers, and deterministic lockstep preview scheduling.
use super::{
    ImagePool, Mode, Work, expect_function, expect_string, install_fn, owner, set_prop,
    throw_service_error,
};
use crate::{
    assets::{AssetSource, fixture::FixtureRuntime},
    package::{Package, ResourceProfile},
};
use host_services::compute_worker::{
    DeterministicWorkerEnv, LiveWorkerHandle, LockstepWorker, MAX_WORKER_TURN_TIMEOUT_MS,
    MAX_WORKERS_PER_SESSION, MIN_WORKER_HEAP_BYTES, MIN_WORKER_TURN_TIMEOUT_MS, WorkerConfig,
    WorkerError, WorkerEvent, WorkerInbox, WorkerPayload, WorkerSessionMemoryBudget,
    serialize_plain_js_payload, validate_json_payload,
};
use js_runtime::{
    JsResult, PendingException, VerifiedModulePayload,
    helpers::{
        alloc_bytes, alloc_string, get_prop, parse_json_bytes, read_uint8_array, throw_range_error,
        throw_type_error,
    },
    js, new_closure,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, VecDeque},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

enum WorkersBackend {
    Live {
        budget: WorkerSessionMemoryBudget,
    },
    Preview {
        fixture: Rc<FixtureRuntime>,
        budget: WorkerSessionMemoryBudget,
    },
}

enum WorkerHandleKind {
    Staged {
        config: WorkerConfig,
        queued: WorkerInbox,
    },
    Live(LiveWorkerHandle),
    Lockstep(Box<LockstepWorker>),
}

struct WorkerListener {
    id: u64,
    callback: js::Global<js::Function>,
}

struct WorkerEntry {
    handle: WorkerHandleKind,
    on_message: Vec<WorkerListener>,
    on_error: Vec<WorkerListener>,
    /// Native `ImageHandle`s minted by this worker; deterministically revoked when
    /// the worker terminates, crashes, or the session stops.
    owned_images: HashMap<String, usize>,
}

pub(crate) struct WorkerDelivery {
    pub(crate) generation: u64,
    pub(crate) worker_id: u64,
    pub(crate) event: WorkerEvent,
}

pub(crate) enum WorkerStep {
    Delivery(WorkerDelivery),
    QuantumStepped,
}

pub(super) struct WorkersState {
    package: Option<Rc<Package>>,
    profile: ResourceProfile,
    backend: WorkersBackend,
    staging: Cell<bool>,
    entries: RefCell<BTreeMap<u64, WorkerEntry>>,
    buffered: RefCell<VecDeque<WorkerDelivery>>,
    next_listener_id: Cell<u64>,
    poll_cursor: Cell<u64>,
}

impl WorkersState {
    pub(super) fn new(package: Option<Rc<Package>>, source: &AssetSource) -> Self {
        let profile = package.as_deref().map_or(ResourceProfile::Standard, |pkg| {
            pkg.manifest.resource_profile
        });
        let budget = profile.worker_session_budget();
        let backend = match source {
            AssetSource::Fixture(fixture) => WorkersBackend::Preview {
                fixture: fixture.clone(),
                budget,
            },
            AssetSource::Live(_) => WorkersBackend::Live { budget },
        };
        Self {
            package,
            profile,
            backend,
            staging: Cell::new(false),
            entries: RefCell::new(BTreeMap::new()),
            buffered: RefCell::new(VecDeque::new()),
            next_listener_id: Cell::new(0),
            poll_cursor: Cell::new(0),
        }
    }

    pub(super) fn begin_staged_mount(&self) {
        self.staging.set(true);
    }

    pub(super) fn commit_staged_mount(&self, generation: u64, wake: &Arc<dyn Fn() + Send + Sync>) {
        self.staging.set(false);
        let mut entries = self.entries.borrow_mut();
        let mut woke = false;
        let ids: Vec<u64> = entries.keys().copied().collect();
        for id in ids {
            let Some(entry) = entries.get_mut(&id) else {
                continue;
            };
            let staged = match &mut entry.handle {
                WorkerHandleKind::Staged { config, queued } => {
                    let cfg = config.clone();
                    let msgs = std::mem::replace(queued, WorkerInbox::new(cfg.mailbox_limit_bytes));
                    Some((cfg, msgs))
                }
                _ => None,
            };
            let Some((config, queued)) = staged else {
                continue;
            };
            woke = true;
            match self.activate_handle(config, wake) {
                Ok(mut active) => {
                    for msg in queued.into_messages() {
                        let res = match &mut active {
                            WorkerHandleKind::Live(h) => h.post_message(msg),
                            WorkerHandleKind::Lockstep(h) => h.post_message(msg),
                            WorkerHandleKind::Staged { .. } => Ok(()),
                        };
                        if let Err(err) = res {
                            self.buffered.borrow_mut().push_back(WorkerDelivery {
                                generation,
                                worker_id: id,
                                event: WorkerEvent::Error(err),
                            });
                            break;
                        }
                    }
                    entry.handle = active;
                }
                Err(err) => {
                    self.buffered.borrow_mut().push_back(WorkerDelivery {
                        generation,
                        worker_id: id,
                        event: WorkerEvent::Error(err),
                    });
                    self.buffered.borrow_mut().push_back(WorkerDelivery {
                        generation,
                        worker_id: id,
                        event: WorkerEvent::Terminated,
                    });
                }
            }
        }
        drop(entries);
        if woke {
            wake();
        }
    }

    fn activate_handle(
        &self,
        mut config: WorkerConfig,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<WorkerHandleKind, WorkerError> {
        match &self.backend {
            WorkersBackend::Live { budget } => {
                config.deterministic_env = None;
                let handle = LiveWorkerHandle::spawn(config, budget, Arc::clone(wake))?;
                Ok(WorkerHandleKind::Live(handle))
            }
            WorkersBackend::Preview { fixture, budget } => {
                config.deterministic_env = Some(DeterministicWorkerEnv {
                    initial_epoch_ms: fixture.worker_now_ms(),
                    rng_seed: fixture.next_worker_seed(),
                    crypto_seed: fixture
                        .is_virtual()
                        .then(|| fixture.next_worker_crypto_seed()),
                });
                let handle = LockstepWorker::new(config, budget)?;
                Ok(WorkerHandleKind::Lockstep(Box::new(handle)))
            }
        }
    }

    pub(super) fn count(&self) -> usize {
        self.entries.borrow().len()
    }

    pub(super) fn reserved_heap_bytes(&self) -> u64 {
        let budget = match &self.backend {
            WorkersBackend::Live { budget } | WorkersBackend::Preview { budget, .. } => budget,
        };
        budget.reserved_bytes() as u64
    }

    pub(super) fn pending_count(&self) -> usize {
        self.buffered.borrow().len()
            + self
                .entries
                .borrow()
                .values()
                .map(|entry| match &entry.handle {
                    WorkerHandleKind::Staged { queued, .. } => 1 + queued.len(),
                    WorkerHandleKind::Lockstep(worker) => {
                        usize::from(worker.has_outbound())
                            + usize::from(worker.has_pending_quantum())
                    }
                    WorkerHandleKind::Live(worker) => usize::from(worker.has_peeked_event()),
                })
                .sum::<usize>()
    }

    pub(super) fn has_events(&self) -> bool {
        if !self.buffered.borrow().is_empty() {
            return true;
        }
        if self.staging.get() {
            return false;
        }
        let mut entries = self.entries.borrow_mut();
        for entry in entries.values_mut() {
            match &mut entry.handle {
                WorkerHandleKind::Lockstep(worker) => {
                    if worker.has_outbound() || worker.has_pending_quantum() {
                        return true;
                    }
                }
                WorkerHandleKind::Live(worker) => {
                    if worker.has_events() {
                        return true;
                    }
                }
                WorkerHandleKind::Staged { .. } => {}
            }
        }
        false
    }

    pub(super) fn next_step(&self, generation: u64) -> Option<WorkerStep> {
        if let Some(delivery) = self.buffered.borrow_mut().pop_front() {
            return Some(WorkerStep::Delivery(delivery));
        }
        if self.staging.get() {
            return None;
        }
        let mut entries = self.entries.borrow_mut();
        if entries.is_empty() {
            return None;
        }
        let after = self.poll_cursor.get();
        let keys: Vec<u64> = entries
            .range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
            .map(|(&k, _)| k)
            .chain(entries.range(..=after).map(|(&k, _)| k))
            .collect();

        // First drain any ready outbound messages across workers in fair round-robin order.
        for &id in &keys {
            let Some(entry) = entries.get_mut(&id) else {
                continue;
            };
            let event = match &mut entry.handle {
                WorkerHandleKind::Live(worker) => worker.try_recv(),
                WorkerHandleKind::Lockstep(worker) => worker.try_recv(),
                WorkerHandleKind::Staged { .. } => None,
            };
            if let Some(event) = event {
                self.poll_cursor.set(id);
                return Some(WorkerStep::Delivery(WorkerDelivery {
                    generation,
                    worker_id: id,
                    event,
                }));
            }
        }

        // In deterministic preview mode, step at most one lockstep quantum on the next ready worker.
        if let WorkersBackend::Preview { fixture, .. } = &self.backend {
            let now_ms = fixture.worker_now_ms();
            for &id in &keys {
                let Some(entry) = entries.get_mut(&id) else {
                    continue;
                };
                if let WorkerHandleKind::Lockstep(worker) = &mut entry.handle
                    && worker.has_pending_quantum()
                {
                    worker.step_quantum(now_ms);
                    self.poll_cursor.set(id);
                    if let Some(event) = worker.try_recv() {
                        return Some(WorkerStep::Delivery(WorkerDelivery {
                            generation,
                            worker_id: id,
                            event,
                        }));
                    }
                    return Some(WorkerStep::QuantumStepped);
                }
            }
        }
        None
    }

    pub(super) fn stop_all(&self) {
        self.buffered.borrow_mut().clear();
        for entry in self.entries.borrow_mut().values_mut() {
            match &mut entry.handle {
                WorkerHandleKind::Live(worker) => worker.terminate(),
                WorkerHandleKind::Lockstep(worker) => worker.terminate(),
                WorkerHandleKind::Staged { queued, .. } => queued.clear(),
            }
        }
    }

    pub(super) fn clear(&self) {
        self.stop_all();
        self.entries.borrow_mut().clear();
        self.buffered.borrow_mut().clear();
    }

    pub(super) fn clear_js_handles(&self) {
        for entry in self.entries.borrow_mut().values_mut() {
            entry.on_message.clear();
            entry.on_error.clear();
        }
    }

    fn next_listener_id(&self) -> u64 {
        let next = self.next_listener_id.get().wrapping_add(1);
        self.next_listener_id.set(next);
        next
    }
}

impl Work {
    pub(super) fn install_workers<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        services: js::Local<'s, js::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "spawnWorker", move |s, args| {
            let name = expect_string(s, args.get(0))?;
            Ok(owner(&weak, s)?.spawn_worker(s, name, args.get(1))?.into())
        })
    }

    fn check_worker_capacity(&self, s: &mut js::Scope<'_, '_>) -> JsResult<()> {
        if self.workers.entries.borrow().len() >= MAX_WORKERS_PER_SESSION {
            return Err(throw_service_error(
                s,
                "E_RESOURCE_LIMIT",
                &format!("maximum of {MAX_WORKERS_PER_SESSION} concurrent compute workers reached"),
            ));
        }
        Ok(())
    }

    fn spawn_worker<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        name: String,
        options: js::Local<'s, js::Value>,
    ) -> JsResult<js::Local<'s, js::Object>> {
        self.require_creation(s)?;
        self.check_worker_capacity(s)?;
        let package = self.workers.package.as_ref().ok_or_else(|| {
            throw_service_error(
                s,
                "E_CAPABILITY",
                "compute workers require a sealed application package",
            )
        })?;
        let (module_id, payload) = package.load_worker_payload(&name).map_err(|msg| {
            let code = if msg.contains("integrity mismatch") {
                "E_BUNDLE"
            } else {
                "E_CAPABILITY"
            };
            throw_service_error(s, code, &msg)
        })?;

        let profile = self.workers.profile;
        let mut heap_limit_bytes = profile.default_worker_heap_bytes();
        let mut turn_timeout = profile.default_worker_turn_timeout();
        let mut initial_on_message = Vec::new();
        let mut initial_on_error = Vec::new();

        if !options.is_null_or_undefined() {
            let obj = js::Local::<js::Object>::try_from(options)
                .map_err(|_| throw_type_error(s, "spawnWorker options must be an object"))?;
            let val = get_prop(s, obj, "maxHeapBytes")?;
            if !val.is_undefined() {
                let max_heap_bytes = profile.max_worker_heap_bytes();
                let bytes = js::Local::<js::Number>::try_from(val)
                    .ok()
                    .map(|n| n.value())
                    .filter(|n| {
                        n.fract() == 0.0
                            && (MIN_WORKER_HEAP_BYTES as f64..=max_heap_bytes as f64).contains(n)
                    })
                    .ok_or_else(|| {
                        throw_range_error(
                            s,
                            &format!(
                                "worker maxHeapBytes must be an integer between {MIN_WORKER_HEAP_BYTES} and {max_heap_bytes}"
                            ),
                        )
                    })?;
                heap_limit_bytes = bytes as usize;
            }
            let val = get_prop(s, obj, "turnTimeoutMs")?;
            if !val.is_undefined() {
                let ms = js::Local::<js::Number>::try_from(val)
                    .ok()
                    .map(|n| n.value())
                    .filter(|n| {
                        n.fract() == 0.0
                            && (MIN_WORKER_TURN_TIMEOUT_MS as f64
                                ..=MAX_WORKER_TURN_TIMEOUT_MS as f64)
                                .contains(n)
                    })
                    .ok_or_else(|| {
                        throw_range_error(
                            s,
                            &format!(
                                "worker turnTimeoutMs must be an integer between {MIN_WORKER_TURN_TIMEOUT_MS} and {MAX_WORKER_TURN_TIMEOUT_MS}"
                            ),
                        )
                    })?;
                turn_timeout = Duration::from_millis(ms as u64);
            }
            for (prop, listeners) in [
                ("onMessage", &mut initial_on_message),
                ("onError", &mut initial_on_error),
            ] {
                let val = get_prop(s, obj, prop)?;
                if !val.is_undefined() {
                    let cb = js::Local::<js::Function>::try_from(val).map_err(|_| {
                        throw_type_error(s, &format!("worker {prop} option must be a function"))
                    })?;
                    listeners.push(WorkerListener {
                        id: self.workers.next_listener_id(),
                        callback: js::Global::new(s, cb),
                    });
                }
            }
            // Option getters can spawn workers reentrantly.
            self.check_worker_capacity(s)?;
        }

        let mut config = match payload {
            VerifiedModulePayload::Source(source) => WorkerConfig::new(name, module_id, source),
            VerifiedModulePayload::Bytecode(bytes) => {
                WorkerConfig::new(name, module_id, "").with_bytecode(bytes)
            }
            VerifiedModulePayload::CachedSource { .. } => {
                return Err(throw_service_error(
                    s,
                    "E_BUNDLE",
                    &format!("sealed worker {name:?} must use source or packaged bytecode"),
                ));
            }
        };
        config.heap_limit_bytes = heap_limit_bytes;
        config.turn_timeout = turn_timeout;
        config.max_binary_message_bytes = profile.max_worker_binary_message_bytes();
        config.mailbox_limit_bytes = profile.worker_mailbox_bytes();

        let id = self.id(s)?;
        let js_handle = js::Object::new(s)?;
        let weak = Rc::downgrade(self);
        install_fn(s, js_handle, "postMessage", move |s, args| {
            owner(&weak, s)?.worker_post_message(s, id, args.get(0))?;
            Ok(js::undefined(s).into())
        })?;
        for (name, is_error) in [("onMessage", false), ("onError", true)] {
            let weak = Rc::downgrade(self);
            install_fn(s, js_handle, name, move |s, args| {
                let cb = expect_function(s, args.get(0))?;
                Ok(owner(&weak, s)?
                    .worker_add_listener(s, id, cb, is_error)?
                    .into())
            })?;
        }
        let weak = Rc::downgrade(self);
        install_fn(s, js_handle, "terminate", move |s, _| {
            if let Some(owner) = weak.upgrade() {
                owner.worker_terminate(id);
            }
            Ok(js::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, js_handle, "isTerminated", move |s, _| {
            let terminated = weak
                .upgrade()
                .is_none_or(|owner| !owner.workers.entries.borrow().contains_key(&id));
            Ok(js::Boolean::new(s, terminated).into())
        })?;
        let handle = if self.workers.staging.get() {
            WorkerHandleKind::Staged {
                config,
                queued: WorkerInbox::new(profile.worker_mailbox_bytes()),
            }
        } else {
            self.workers
                .activate_handle(config, &self.wake)
                .map_err(|err| throw_service_error(s, err.code, &err.message))?
        };

        self.workers.entries.borrow_mut().insert(
            id,
            WorkerEntry {
                handle,
                on_message: initial_on_message,
                on_error: initial_on_error,
                owned_images: HashMap::new(),
            },
        );
        if !self.workers.staging.get() {
            (self.wake)();
        }

        Ok(js_handle)
    }

    fn worker_post_message<'s>(
        &self,
        s: &mut js::Scope<'s, '_>,
        id: u64,
        payload: js::Local<'s, js::Value>,
    ) -> JsResult<()> {
        let message = if let Ok(view) = js::Local::<js::Uint8Array>::try_from(payload) {
            let max_binary_bytes = self.workers.profile.max_worker_binary_message_bytes();
            if view.byte_length(s) > max_binary_bytes {
                return Err(throw_service_error(
                    s,
                    "E_PAYLOAD_INVALID",
                    &format!("worker binary message exceeds {max_binary_bytes} byte limit"),
                ));
            }
            WorkerPayload::Binary(read_uint8_array(
                s,
                view,
                max_binary_bytes,
                "worker binary message",
            )?)
        } else {
            let raw = serialize_plain_js_payload(s, payload)?;
            validate_json_payload(&raw)
                .map_err(|err| throw_service_error(s, err.code, &err.message))?;
            WorkerPayload::Json(raw)
        };
        let mut entries = self.workers.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&id) else {
            drop(entries);
            return Err(throw_service_error(
                s,
                "E_WORKER_CLOSED",
                "worker is terminated",
            ));
        };
        let result = match &mut entry.handle {
            WorkerHandleKind::Staged { queued, .. } => queued.push(message),
            WorkerHandleKind::Live(worker) => worker.post_message(message),
            WorkerHandleKind::Lockstep(worker) => worker.post_message(message),
        };
        drop(entries);
        result.map_err(|err| throw_service_error(s, err.code, &err.message))?;
        if !self.workers.staging.get() {
            (self.wake)();
        }
        Ok(())
    }

    fn worker_add_listener<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        worker_id: u64,
        callback: js::Local<'s, js::Function>,
        is_error: bool,
    ) -> JsResult<js::Local<'s, js::Function>> {
        let listener_id = self.workers.next_listener_id();
        let weak = Rc::downgrade(self);
        let unsubscribe = new_closure(s, move |_, _, _| {
            if let Some(owner) = weak.upgrade()
                && let Some(entry) = owner.workers.entries.borrow_mut().get_mut(&worker_id)
            {
                let target = if is_error {
                    &mut entry.on_error
                } else {
                    &mut entry.on_message
                };
                target.retain(|item| item.id != listener_id);
            }
        })?;
        if let Some(entry) = self.workers.entries.borrow_mut().get_mut(&worker_id) {
            let target = if is_error {
                &mut entry.on_error
            } else {
                &mut entry.on_message
            };
            target.push(WorkerListener {
                id: listener_id,
                callback: js::Global::new(s, callback),
            });
        }
        Ok(unsubscribe)
    }

    fn release_worker_image(&self, worker_id: u64, src: &str, charged_bytes: usize) {
        if let Some(entry) = self.workers.entries.borrow_mut().get_mut(&worker_id) {
            entry.owned_images.remove(src);
        }
        if self.mode.get() != Mode::Disposed && self.image_blobs.release(src) {
            self.images.release_live(ImagePool::Direct, charged_bytes);
            if self.mode.get() == Mode::Mounted {
                (self.wake)();
            }
        }
    }

    fn revoke_worker_images(&self, owned: HashMap<String, usize>) {
        if owned.is_empty() || self.mode.get() == Mode::Disposed {
            return;
        }
        let mut revoked = false;
        for (src, charged_bytes) in owned {
            if self.image_blobs.release(&src) {
                self.images.release_live(ImagePool::Direct, charged_bytes);
                revoked = true;
            }
        }
        if revoked && self.mode.get() == Mode::Mounted {
            (self.wake)();
        }
    }

    pub(super) fn revoke_all_worker_images(&self) {
        let owned: Vec<HashMap<String, usize>> = self
            .workers
            .entries
            .borrow_mut()
            .values_mut()
            .map(|entry| std::mem::take(&mut entry.owned_images))
            .filter(|images| !images.is_empty())
            .collect();
        for images in owned {
            self.revoke_worker_images(images);
        }
    }

    fn worker_terminate(&self, id: u64) {
        let removed = self.workers.entries.borrow_mut().remove(&id);
        if let Some(mut entry) = removed {
            match &mut entry.handle {
                WorkerHandleKind::Live(worker) => worker.terminate(),
                WorkerHandleKind::Lockstep(worker) => worker.terminate(),
                WorkerHandleKind::Staged { queued, .. } => queued.clear(),
            }
            self.revoke_worker_images(entry.owned_images);
        }
        self.workers
            .buffered
            .borrow_mut()
            .retain(|delivery| delivery.worker_id != id);
    }

    pub(crate) fn begin_staged_workers(&self) {
        self.workers.begin_staged_mount();
    }

    pub(crate) fn commit_staged_workers(&self) {
        self.workers
            .commit_staged_mount(self.generation, &self.wake);
    }

    pub(crate) fn next_worker_step(&self) -> Option<WorkerStep> {
        if self.mode.get() != Mode::Mounted {
            return None;
        }
        self.workers.next_step(self.generation)
    }

    fn mint_worker_image_handle<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        worker_id: u64,
        width: u32,
        height: u32,
        premultiplied: bool,
        pixels: Arc<Vec<u8>>,
    ) -> JsResult<Result<js::Local<'s, js::Object>, WorkerError>> {
        let charged_bytes = pixels.len();
        if !self
            .images
            .try_charge_live(ImagePool::Direct, charged_bytes)
        {
            return Ok(Err(WorkerError::new(
                "E_RESOURCE_LIMIT",
                "session direct image budget exceeded",
            )));
        }
        let src = match self
            .image_blobs
            .register_raw_rgba(width, height, pixels, premultiplied)
        {
            Ok(src) => src,
            Err(error) => {
                self.images.release_live(ImagePool::Direct, charged_bytes);
                return Ok(Err(WorkerError::new(
                    "E_PAYLOAD_INVALID",
                    error.to_string(),
                )));
            }
        };
        {
            let mut entries = self.workers.entries.borrow_mut();
            let Some(entry) = entries.get_mut(&worker_id) else {
                drop(entries);
                if self.image_blobs.release(&src) {
                    self.images.release_live(ImagePool::Direct, charged_bytes);
                }
                return Ok(Err(WorkerError::new(
                    "E_WORKER_CLOSED",
                    "worker is terminated",
                )));
            };
            entry.owned_images.insert(src.clone(), charged_bytes);
        }
        let initialized = (|| {
            let object = js::Object::new(s)?;
            let kind = alloc_string(s, "imageHandle")?;
            set_prop(s, object, "kind", kind.into())?;
            let js_src = alloc_string(s, &src)?;
            set_prop(s, object, "src", js_src.into())?;
            let js_width = js::Integer::new_from_unsigned(s, width);
            set_prop(s, object, "width", js_width.into())?;
            let js_height = js::Integer::new_from_unsigned(s, height);
            set_prop(s, object, "height", js_height.into())?;
            let id = src.clone();
            let weak = Rc::downgrade(self);
            install_fn(s, object, "release", move |s, _| {
                if let Some(owner) = weak.upgrade() {
                    owner.release_worker_image(worker_id, &id, charged_bytes);
                }
                Ok(js::undefined(s).into())
            })?;
            Ok(object)
        })();
        match initialized {
            Ok(object) => Ok(Ok(object)),
            Err(error) => {
                self.release_worker_image(worker_id, &src, charged_bytes);
                Err(error)
            }
        }
    }

    fn deliver_worker_error(
        &self,
        s: &mut js::Scope<'_, '_>,
        worker_id: u64,
        err: WorkerError,
    ) -> JsResult<()> {
        let listeners: Vec<_> = {
            let entries = self.workers.entries.borrow();
            let Some(entry) = entries.get(&worker_id) else {
                return Ok(());
            };
            entry
                .on_error
                .iter()
                .map(|l| js::Local::new(s, &l.callback))
                .collect()
        };
        if listeners.is_empty() {
            return Ok(());
        }
        let message = if let Some(stack) = err.stack
            && let Some(pkg) = &self.workers.package
        {
            let remapped = pkg.remap_diagnostic(js_runtime::Diagnostic {
                stack: Some(stack),
                ..js_runtime::Diagnostic::new(
                    js_runtime::DiagnosticKind::Exception,
                    "worker",
                    err.message.clone(),
                )
            });
            match remapped.stack {
                Some(s) => format!("{}\n{s}", remapped.message),
                None => remapped.message,
            }
        } else {
            err.message
        };
        let code = alloc_string(s, err.code)?;
        let message = alloc_string(s, &message)?;
        let receiver = js::undefined(s).into();
        for cb in listeners {
            if !self.workers.entries.borrow().contains_key(&worker_id) {
                break;
            }
            let obj = js::Object::new(s)?;
            set_prop(s, obj, "code", code.into())?;
            set_prop(s, obj, "message", message.into())?;
            cb.call(s, receiver, &[obj.into()])
                .ok_or(PendingException)?;
        }
        Ok(())
    }

    pub(crate) fn settle_worker_event<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        delivery: WorkerDelivery,
    ) -> JsResult<()> {
        if delivery.generation != self.generation || self.mode.get() != Mode::Mounted {
            return Ok(());
        }
        match delivery.event {
            WorkerEvent::Message(payload) => {
                let listeners: Vec<_> = {
                    let entries = self.workers.entries.borrow();
                    let Some(entry) = entries.get(&delivery.worker_id) else {
                        return Ok(());
                    };
                    entry
                        .on_message
                        .iter()
                        .map(|l| js::Local::new(s, &l.callback))
                        .collect()
                };
                if listeners.is_empty() {
                    return Ok(());
                }
                let receiver = js::undefined(s).into();
                match payload {
                    WorkerPayload::Json(raw) => {
                        for cb in listeners {
                            // Re-check live membership in case an earlier listener terminated this worker.
                            if !self
                                .workers
                                .entries
                                .borrow()
                                .contains_key(&delivery.worker_id)
                            {
                                break;
                            }
                            let parsed = parse_json_bytes(s, raw.as_bytes())?;
                            cb.call(s, receiver, &[parsed]).ok_or(PendingException)?;
                        }
                    }
                    WorkerPayload::Binary(bytes) => {
                        for cb in listeners {
                            if !self
                                .workers
                                .entries
                                .borrow()
                                .contains_key(&delivery.worker_id)
                            {
                                break;
                            }
                            let view = alloc_bytes(s, &bytes)?;
                            cb.call(s, receiver, &[view.into()])
                                .ok_or(PendingException)?;
                        }
                    }
                    WorkerPayload::ImagePixels {
                        width,
                        height,
                        premultiplied,
                        pixels,
                    } => {
                        let handle = match self.mint_worker_image_handle(
                            s,
                            delivery.worker_id,
                            width,
                            height,
                            premultiplied,
                            pixels,
                        )? {
                            Ok(handle) => handle,
                            Err(err) => {
                                self.deliver_worker_error(s, delivery.worker_id, err)?;
                                return Ok(());
                            }
                        };
                        for cb in listeners {
                            if !self
                                .workers
                                .entries
                                .borrow()
                                .contains_key(&delivery.worker_id)
                            {
                                break;
                            }
                            cb.call(s, receiver, &[handle.into()])
                                .ok_or(PendingException)?;
                        }
                    }
                }
            }
            WorkerEvent::Error(err) => {
                self.deliver_worker_error(s, delivery.worker_id, err)?;
            }
            WorkerEvent::Terminated => {
                self.worker_terminate(delivery.worker_id);
            }
        }
        Ok(())
    }
}
