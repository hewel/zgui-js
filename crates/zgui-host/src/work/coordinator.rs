//! Unified `Host request` promise-slot coordinator, `Image handle` lease ledger,
//! two-phase `Session` retirement, and fair `Bridge turn` phase scheduling.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rquickjs::{Ctx, Exception, Function, Object, Persistent, Promise, Value, function::Func};

use super::{
    Arguments, MAX_DIRECT_BYTES_PER_SESSION, MAX_DIRECT_IMAGES, Mode, Work, data_property,
    service_error,
};
use crate::session::ResourceCounts;

const MAX_SOCKET_IMAGES: usize = 64;
const MAX_SOCKET_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RAW_SOCKET_IMAGES: usize = 128;
const MAX_RAW_SOCKET_IMAGE_BYTES: usize = 256 * 1024 * 1024;

/// Session-scoped `Image handle` memory and handle-count pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImagePool {
    Package,
    Direct,
    SocketEncoded,
    SocketRaw,
}

#[derive(Clone, Copy, Debug, Default)]
struct PoolUsage {
    live_handles: usize,
    live_bytes: usize,
    reserved_handles: usize,
    reserved_bytes: usize,
}

impl PoolUsage {
    fn total_handles(self) -> usize {
        self.live_handles + self.reserved_handles
    }

    fn total_bytes(self) -> usize {
        self.live_bytes + self.reserved_bytes
    }
}

/// Centralized `live + reserved` accounting across all session `Image handle` pools.
#[derive(Default)]
pub(super) struct ImageLedger {
    direct: Cell<PoolUsage>,
    socket_encoded: Cell<PoolUsage>,
    socket_raw: Cell<PoolUsage>,
}

impl ImageLedger {
    fn pool_limits(pool: ImagePool) -> Option<(usize, usize)> {
        match pool {
            ImagePool::Package => None,
            ImagePool::Direct => Some((
                MAX_DIRECT_IMAGES as usize,
                MAX_DIRECT_BYTES_PER_SESSION as usize,
            )),
            ImagePool::SocketEncoded => Some((MAX_SOCKET_IMAGES, MAX_SOCKET_IMAGE_BYTES)),
            ImagePool::SocketRaw => Some((MAX_RAW_SOCKET_IMAGES, MAX_RAW_SOCKET_IMAGE_BYTES)),
        }
    }

    fn cell(&self, pool: ImagePool) -> Option<&Cell<PoolUsage>> {
        match pool {
            ImagePool::Package => None,
            ImagePool::Direct => Some(&self.direct),
            ImagePool::SocketEncoded => Some(&self.socket_encoded),
            ImagePool::SocketRaw => Some(&self.socket_raw),
        }
    }

    pub(super) fn can_admit(&self, pool: ImagePool, bytes: usize) -> bool {
        let Some((max_handles, max_bytes)) = Self::pool_limits(pool) else {
            return true;
        };
        let usage = self.cell(pool).expect("bounded pool has usage cell").get();
        usage.total_handles() < max_handles
            && bytes <= max_bytes.saturating_sub(usage.total_bytes())
    }

    pub(super) fn try_reserve(&self, pool: ImagePool, bytes: usize) -> bool {
        if !self.can_admit(pool, bytes) {
            return false;
        }
        if let Some(cell) = self.cell(pool) {
            let mut usage = cell.get();
            usage.reserved_handles += 1;
            usage.reserved_bytes += bytes;
            cell.set(usage);
        }
        true
    }

    pub(super) fn refund_reservation(&self, pool: ImagePool, bytes: usize) {
        if let Some(cell) = self.cell(pool) {
            let mut usage = cell.get();
            usage.reserved_handles = usage.reserved_handles.saturating_sub(1);
            usage.reserved_bytes = usage.reserved_bytes.saturating_sub(bytes);
            cell.set(usage);
        }
    }

