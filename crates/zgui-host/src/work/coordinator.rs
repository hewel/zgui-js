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

use js_runtime::{
    JsResult, PendingException, v8,
    v8_helpers::{alloc_string, new_resolver, reject, resolve, throw_range_error},
};

use super::{
    Arguments, MAX_DIRECT_BYTES_PER_SESSION, MAX_DIRECT_IMAGES, Mode, OwnPropKind, Work,
    error_data_string, inspect_own_prop, install_fn, service_error, set_prop,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImagePoolLedgerSnapshot {
    pub direct_live_bytes: u64,
    pub direct_reserved_bytes: u64,
    pub socket_encoded_live_bytes: u64,
    pub socket_encoded_reserved_bytes: u64,
    pub socket_raw_live_bytes: u64,
    pub socket_raw_reserved_bytes: u64,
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

    pub(super) fn snapshot(&self) -> ImagePoolLedgerSnapshot {
        let direct = self.direct.get();
        let socket_encoded = self.socket_encoded.get();
        let socket_raw = self.socket_raw.get();
        ImagePoolLedgerSnapshot {
            direct_live_bytes: direct.live_bytes as u64,
            direct_reserved_bytes: direct.reserved_bytes as u64,
            socket_encoded_live_bytes: socket_encoded.live_bytes as u64,
            socket_encoded_reserved_bytes: socket_encoded.reserved_bytes as u64,
            socket_raw_live_bytes: socket_raw.live_bytes as u64,
            socket_raw_reserved_bytes: socket_raw.reserved_bytes as u64,
        }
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

/// Opaque handle into `Work`'s central promise-root table.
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

pub(super) enum Settled<'s> {
    Resolve(v8::Local<'s, v8::Value>),
    Reject { code: &'static str, message: String },
}

pub(super) struct SlotEntry {
    resolver: v8::Global<v8::PromiseResolver>,
    reject_only: bool,
    cancelled: Arc<AtomicBool>,
    accounting: SlotAccounting,
    clock: ClockTag,
    serial_preview_job: bool,
    group: Option<SlotGroup>,
    image_reservation: Option<(ImagePool, usize)>,
    pause_probe: Option<Box<dyn Fn() -> bool>>,
    on_cancel: Option<Box<dyn FnOnce(CancelOrigin)>>,
}

/// Central promise-root table shared by all `work/*` modules.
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
    fn next_slot(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<PromiseSlot> {
        let id = self.next_id.get();
        let next = id
            .checked_add(1)
            .ok_or_else(|| throw_range_error(s, "promise slot identifiers exhausted"))?;
        self.next_id.set(next);
        Ok(PromiseSlot(id))
    }

    pub(super) fn alloc<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        spec: SlotSpec,
    ) -> JsResult<(PromiseSlot, v8::Local<'s, v8::Promise>, Arc<AtomicBool>)> {
        self.alloc_entry(s, spec, false)
    }

    pub(super) fn alloc_reject_only<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        spec: SlotSpec,
    ) -> JsResult<(PromiseSlot, v8::Local<'s, v8::Promise>)> {
        let (slot, promise, _) = self.alloc_entry(s, spec, true)?;
        Ok((slot, promise))
    }

    fn alloc_entry<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        spec: SlotSpec,
        reject_only: bool,
    ) -> JsResult<(PromiseSlot, v8::Local<'s, v8::Promise>, Arc<AtomicBool>)> {
        let slot = self.next_slot(s)?;
        let resolver = new_resolver(s)?;
        let promise = resolver.get_promise(s);
        let cancelled = Arc::new(AtomicBool::new(false));
        if spec.accounting == SlotAccounting::HostRequest {
            self.counted_len.set(self.counted_len.get() + 1);
        }
        self.entries.borrow_mut().insert(
            slot,
            SlotEntry {
                resolver: v8::Global::new(s, resolver),
                reject_only,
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
        let drained = std::mem::take(&mut *self.entries.borrow_mut());
        self.counted_len.set(0);
        for mut entry in drained.into_values() {
            entry.cancelled.store(true, Ordering::Release);
            if let Some((pool, bytes)) = entry.image_reservation.take() {
                images.refund_reservation(pool, bytes);
            }
            if let Some(hook) = entry.on_cancel.take() {
                hook(CancelOrigin::Stop);
            }
        }
    }

    pub(super) fn clear_v8_handles(&self) {
        let entries = std::mem::take(&mut *self.entries.borrow_mut());
        self.counted_len.set(0);
        for entry in entries.into_values() {
            entry.cancelled.store(true, Ordering::Release);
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

/// Recognize the runtime's quota error without invoking guest property accessors.
pub(super) fn is_array_buffer_quota_error(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> bool {
    if value.is_proxy() || !value.is_native_error() || s.is_execution_terminating() {
        return false;
    }
    let Ok(error) = v8::Local::<v8::Object>::try_from(value) else {
        return false;
    };
    let error = v8::Local::new(s, error);
    let Some(key) = v8::String::new(s, "message") else {
        return false;
    };
    let Ok(OwnPropKind::DataString(message)) = inspect_own_prop(s, error, key, None) else {
        return false;
    };
    if !v8::String::new(s, "Array buffer allocation failed")
        .is_some_and(|expected| message.string_equals(expected))
    {
        return false;
    }
    // V8's native RangeError has an own message but inherits its name.
    error_data_string(s, error, "name")
        .ok()
        .flatten()
        .is_some_and(|name| {
            v8::String::new(s, "RangeError").is_some_and(|expected| name.string_equals(expected))
        })
}

impl Work {
    /// Admit a one-shot `Host request` and construct its `{ promise, cancel }` JS object.
    pub(super) fn admit_slot_request<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        spec: SlotSpec,
        cancel_message: &'static str,
    ) -> JsResult<(PromiseSlot, Arc<AtomicBool>, v8::Local<'s, v8::Object>)> {
        let reservation = spec.image_reservation;
        let (slot, promise, cancelled) = match self.slots.alloc(s, spec) {
            Ok(allocated) => allocated,
            Err(err) => {
                if let Some((pool, bytes)) = reservation {
                    self.images.refund_reservation(pool, bytes);
                }
                return Err(err);
            }
        };
        let object = v8::Object::new(s);
        let weak = Rc::downgrade(self);
        let initialized = (|| {
            set_prop(s, object, "promise", promise.into())?;
            install_fn(s, object, "cancel", move |s, _| {
                if let Some(work) = weak.upgrade() {
                    work.cancel_slot(s, slot, cancel_message)?;
                }
                Ok(v8::undefined(s).into())
            })
        })();
        if let Err(error) = initialized {
            self.slots.drop_silently(slot, &self.images);
            return Err(error);
        }
        Ok((slot, cancelled, object))
    }

    /// Cancel a tracked slot with `code = "Cancelled"` if mounted; silent no-op during/after stop.
    pub(super) fn cancel_slot<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        message: &str,
    ) -> JsResult<()> {
        let Some(mut entry) = self.slots.take(slot) else {
            return Ok(());
        };
        self.cancel_slot_entry(&mut entry, CancelOrigin::Explicit);
        if matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            let error = service_error(s, "Cancelled", message)?;
            let resolver = v8::Local::new(s, &entry.resolver);
            reject(s, resolver, error.into())?;
        }
        Ok(())
    }

    /// Cancel all pending slots in `group` with `code = "Cancelled"` when mounted.
    pub(super) fn cancel_slot_group<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        group: SlotGroup,
        message: &str,
    ) -> JsResult<()> {
        let mut removed = self.slots.take_group(group);
        if removed.is_empty() {
            return Ok(());
        }
        let mounted = matches!(self.mode.get(), Mode::Mounting | Mode::Mounted);
        let origin = if mounted {
            CancelOrigin::Explicit
        } else {
            CancelOrigin::Stop
        };
        for entry in &mut removed {
            self.cancel_slot_entry(entry, origin);
        }
        if mounted {
            let error = service_error(s, "Cancelled", message)?;
            for entry in removed {
                let resolver = v8::Local::new(s, &entry.resolver);
                reject(s, resolver, error.into())?;
            }
        }
        Ok(())
    }

    fn cancel_slot_entry(&self, entry: &mut SlotEntry, origin: CancelOrigin) {
        entry.cancelled.store(true, Ordering::Release);
        if let Some((pool, bytes)) = entry.image_reservation.take() {
            self.images.refund_reservation(pool, bytes);
        }
        if let Some(hook) = entry.on_cancel.take() {
            hook(origin);
        }
    }

    pub(super) fn resolve_slot_value<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        value: v8::Local<'s, v8::Value>,
    ) -> JsResult<bool> {
        self.resolve_slot_with(s, slot, |_| Ok(value))
    }

    pub(super) fn resolve_slot_with<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        build: impl FnOnce(&mut v8::PinScope<'s, '_>) -> JsResult<v8::Local<'s, v8::Value>>,
    ) -> JsResult<bool> {
        let Some(entry) = self.take_settling_slot(slot) else {
            return Ok(false);
        };
        if let Some((pool, bytes)) = entry.image_reservation {
            self.images.refund_reservation(pool, bytes);
        }
        if entry.reject_only {
            return Ok(false);
        }
        let outcome = {
            v8::tc_scope!(let tc, s);
            tc.set_capture_message(false);
            let result = build(tc);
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
        let resolver = v8::Local::new(s, &entry.resolver);
        match outcome {
            Ok(value) => resolve(s, resolver, value)?,
            Err(caught) => reject(s, resolver, caught)?,
        }
        Ok(true)
    }

    pub(super) fn reject_slot_error<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        code: &str,
        message: &str,
    ) -> JsResult<bool> {
        let Some(entry) = self.take_settling_slot(slot) else {
            return Ok(false);
        };
        if let Some((pool, bytes)) = entry.image_reservation {
            self.images.refund_reservation(pool, bytes);
        }
        let error = service_error(s, code, message)?;
        let resolver = v8::Local::new(s, &entry.resolver);
        reject(s, resolver, error.into())?;
        Ok(true)
    }

    fn take_settling_slot(&self, slot: PromiseSlot) -> Option<SlotEntry> {
        if !matches!(self.mode.get(), Mode::Mounting | Mode::Mounted) {
            self.slots.drop_silently(slot, &self.images);
            return None;
        }
        let entry = self.slots.take(slot)?;
        if entry.cancelled.load(Ordering::Acquire) {
            if let Some((pool, bytes)) = entry.image_reservation {
                self.images.refund_reservation(pool, bytes);
            }
            return None;
        }
        Some(entry)
    }

    /// Settle a slot with automatic `ImageCommit` refund on error, `None`, or cancellation.
    pub(super) fn settle_slot_with<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        settle: impl FnOnce(
            &Rc<Self>,
            &mut v8::PinScope<'s, '_>,
            &mut ImageCommit<'_>,
        ) -> JsResult<Settled<'s>>,
    ) -> JsResult<bool> {
        let Some(entry) = self.take_settling_slot(slot) else {
            return Ok(false);
        };
        let outcome = {
            v8::tc_scope!(let tc, s);
            tc.set_capture_message(false);
            let mut commit = ImageCommit::new(&self.images, entry.image_reservation);
            let result = settle(self, tc, &mut commit);
            if tc.has_terminated() {
                tc.rethrow();
                return Err(PendingException);
            }
            match result {
                Ok(outcome) => Ok(outcome),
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
        let resolver = v8::Local::new(s, &entry.resolver);
        match outcome {
            Ok(Settled::Resolve(_)) if entry.reject_only => return Ok(false),
            Ok(Settled::Resolve(value)) => resolve(s, resolver, value)?,
            Ok(Settled::Reject { code, message }) => {
                let error = service_error(s, code, &message)?;
                reject(s, resolver, error.into())?;
            }
            Err(caught) => reject(s, resolver, caught)?,
        }
        Ok(true)
    }

    /// Mint an encoded `Image handle` charged to `pool` (`{ src, release }`).
    pub(super) fn lease_encoded_image<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        pool: ImagePool,
        bytes: Arc<[u8]>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let len = bytes.len();
        if !self.images.try_charge_live(pool, len) {
            return Err(throw_range_error(s, "session direct image budget exceeded"));
        }
        match self.mint_image_object(s, pool, len, || self.register_image_bytes(bytes)) {
            Ok(object) => Ok(object),
            Err(error) => {
                self.images.release_live(pool, len);
                Err(error)
            }
        }
    }

    /// Mint an encoded `Image handle` by committing an upfront `ImageCommit` reservation,
    /// falling back to `ImagePool::Direct` if the caller held no upfront reservation.
    pub(super) fn lease_committed_image<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        commit: &mut ImageCommit<'_>,
        bytes: Arc<[u8]>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let len = bytes.len();
        let Some((pool, committed_len)) = commit.commit(len) else {
            return self.lease_encoded_image(s, ImagePool::Direct, bytes);
        };
        match self.mint_image_object(s, pool, committed_len, || self.register_image_bytes(bytes)) {
            Ok(object) => Ok(object),
            Err(error) => {
                self.images.release_live(pool, committed_len);
                Err(error)
            }
        }
    }

    /// Mint a raw RGBA8 `Image handle` charged to `pool`.
    pub(super) fn lease_raw_rgba_image<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        pool: ImagePool,
        width: u32,
        height: u32,
        pixels: Arc<Vec<u8>>,
        premultiplied: bool,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let len = pixels.len();
        if !self.images.try_charge_live(pool, len) {
            return Err(throw_range_error(s, "session direct image budget exceeded"));
        }
        match self.mint_image_object(s, pool, len, || {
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

    fn mint_image_object<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        pool: ImagePool,
        charged_bytes: usize,
        register: impl FnOnce() -> std::io::Result<String>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let object = v8::Object::new(s);
        let src = register().map_err(|error| throw_range_error(s, &error.to_string()))?;
        let initialized = (|| {
            let value = alloc_string(s, &src)?;
            set_prop(s, object, "src", value.into())?;
            let id = src.clone();
            let weak = Rc::downgrade(self);
            install_fn(s, object, "release", move |s, _| {
                if let Some(owner) = weak.upgrade()
                    && owner.mode.get() != Mode::Disposed
                    && owner.image_blobs.release(&id)
                {
                    owner.images.release_live(pool, charged_bytes);
                    if owner.mode.get() == Mode::Mounted {
                        (owner.wake)();
                    }
                }
                Ok(v8::undefined(s).into())
            })
        })();
        if let Err(error) = initialized {
            self.image_blobs.release(&src);
            return Err(error);
        }
        Ok(object)
    }

    /// Check whether `phase` has at least one ready item without entering a `Bridge turn`.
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
                self.has_external() || self.sqlite.has_events() || self.fs.has_events()
            }
            WorkPhase::Network => self.network.has_events(self.generation),
        }
    }

    /// Drain at most one item from `phase`, rotating sources fairly so bursts cannot starve peers.
    pub(crate) fn step_phase<'s>(
        self: &Rc<Self>,
        phase: WorkPhase,
        s: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<bool> {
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
                                self.settle(s, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        1 => {
                            if let Some(completion) = self.clipboard.next_completion() {
                                self.settle_clipboard(s, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        2 => {
                            if let Some(completion) = self.fonts.next_completion() {
                                self.settle_font_completion(s, completion)?;
                                true
                            } else {
                                false
                            }
                        }
                        _ => {
                            if let Some(completion) = self.node_capture.next_completion() {
                                self.settle_node_capture(s, completion)?;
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
                let id = call.id;
                let callback = v8::Local::new(s, call.callback.as_ref());
                let receiver = v8::undefined(s).into();
                let result = match call.arguments {
                    Arguments::Timer => callback.call(s, receiver, &[]),
                    Arguments::Frame(timestamp) => {
                        let timestamp = v8::Number::new(s, timestamp);
                        callback.call(s, receiver, &[timestamp.into()])
                    }
                };
                if matches!(call.arguments, Arguments::Timer) {
                    self.rearm_interval_if_active(id);
                }
                result.ok_or(PendingException)?;
                Ok(true)
            }
            WorkPhase::HostIo => {
                let start = self.io_cursor.get();
                for offset in 0..3u8 {
                    let source = (start + offset) % 3;
                    let progressed = match source {
                        0 => {
                            if let Some(event) = self.next_external() {
                                self.settle_external(s, event)?;
                                true
                            } else {
                                false
                            }
                        }
                        1 => {
                            if let Some((db_id, event)) = self.sqlite.take_event() {
                                self.settle_sqlite(s, db_id, event)?;
                                true
                            } else {
                                false
                            }
                        }
                        _ => {
                            if let Some(event) = self.next_fs_event() {
                                self.settle_fs_event(s, event)?;
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if progressed {
                        self.io_cursor.set((source + 1) % 3);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            WorkPhase::Network => {
                let Some(event) = self.next_network_event() else {
                    return Ok(false);
                };
                self.settle_network_event(s, event)?;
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
                self.fs.stop();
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
                self.fs.wait_for_shutdown();
                let leaked = self.service_resources();
                self.clear_v8_handles();
                self.frame_hosts.borrow_mut().clear();
                self.clipboard.clear();
                self.fonts.clear();
                self.node_capture.clear();
                self.fs.clear();
                self.network.clear(self.generation);
                self.sqlite.clear();
                self.revoke_all_worker_images();
                self.workers.clear();
                self.frame_streams.clear();
                self.external.clear(self.generation);
                self.mode.set(Mode::Disposed);
                Some(leaked)
            }
        }
    }
}

#[cfg(test)]
pub(in crate::work) mod tests {
    use super::*;
    use crate::{assets::AssetSource, test_package::channel_waker, work::WorkSession};
    use js_runtime::{DiagnosticKind, JsRuntime, v8_helpers::get_prop};
    use zgui::{
        platform::SurfaceId,
        view::{HostHandle, stub::StubHost},
    };

    pub(in crate::work) fn mounted_work(next_slot_id: u64) -> Rc<Work> {
        let (waker, _) = channel_waker();
        let work = Work::new(
            WorkSession {
                package: None,
                capabilities: Default::default(),
                generation: 1,
                assets: AssetSource::Live(host_services::Executor::new(1, 8).unwrap()),
                fonts: zgui::app::Fonts::shipped_only(),
                offscreen_capture_supported: false,
                launch: Default::default(),
                resolved: Default::default(),
            },
            HostHandle::from_rc(Rc::new(StubHost::default())),
            SurfaceId::new(7),
            waker,
        );
        work.slots.next_id.set(next_slot_id);
        work.mounted();
        work
    }

    fn finish<'s>(
        work: &Rc<Work>,
        s: &mut v8::PinScope<'s, '_>,
        slot: PromiseSlot,
        settle: bool,
        build: impl FnOnce(&mut v8::PinScope<'s, '_>) -> JsResult<v8::Local<'s, v8::Value>>,
    ) -> JsResult<bool> {
        if settle {
            work.settle_slot_with(s, slot, |_, s, _| build(s).map(Settled::Resolve))
        } else {
            work.resolve_slot_with(s, slot, build)
        }
    }

    #[test]
    fn slot_failures_reject_recoverable_errors_but_rethrow_quota_and_termination() {
        let mut runtime = JsRuntime::new(Default::default()).unwrap();
        let work = mounted_work(1);
        let over_limit = runtime.memory_limit_bytes();
        runtime.evaluate_script(&format!(r#"
            try {{ new ArrayBuffer({over_limit}); }} catch (e) {{ globalThis.quota = e; }}
            const message = "Array buffer allocation failed";
            globalThis.probes = 0;
            const getter = () => {{ probes++; return message; }};
            globalThis.ordinary = [
                new Error(message),
                {{ name: "RangeError", message }},
                Object.assign(new RangeError(), {{ __proto__: {{ name: "RangeError", message }} }}),
                Object.defineProperty(new RangeError(), "message", {{ get: getter }}),
                Object.defineProperty(new RangeError(message), "name", {{ get: () => {{ probes++; return "RangeError"; }} }}),
                new Proxy(new RangeError(message), {{ get: getter, getOwnPropertyDescriptor: getter }}),
            ];
            "ready"
        "#)).unwrap();
        for settle in [false, true] {
            let spec = || SlotSpec::covered(ClockTag::Virtual);
            runtime
                .with_context(|s| {
                    let global = s.get_current_context().global(s);
                    let errors =
                        v8::Local::<v8::Array>::try_from(get_prop(s, global, "ordinary")?).unwrap();
                    for index in 0..errors.length() {
                        let error = errors.get_index(s, index).unwrap();
                        let (slot, promise, _) = work.slots.alloc(s, spec())?;
                        promise.mark_as_handled();
                        assert!(finish(&work, s, slot, settle, |s| {
                            s.throw_exception(error);
                            Err(PendingException)
                        })?);
                        assert_eq!(promise.state(), v8::PromiseState::Rejected);
                        assert!(promise.result(s).strict_equals(error));
                    }
                    assert_eq!(get_prop(s, global, "probes")?.uint32_value(s), Some(0));

                    let (slot, promise, _) = work.slots.alloc(s, spec())?;
                    let value = v8::Integer::new(s, 42).into();
                    assert!(finish(&work, s, slot, settle, |_| Ok(value))?);
                    assert_eq!(promise.state(), v8::PromiseState::Fulfilled);
                    assert!(promise.result(s).strict_equals(value));

                    let (slot, _, _) = work.slots.alloc(s, spec())?;
                    assert!(finish(&work, s, slot, settle, |_| Err(PendingException)).is_err());
                    Ok(())
                })
                .unwrap();
            let diag = runtime
                .with_context(|s| {
                    let global = s.get_current_context().global(s);
                    let quota = get_prop(s, global, "quota")?;
                    let (slot, _, _) = work.slots.alloc(s, spec())?;
                    finish(&work, s, slot, settle, |s| {
                        s.throw_exception(quota);
                        Err(PendingException)
                    })
                })
                .unwrap_err();
            assert_eq!(diag.kind, DiagnosticKind::Engine);
            assert_eq!(
                diag.message,
                "out of memory: ArrayBuffer allocation limit exceeded"
            );

            let diag = runtime
                .with_context(|s| {
                    let (slot, _, _) = work.slots.alloc(s, spec())?;
                    let source = alloc_string(s, "while (true) {}")?;
                    let script = v8::Script::compile(s, source, None).ok_or(PendingException)?;
                    finish(&work, s, slot, settle, |s| {
                        s.terminate_execution();
                        script.run(s).ok_or(PendingException)
                    })
                })
                .unwrap_err();
            assert_eq!(diag.kind, DiagnosticKind::Interrupted);
        }
    }
}