    fn commit_reservation(&self, pool: ImagePool, reserved_bytes: usize, actual_bytes: usize) {
        if let Some(cell) = self.cell(pool) {
            let mut usage = cell.get();
            usage.reserved_handles = usage.reserved_handles.saturating_sub(1);
            usage.reserved_bytes = usage.reserved_bytes.saturating_sub(reserved_bytes);
            usage.live_handles += 1;
            usage.live_bytes += actual_bytes;
            cell.set(usage);
        }
    }

    pub(super) fn try_charge_live(&self, pool: ImagePool, bytes: usize) -> bool {
        if !self.can_admit(pool, bytes) {
            return false;
        }
        if let Some(cell) = self.cell(pool) {
            let mut usage = cell.get();
            usage.live_handles += 1;
            usage.live_bytes += bytes;
            cell.set(usage);
        }
        true
    }

    pub(super) fn release_live(&self, pool: ImagePool, bytes: usize) {
        if let Some(cell) = self.cell(pool) {
            let mut usage = cell.get();
            usage.live_handles = usage.live_handles.saturating_sub(1);
            usage.live_bytes = usage.live_bytes.saturating_sub(bytes);
            cell.set(usage);
        }
    }

    pub(super) fn clear(&self) {
        self.direct.set(PoolUsage::default());
        self.socket_encoded.set(PoolUsage::default());
        self.socket_raw.set(PoolUsage::default());
    }

    #[cfg(test)]
    pub(super) fn direct_total_bytes(&self) -> usize {
        self.direct.get().total_bytes()
    }
}

/// Linear guard passed to request settlement; refunds any unconsumed reservation on drop.
pub(super) struct ImageCommit<'a> {
    ledger: &'a ImageLedger,
    reservation: Option<(ImagePool, usize)>,
}

impl<'a> ImageCommit<'a> {
    fn new(ledger: &'a ImageLedger, reservation: Option<(ImagePool, usize)>) -> Self {
        Self {
            ledger,
            reservation,
        }
    }

    fn commit(&mut self, actual_bytes: usize) -> Option<(ImagePool, usize)> {
        let (pool, reserved_bytes) = self.reservation.take()?;
        self.ledger
            .commit_reservation(pool, reserved_bytes, actual_bytes);
        Some((pool, actual_bytes))
    }
}

impl Drop for ImageCommit<'_> {
    fn drop(&mut self) {
        if let Some((pool, bytes)) = self.reservation.take() {
            self.ledger.refund_reservation(pool, bytes);
        }
    }
}

/// Opaque handle into `Work`'s central QuickJS promise-root table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PromiseSlot(u64);

/// Preview clock-barrier behavior of an admitted asynchronous operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClockTag {
    /// Background thread or worker-pool operation that preview must wait on in wall time.
    WallClock,
    /// Virtual-clock fixture delivery, frame pass, platform serial, or lockstep quantum.
    Virtual,
}

/// Resource-count ownership of a tracked promise slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlotAccounting {
    /// Counts toward `ResourceCounts.requests` while pending.
    HostRequest,
    /// Child promise of a dedicated `ResourceCounts` field (`http_requests`, `sqlite_transactions`).
    CoveredByResource,
}

/// Parent grouping used to cancel child requests when a parent handle closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum SlotGroup {
    SqliteDb(u64),
}

/// Origin of a slot cancellation callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CancelOrigin {
    Explicit,
    Stop,
}

pub(super) struct SlotSpec {
    pub accounting: SlotAccounting,
    pub clock: ClockTag,
    pub serial_preview_job: bool,
    pub group: Option<SlotGroup>,
    pub image_reservation: Option<(ImagePool, usize)>,
    pub pause_probe: Option<Box<dyn Fn() -> bool>>,
    pub on_cancel: Option<Box<dyn FnOnce(CancelOrigin)>>,
}

impl SlotSpec {
    pub(super) fn host_request(clock: ClockTag) -> Self {
        Self {
            accounting: SlotAccounting::HostRequest,
            clock,
            serial_preview_job: false,
            group: None,
            image_reservation: None,
            pause_probe: None,
            on_cancel: None,
        }
    }

    pub(super) fn covered(clock: ClockTag) -> Self {
        Self {
            accounting: SlotAccounting::CoveredByResource,
            clock,
            serial_preview_job: false,
            group: None,
            image_reservation: None,
            pause_probe: None,
            on_cancel: None,
        }
    }

    pub(super) fn with_group(mut self, group: SlotGroup) -> Self {
        self.group = Some(group);
        self
    }

    pub(super) fn with_serial_preview_job(mut self, enabled: bool) -> Self {
        self.serial_preview_job = enabled;
        self
    }

    pub(super) fn with_image_reservation(mut self, pool: ImagePool, bytes: usize) -> Self {
        self.image_reservation = Some((pool, bytes));
        self
    }

    pub(super) fn with_pause_probe(mut self, probe: impl Fn() -> bool + 'static) -> Self {
        self.pause_probe = Some(Box::new(probe));
        self
    }

    pub(super) fn with_on_cancel(mut self, hook: impl FnOnce(CancelOrigin) + 'static) -> Self {
        self.on_cancel = Some(Box::new(hook));
        self
    }
}

pub(super) enum Settled<'js> {
    Resolve(Value<'js>),
    Reject { code: &'static str, message: String },
}

pub(super) struct SlotEntry {
    resolve: Option<Persistent<Function<'static>>>,
    reject: Persistent<Function<'static>>,
    cancelled: Arc<AtomicBool>,
    accounting: SlotAccounting,
    clock: ClockTag,
    serial_preview_job: bool,
    group: Option<SlotGroup>,
    image_reservation: Option<(ImagePool, usize)>,
    pause_probe: Option<Box<dyn Fn() -> bool>>,
    on_cancel: Option<Box<dyn FnOnce(CancelOrigin)>>,
}

/// Central QuickJS promise-root table shared by all `work/*` modules.
pub(super) struct PromiseSlots {
    entries: RefCell<HashMap<PromiseSlot, SlotEntry>>,
    next_id: Cell<u64>,
    counted_len: Cell<usize>,
}

impl Default for PromiseSlots {
    fn default() -> Self {
        Self {
            entries: RefCell::new(HashMap::new()),
            next_id: Cell::new(1),
            counted_len: Cell::new(0),
        }
    }
}

impl PromiseSlots {
    fn next_slot(&self, ctx: &Ctx<'_>) -> rquickjs::Result<PromiseSlot> {
        let id = self.next_id.get();
        let next = id
            .checked_add(1)
            .ok_or_else(|| Exception::throw_range(ctx, "promise slot identifiers exhausted"))?;
        self.next_id.set(next);
        Ok(PromiseSlot(id))
    }

    pub(super) fn alloc<'js>(
        &self,
        ctx: &Ctx<'js>,
        spec: SlotSpec,
    ) -> rquickjs::Result<(PromiseSlot, Promise<'js>, Arc<AtomicBool>)> {
        let slot = self.next_slot(ctx)?;
        let (promise, resolve, reject) = ctx.promise()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        if spec.accounting == SlotAccounting::HostRequest {
            self.counted_len.set(self.counted_len.get() + 1);
        }
        self.entries.borrow_mut().insert(
            slot,
            SlotEntry {
                resolve: Some(Persistent::save(ctx, resolve)),
                reject: Persistent::save(ctx, reject),
                cancelled: Arc::clone(&cancelled),
                accounting: spec.accounting,
                clock: spec.clock,
                serial_preview_job: spec.serial_preview_job,
                group: spec.group,
                image_reservation: spec.image_reservation,
                pause_probe: spec.pause_probe,
                on_cancel: spec.on_cancel,
            },
        );
        Ok((slot, promise, cancelled))
    }

    pub(super) fn alloc_reject_only<'js>(
        &self,
        ctx: &Ctx<'js>,
        spec: SlotSpec,
    ) -> rquickjs::Result<(PromiseSlot, Promise<'js>)> {
        let slot = self.next_slot(ctx)?;
        let (promise, _resolve, reject) = ctx.promise()?;
        if spec.accounting == SlotAccounting::HostRequest {
            self.counted_len.set(self.counted_len.get() + 1);
        }
        self.entries.borrow_mut().insert(
            slot,
            SlotEntry {
                resolve: None,
                reject: Persistent::save(ctx, reject),
                cancelled: Arc::new(AtomicBool::new(false)),
                accounting: spec.accounting,
                clock: spec.clock,
                serial_preview_job: spec.serial_preview_job,
                group: spec.group,
                image_reservation: spec.image_reservation,
                pause_probe: spec.pause_probe,
                on_cancel: spec.on_cancel,
            },
        );
        Ok((slot, promise))
    }

    pub(super) fn contains(&self, slot: PromiseSlot) -> bool {
        self.entries.borrow().contains_key(&slot)
    }

    #[cfg(test)]
    pub(super) fn cancelled_flag(&self, slot: PromiseSlot) -> Option<Arc<AtomicBool>> {
        self.entries
            .borrow()
            .get(&slot)
            .map(|entry| Arc::clone(&entry.cancelled))
    }

    pub(super) fn counted_requests(&self) -> usize {
        self.counted_len.get()
    }

    pub(super) fn paused_count(&self) -> usize {
        self.entries
            .borrow()
            .values()
            .filter(|entry| entry.pause_probe.as_ref().is_some_and(|probe| probe()))
            .count()
    }

    pub(super) fn has_inflight_wall_clock(&self, serial_preview_worker: bool) -> bool {
        let entries = self.entries.borrow();
        let preview_job_paused = serial_preview_worker
            && entries
                .values()
                .any(|entry| entry.pause_probe.as_ref().is_some_and(|probe| probe()));
        entries.values().any(|entry| {
            let paused = entry.pause_probe.as_ref().is_some_and(|probe| probe());
            entry.clock == ClockTag::WallClock
                && !paused
                && !(preview_job_paused && entry.serial_preview_job)
        })
    }

    pub(super) fn take(&self, slot: PromiseSlot) -> Option<SlotEntry> {
        let removed = self.entries.borrow_mut().remove(&slot)?;
        if removed.accounting == SlotAccounting::HostRequest {
            self.counted_len
                .set(self.counted_len.get().saturating_sub(1));
        }
        Some(removed)
    }

    pub(super) fn take_group(&self, group: SlotGroup) -> Vec<SlotEntry> {
        let mut entries = self.entries.borrow_mut();
        let keys: Vec<PromiseSlot> = entries
            .iter()
            .filter_map(|(&slot, entry)| (entry.group == Some(group)).then_some(slot))
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(entry) = entries.remove(&key) {
                if entry.accounting == SlotAccounting::HostRequest {
                    self.counted_len
                        .set(self.counted_len.get().saturating_sub(1));
                }
                removed.push(entry);
            }
        }
        removed
    }

    pub(super) fn drop_silently(&self, slot: PromiseSlot, images: &ImageLedger) {
        let Some(mut entry) = self.take(slot) else {
            return;
        };
        entry.cancelled.store(true, Ordering::Release);
        if let Some((pool, bytes)) = entry.image_reservation.take() {
            images.refund_reservation(pool, bytes);
        }
        if let Some(hook) = entry.on_cancel.take() {
            hook(CancelOrigin::Stop);
        }
    }

    pub(super) fn begin_stop(&self, images: &ImageLedger) {
        let drained: Vec<SlotEntry> = std::mem::take(&mut *self.entries.borrow_mut())
            .into_values()
            .collect();
        self.counted_len.set(0);
        for mut entry in drained {
            entry.cancelled.store(true, Ordering::Release);
            if let Some((pool, bytes)) = entry.image_reservation.take() {
                images.refund_reservation(pool, bytes);
            }
            if let Some(hook) = entry.on_cancel.take() {
                hook(CancelOrigin::Stop);
            }
        }
    }
}

/// Checkpoint phase buckets coordinated between `Session::checkpoint_work` and `Work`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkPhase {
    FastCompletions,
    ScheduledCalls,
    HostIo,
    Network,
}

/// Two-phase `Session` retirement stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopStage {
    /// Runs before Solid `onCleanup` and `RejectionPolicy::Strict` draining.
    Begin,
    /// Runs after Solid `onCleanup` to snapshot leaked resources and force-close stragglers.
    Finish,
}

impl Work {
    /// Admit a one-shot `Host request` and construct its `{ promise, cancel }` JS object.
    pub(super) fn admit_slot_request<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        spec: SlotSpec,
        cancel_message: &'static str,
    ) -> rquickjs::Result<(PromiseSlot, Arc<AtomicBool>, Object<'js>)> {
        let (slot, promise, cancelled) = self.slots.alloc(ctx, spec)?;
        let object = Object::new(ctx.clone())?;
        object.prop("promise", data_property(promise))?;
        let weak = Rc::downgrade(self);
        object.prop(
            "cancel",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                if let Some(work) = weak.upgrade() {
                    work.cancel_slot(&ctx, slot, cancel_message)?;
                }
                Ok::<(), rquickjs::Error>(())
            })),
        )?;
        Ok((slot, cancelled, object))
    }

    /// Cancel a tracked slot with `code = "Cancelled"` if mounted; silent no-op during/after stop.
    pub(super) fn cancel_slot<'js>(
        &self,
        ctx: &Ctx<'js>,
        slot: PromiseSlot,
        message: &str,
    ) -> rquickjs::Result<()> {
        let Some(mut entry) = self.slots.take(slot) else {
            return Ok(());
        };
        entry.cancelled.store(true, Ordering::Release);
        if let Some((pool, bytes)) = entry.image_reservation.take() {
            self.images.refund_reservation(pool, bytes);
        }
        if let Some(hook) = entry.on_cancel.take() {
            hook(CancelOrigin::Explicit);
        }
        if matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            let error = service_error(ctx, "Cancelled", message)?;
            entry.reject.restore(ctx)?.call::<_, ()>((error,))?;
        }
        Ok(())
    }

    /// Cancel all pending slots in `group` with `code = "Cancelled"` when mounted.
    pub(super) fn cancel_slot_group<'js>(
        &self,
        ctx: &Ctx<'js>,
        group: SlotGroup,
        message: &str,
    ) -> rquickjs::Result<()> {
        let removed = self.slots.take_group(group);
        if removed.is_empty() {
            return Ok(());
        }
        let mounted = matches!(self.mode.get(), Mode::Mounting | Mode::Mounted);
        let error = if mounted {
            Some(service_error(ctx, "Cancelled", message)?)
        } else {
            None
        };
        for mut entry in removed {
            entry.cancelled.store(true, Ordering::Release);
            if let Some((pool, bytes)) = entry.image_reservation.take() {
                self.images.refund_reservation(pool, bytes);
            }
            if let Some(hook) = entry.on_cancel.take() {
                hook(if mounted {
                    CancelOrigin::Explicit
                } else {
                    CancelOrigin::Stop
                });
            }
            if let Some(err) = &error {
                let _ = entry.reject.restore(ctx)?.call::<_, ()>((err.clone(),));
            }
        }
        Ok(())
    }

    pub(super) fn resolve_slot_value<'js>(
        &self,
        ctx: &Ctx<'js>,
        slot: PromiseSlot,
        value: Value<'js>,
    ) -> rquickjs::Result<bool> {
        self.resolve_slot_with(ctx, slot, |_| Ok(value))
    }

    pub(super) fn resolve_slot_with<'js>(
        &self,
        ctx: &Ctx<'js>,
        slot: PromiseSlot,
        build: impl FnOnce(&Ctx<'js>) -> rquickjs::Result<Value<'js>>,
    ) -> rquickjs::Result<bool> {
        if !matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            self.slots.drop_silently(slot, &self.images);
            return Ok(false);
        }
        let Some(mut entry) = self.slots.take(slot) else {
            return Ok(false);
        };
        if let Some((pool, bytes)) = entry.image_reservation.take() {
            self.images.refund_reservation(pool, bytes);
        }
        if entry.cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let value = build(ctx)?;
        if let Some(resolve) = entry.resolve {
            resolve.restore(ctx)?.call::<_, ()>((value,))?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn reject_slot_error<'js>(
        &self,
        ctx: &Ctx<'js>,
        slot: PromiseSlot,
        code: &str,
        message: &str,
    ) -> rquickjs::Result<bool> {
        if !matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            self.slots.drop_silently(slot, &self.images);
            return Ok(false);
        }
        let Some(mut entry) = self.slots.take(slot) else {
            return Ok(false);
        };
        if let Some((pool, bytes)) = entry.image_reservation.take() {
            self.images.refund_reservation(pool, bytes);
        }
        if entry.cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let error = service_error(ctx, code, message)?;
        entry.reject.restore(ctx)?.call::<_, ()>((error,))?;
        Ok(true)
    }

    /// Settle a slot with automatic `ImageCommit` refund on error, `None`, or cancellation.
    pub(super) fn settle_slot_with<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        slot: PromiseSlot,
        settle: impl FnOnce(
            &Rc<Self>,
            &Ctx<'js>,
            &mut ImageCommit<'_>,
        ) -> rquickjs::Result<Settled<'js>>,
    ) -> rquickjs::Result<bool> {
        if !matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            self.slots.drop_silently(slot, &self.images);
            return Ok(false);
        }
        let Some(mut entry) = self.slots.take(slot) else {
            return Ok(false);
        };
        if entry.cancelled.load(Ordering::Acquire) {
            if let Some((pool, bytes)) = entry.image_reservation.take() {
                self.images.refund_reservation(pool, bytes);
            }
            return Ok(false);
        }
        let outcome = {
            let mut commit = ImageCommit::new(&self.images, entry.image_reservation.take());
            settle(self, ctx, &mut commit)
        };
        match outcome {
            Ok(Settled::Resolve(value)) => {
                if let Some(resolve) = entry.resolve {
                    resolve.restore(ctx)?.call::<_, ()>((value,))?;
                }
                Ok(true)
            }
            Ok(Settled::Reject { code, message }) => {
                let error = service_error(ctx, code, &message)?;
                entry.reject.restore(ctx)?.call::<_, ()>((error,))?;
                Ok(true)
            }
            Err(error) if error.is_exception() => {
                let caught = ctx.catch();
                if js_runtime::is_oom_exception(&caught) {
                    return Err(ctx.throw(caught));
                }
                entry.reject.restore(ctx)?.call::<_, ()>((caught,))?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Mint an encoded `Image handle` charged to `pool` (`{ src, release }`).
    pub(super) fn lease_encoded_image<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        pool: ImagePool,
        bytes: Arc<[u8]>,
    ) -> rquickjs::Result<Object<'js>> {
        let len = bytes.len();
        if !self.images.try_charge_live(pool, len) {
            return Err(Exception::throw_range(
                ctx,
                "session direct image budget exceeded",
            ));
        }
        match self.mint_image_object(ctx, pool, len, || self.register_image_bytes(bytes)) {
            Ok(object) => Ok(object),
            Err(error) => {
                self.images.release_live(pool, len);
                Err(error)
            }
        }
    }

    /// Mint an encoded `Image handle` by committing an upfront `ImageCommit` reservation,
    /// falling back to `ImagePool::Direct` if the caller held no upfront reservation.
    pub(super) fn lease_committed_image<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        commit: &mut ImageCommit<'_>,
        bytes: Arc<[u8]>,
    ) -> rquickjs::Result<Object<'js>> {
        let len = bytes.len();
        let Some((pool, committed_len)) = commit.commit(len) else {
            return self.lease_encoded_image(ctx, ImagePool::Direct, bytes);
        };
        match self.mint_image_object(ctx, pool, committed_len, || {
            self.register_image_bytes(bytes)
        }) {
            Ok(object) => Ok(object),
            Err(error) => {
                self.images.release_live(pool, committed_len);
                Err(error)
            }
        }
    }

    /// Mint a raw RGBA8 `Image handle` charged to `pool`.
    pub(super) fn lease_raw_rgba_image<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        pool: ImagePool,
        width: u32,
        height: u32,
        pixels: Arc<[u8]>,
        premultiplied: bool,
    ) -> rquickjs::Result<Object<'js>> {
        let len = pixels.len();
        if !self.images.try_charge_live(pool, len) {
            return Err(Exception::throw_range(
                ctx,
                "session direct image budget exceeded",
            ));
        }
        match self.mint_image_object(ctx, pool, len, || {
            self.image_blobs
                .register_raw_rgba(width, height, pixels, premultiplied)
        }) {
            Ok(object) => Ok(object),
            Err(error) => {
                self.images.release_live(pool, len);
                Err(error)
            }
        }
    }

    fn mint_image_object<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        pool: ImagePool,
        charged_bytes: usize,
        register: impl FnOnce() -> std::io::Result<String>,
    ) -> rquickjs::Result<Object<'js>> {
        let object = Object::new(ctx.clone())?;
        let src = register().map_err(|error| Exception::throw_range(ctx, &error.to_string()))?;
        let initialized = (|| {
            object.prop("src", data_property(src.as_str()))?;
            let id = src.clone();
            let weak = Rc::downgrade(self);
            object.prop(
                "release",
                data_property(Func::from(move || {
                    if let Some(owner) = weak.upgrade()
                        && owner.mode.get() != Mode::Disposed
                        && owner.image_blobs.release(&id)
                    {
                        owner.images.release_live(pool, charged_bytes);
                        if owner.mode.get() == Mode::Mounted {
                            (owner.wake)();
                        }
                    }
                })),
            )
        })();
        if let Err(error) = initialized {
            self.image_blobs.release(&src);
            return Err(error);
        }
        Ok(object)
    }

    /// Check whether `phase` has at least one ready item without entering a QuickJS `Bridge turn`.
    pub(crate) fn has_phase_work(&self, phase: WorkPhase) -> bool {
        if self.mode.get() != Mode::Mounted {
            return false;
        }
        match phase {
            WorkPhase::FastCompletions => {
                self.provider.has_completions()
                    || self.clipboard.has_completions()
                    || self.fonts.has_completions()
                    || self.node_capture.has_completions()
            }
            WorkPhase::ScheduledCalls => !self.ready.borrow().is_empty(),
            WorkPhase::HostIo => {
                self.has_external()
                    || self.sqlite.has_events()
                    || self.files.has_events()
                    || self.system_files.has_events()
            }
            WorkPhase::Network => self.network.has_events(self.generation),
        }
    }

    /// Drain at most one item from `phase`, rotating sources fairly so bursts cannot starve peers.
    pub(crate) fn step_phase<'js>(
        self: &Rc<Self>,
        phase: WorkPhase,
        ctx: &Ctx<'js>,
    ) -> rquickjs::Result<bool> {
        if self.mode.get() != Mode::Mounted {
            return Ok(false);
        }
        match phase {
            WorkPhase::FastCompletions => {
                let start = self.fast_cursor.get();
                for offset in 0..4u8 {
                    let source = (start + offset) % 4;
                    let progressed = match source {
                        0 => {
                            if let Some(completion) = self.provider.next_completion() {
                                self.settle(ctx, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        1 => {
                            if let Some(completion) = self.clipboard.next_completion() {
                                self.settle_clipboard(ctx, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        2 => {
                            if let Some(completion) = self.fonts.next_completion() {
                                self.settle_font_completion(ctx, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        _ => {
                            if let Some(completion) = self.node_capture.next_completion() {
                                self.settle_node_capture(ctx, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if progressed {
                        self.fast_cursor.set((source + 1) % 4);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            WorkPhase::ScheduledCalls => {
                let Some(call) = self.next_call() else {
                    return Ok(false);
                };
                let callback = call.callback.restore(ctx)?;
                match call.arguments {
                    Arguments::Timer => callback.call::<_, ()>(())?,
                    Arguments::Frame(timestamp) => callback.call::<_, ()>((timestamp,))?,
                }
                Ok(true)
            }
            WorkPhase::HostIo => {
                let start = self.io_cursor.get();
                for offset in 0..4u8 {
                    let source = (start + offset) % 4;
                    let progressed = match source {
                        0 => {
                            if let Some(event) = self.next_external() {
                                self.settle_external(ctx, event)?;
                                true
                            } else {
                                false
                            }
                        }
                        1 => {
                            if let Some((db_id, event)) = self.sqlite.take_event() {
                                self.settle_sqlite(ctx, db_id, event)?;
                                true
                            } else {
                                false
                            }
                        }
                        2 => {
                            if let Some(event) = self.next_file_event() {
                                self.settle_file_event(ctx, event)?;
                                true
                            } else {
                                false
                            }
                        }
                        _ => {
                            if let Some(event) = self.next_system_file_event() {
                                self.settle_system_file_event(ctx, event)?;
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if progressed {
                        self.io_cursor.set((source + 1) % 4);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            WorkPhase::Network => {
                let Some(event) = self.next_network_event() else {
                    return Ok(false);
                };
                self.settle_network_event(ctx, event)?;
                Ok(true)
            }
        }
    }

    /// Execute two-phase `Session` retirement (`Begin` before `onCleanup`, `Finish` after).
    pub(crate) fn stop(&self, stage: StopStage) -> Option<ResourceCounts> {
        match stage {
            StopStage::Begin => {
                if matches!(self.mode.get(), Mode::Stopping | Mode::Disposed) {
                    return None;
                }
                self.mode.set(Mode::Stopping);
                self.slots.begin_stop(&self.images);
                self.asset_slots.borrow_mut().clear();
                self.clipboard.clear();
                self.fonts.clear();
                self.node_capture.clear();
                self.files.stop_pending();
                self.system_files.stop();
                self.sqlite.stop_pending();
                self.workers.stop_all();
                self.provider.stop();
                None
            }
            StopStage::Finish => {
                if self.mode.get() == Mode::Disposed {
                    return Some(ResourceCounts::default());
                }
                let _ = self.stop(StopStage::Begin);
                self.system_files.wait_for_shutdown();
                let leaked = self.service_resources();
                for registration in self
                    .registrations
                    .borrow_mut()
                    .drain()
                    .map(|(_, registration)| registration)
                {
                    self.cancel_native(registration.native);
                }
                self.ready.borrow_mut().clear();
                self.frame_hosts.borrow_mut().clear();
                self.clipboard.clear();
                self.fonts.clear();
                self.node_capture.clear();
                self.files.clear();
                self.system_files.clear();
                self.invocations.clear();
                self.network.clear(self.generation);
                self.sqlite.clear();
                self.workers.clear();
                self.frame_streams.clear();
                self.external.clear(self.generation);
                self.error_stack_getter.borrow_mut().take();
                self.mode.set(Mode::Disposed);
                Some(leaked)
            }
        }
    }
}
