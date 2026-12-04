//! Desktop `systemFiles` JS bindings, file jobs, volumes, thumbnails, external launcher,
//! drag-and-drop/clipboard redemption, and typed `Descriptor handoff` admission.

use std::{
    cell::OnceCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use host_services::{
    ServiceError,
    fs::{
        self as host_fs, ConflictAction, ConflictResolution, DescriptorRole, EntryKind, EntryRef,
        FileMode, FixtureFs, HandleKind, Job, JobResult, MAX_READ_BYTES, PortalDialogKind,
        Progress, ReadOptions, RenameItem, Root, SortBy, SortDirection, SystemDirectoryWatcher,
        ThumbnailSize, Trash, Volume, open_workspace_regular_input, persist_grant,
        resolve_grant_store_path, restore_system_grant, run_file_chooser,
    },
    unix_socket::HandoffDescriptorRole,
};
use js_runtime::{
    Brand, JsResult, PendingException, new_branded, new_closure, read_brand, v8,
    v8_helpers::{
        alloc_bytes, alloc_string, get_prop, parse_json_bytes, throw_range_error, throw_type_error,
    },
};
use serde::Serialize;

use super::{
    CommandFdBatch, DescriptorSource, DroppedEntries, FsEvent, HandoffBatch, MAX_SYSTEM_HANDLES,
    MAX_SYSTEM_JOBS, MAX_SYSTEM_OPERATIONS, MAX_SYSTEM_WATCHERS, MAX_WORKSPACE_HANDLES, OpenHandle,
    PendingSystem, SystemCompleted, SystemDirId, SystemDirectoryWatch, SystemOutcome, VolumeWatch,
    worker::Control,
    workspace::{
        parse_array, parse_dialog_options, parse_watch_options, read_bounded_utf8, require_args,
        set_string_prop, throw_file_error,
    },
};
use crate::{
    assets::fixture::LogicalDescriptor,
    work::{
        MAX_DIRECT_IMAGE_BYTES, Work,
        coordinator::{
            ClockTag, ImageCommit, ImagePool, Settled, SlotSpec, is_array_buffer_quota_error,
        },
        expect_array, expect_bool, expect_function, expect_object, expect_u32, install_fn,
        optional_string, owner, set_array_index, set_prop,
    },
};

const MAX_ENTRIES_PER_JOB: u32 = 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
const MAX_EXTERNAL_TOKENS: usize = 32;
const DEFAULT_SYSTEM_BYTE_READ: usize = 4 * 1024 * 1024;
const MAX_CLIPBOARD_ENTRIES: u32 = 4096;

struct SystemDirBrand {
    id: SystemDirId,
    generation: u64,
}

type JobCallbacks<'s> = (
    Option<v8::Local<'s, v8::Function>>,
    Option<v8::Local<'s, v8::Function>>,
);

enum ExternalTarget {
    Url(String),
    Entry(EntryRef),
}

fn json(value: &impl Serialize) -> SystemOutcome {
    serde_json::to_vec(value)
        .map(SystemCompleted::Json)
        .map_err(|error| fault("Io", error.to_string()))
}

fn fault(code: &'static str, message: impl Into<String>) -> ServiceError {
    ServiceError {
        code,
        message: message.into(),
    }
}

fn cancelled() -> ServiceError {
    fault("Cancelled", "system files request cancelled")
}

fn throw(ctx: &mut v8::PinScope<'_, '_>, error: ServiceError) -> PendingException {
    throw_file_error(ctx, error.code, &error.message)
}

pub(super) fn require_cap(
    ctx: &mut v8::PinScope<'_, '_>,
    allowed: bool,
    capability: &str,
) -> JsResult<()> {
    if allowed {
        Ok(())
    } else {
        Err(throw_file_error(
            ctx,
            "E_CAPABILITY",
            &format!("requires capabilities.systemFiles.{capability}"),
        ))
    }
}

impl Work {
    pub(super) fn install_system_fs<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openSystemDirectory", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?
                .open_system_directory(s, args.get(0))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openSystemDirectoryDialog", move |s, args| {
            Ok(owner(&weak, s)?
                .system_directory_dialog(s, args.get(0))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openDroppedSystemDirectory", move |s, args| {
            require_args(s, args.length(), 1)?;
            let work = owner(&weak, s)?;
            work.require_creation(s)?;
            work.fs.require_system_mode(s, FileMode::Read)?;
            let path = work.dropped_directory_path(s, args.get(0))?;
            let dir = work
                .fs
                .reopen_system(path.into(), FileMode::Read)
                .map_err(|error| throw(s, error))?
                .with_user_authorization();
            Ok(work.system_handle(s, dir)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "persistSystemGrant", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?
                .persist_system_grant(s, args.get(0))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "restoreSystemGrant", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?
                .restore_system_grant(s, args.get(0))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "startFileJob", move |s, args| {
            let spec = expect_object(s, args.get(0))?;
            let options = optional(s, args.get(1), expect_object)?;
            Ok(owner(&weak, s)?.start_file_job(s, spec, options)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "listVolumes", move |s, _| {
            let work = owner(&weak, s)?;
            require_cap(s, work.fs.system_caps.volumes, "volumes")?;
            Ok(work
                .system_read(s, |preview| json(&volumes(preview)?))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "watchVolumes", move |s, args| {
            let callback = expect_function(s, args.get(0))?;
            Ok(owner(&weak, s)?.watch_system_volumes(s, callback)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "readSystemFileText", move |s, args| {
            let entry = expect_object(s, args.get(0))?;
            let options = optional(s, args.get(1), expect_object)?;
            Ok(owner(&weak, s)?.system_file_text(s, entry, options)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "readSystemFileBytes", move |s, args| {
            let entry = expect_object(s, args.get(0))?;
            let options = optional(s, args.get(1), expect_object)?;
            Ok(owner(&weak, s)?
                .system_file_bytes(s, entry, options)?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "registerSystemImage", move |s, args| {
            let entry = expect_object(s, args.get(0))?;
            Ok(owner(&weak, s)?.register_system_image(s, entry)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "saveCachedThumbnail", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            Ok(owner(&weak, s)?.save_system_thumbnail(s, options)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "watchSystemDirectory", move |s, args| {
            let callback = expect_function(s, args.get(2))?;
            Ok(owner(&weak, s)?
                .watch_system_directory(s, args.get(0), args.get(1), callback)?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "loadCachedThumbnail", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            Ok(owner(&weak, s)?.cached_system_thumbnail(s, options)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openExternal", move |s, args| {
            let options = expect_object(s, args.get(0))?;
            Ok(owner(&weak, s)?.open_external(s, options)?.into())
        })
    }

    pub(super) fn settle_system_event<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        event: FsEvent,
    ) -> JsResult<()> {
        match event {
            FsEvent::SystemDone(id, result) => {
                let Some(pending) = self.fs.system_pending.borrow_mut().remove(&id) else {
                    return Ok(());
                };
                self.settle_slot_with(s, pending.slot, |work, s, commit| {
                    match result.and_then(|value| {
                        if pending.control.cancelled() && !pending.job {
                            Err(cancelled())
                        } else {
                            Ok(value)
                        }
                    }) {
                        Ok(value) => work.system_value(s, commit, value),
                        Err(error) => Ok(Settled::Reject {
                            code: error.code,
                            message: error.message,
                        }),
                    }
                })?;
                Ok(())
            }
            FsEvent::SystemProgress(id, progress) => {
                let callback = self
                    .fs
                    .system_pending
                    .borrow()
                    .get(&id)
                    .filter(|request| !request.control.cancelled())
                    .and_then(|request| request.on_progress.as_ref())
                    .map(|callback| v8::Local::new(s, callback));
                if let Some(callback) = callback {
                    call_with_payload(s, callback, &progress)?;
                }
                Ok(())
            }
            FsEvent::SystemConflict(id, conflict) => {
                let pending = self.fs.system_pending.borrow();
                let Some(request) = pending
                    .get(&id)
                    .filter(|request| !request.control.cancelled())
                else {
                    return Ok(());
                };
                let control = Arc::clone(&request.control);
                let callback = request.on_conflict.as_ref().map(|cb| v8::Local::new(s, cb));
                drop(pending);
                let Some(callback) = callback else {
                    control.resolve(ConflictResolution::CANCEL);
                    return Ok(());
                };
                resolve_conflict(s, &control, |tc| {
                    let value = call_with_payload(tc, callback, &conflict)?;
                    let Ok(promise) = v8::Local::<v8::Promise>::try_from(value) else {
                        return decision(tc, value).map(Some);
                    };
                    let success_control = Arc::downgrade(&control);
                    let on_fulfilled = new_closure(tc, move |s, args, _| {
                        if let Some(control) = success_control.upgrade() {
                            let _ = resolve_conflict(s, &control, |tc| {
                                decision(tc, args.get(0)).map(Some)
                            });
                        }
                    })?;
                    let error_control = Arc::downgrade(&control);
                    let on_rejected = new_closure(tc, move |_, _, _| {
                        if let Some(control) = error_control.upgrade() {
                            control.resolve(ConflictResolution::CANCEL);
                        }
                    })?;
                    promise
                        .then2(tc, on_fulfilled, on_rejected)
                        .ok_or(PendingException)?;
                    Ok(None)
                })
            }
            FsEvent::SystemVolumes(id, volumes) => {
                let callback = self
                    .fs
                    .volume_watches
                    .borrow()
                    .get(&id)
                    .and_then(|watch| watch.callback.as_ref())
                    .map(|callback| v8::Local::new(s, callback));
                if let Some(callback) = callback {
                    call_with_payload(s, callback, &volumes)?;
                }
                Ok(())
            }
            FsEvent::SystemDirectory(id, batch) => {
                let callback = {
                    let mut watches = self.fs.system_dir_watches.borrow_mut();
                    let callback = watches
                        .get(&id)
                        .and_then(|watch| watch.callback.as_ref())
                        .map(|callback| v8::Local::new(s, callback));
                    if batch.invalidated {
                        watches.remove(&id);
                    }
                    callback
                };
                if let Some(callback) = callback {
                    call_with_payload(s, callback, &batch)?;
                }
                Ok(())
            }
            FsEvent::WorkspaceDone { .. } | FsEvent::WorkspaceWatch { .. } => {
                unreachable!("workspace events routed before settle_system_event")
            }
        }
    }

    fn system_value<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        commit: &mut ImageCommit<'_>,
        value: SystemCompleted,
    ) -> JsResult<Settled<'s>> {
        match value {
            SystemCompleted::Void => Ok(Settled::Resolve(v8::undefined(ctx).into())),
            SystemCompleted::Json(bytes) => Ok(Settled::Resolve(parse_json_bytes(ctx, &bytes)?)),
            SystemCompleted::Text(text) => Ok(Settled::Resolve(alloc_string(ctx, &text)?.into())),
            SystemCompleted::Bytes(bytes) => Ok(Settled::Resolve(alloc_bytes(ctx, &bytes)?.into())),
            SystemCompleted::Directory(Some(root)) => {
                Ok(Settled::Resolve(self.system_handle(ctx, root)?.into()))
            }
            SystemCompleted::Directory(None) | SystemCompleted::Image(None) => {
                Ok(Settled::Resolve(v8::null(ctx).into()))
            }
            SystemCompleted::Image(Some(bytes)) => {
                u32::try_from(bytes.len())
                    .ok()
                    .filter(|len| *len <= MAX_DIRECT_IMAGE_BYTES)
                    .ok_or_else(|| {
                        throw_range_error(ctx, "thumbnail exceeds the direct image limit")
                    })?;
                Ok(Settled::Resolve(
                    self.lease_committed_image(ctx, commit, bytes)?.into(),
                ))
            }
            SystemCompleted::External { uri, token_present } => {
                if let Some(fixture) = self.fs.fixture_runtime()
                    && let Err(error) =
                        fixture.record_open_external(self.generation, &uri, token_present)
                {
                    return Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    });
                }
                match uri {
                    Ok(_) => Ok(Settled::Resolve(v8::undefined(ctx).into())),
                    Err(error) => Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    }),
                }
            }
            SystemCompleted::SystemGrantPersist(result) => {
                if let Some(fixture) = self.fs.fixture_runtime()
                    && let Err(error) = fixture.record_system_fs_call(
                        self.generation,
                        "persistSystemGrant",
                        result.as_ref().err().map(|err| err.code),
                    )
                {
                    return Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    });
                }
                match result {
                    Ok(token) => Ok(Settled::Resolve(alloc_string(ctx, &token)?.into())),
                    Err(error) => Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    }),
                }
            }
            SystemCompleted::SystemGrantRestore(result) => {
                if let Some(fixture) = self.fs.fixture_runtime()
                    && let Err(error) = fixture.record_system_fs_call(
                        self.generation,
                        "restoreSystemGrant",
                        result.as_ref().err().map(|err| err.code),
                    )
                {
                    return Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    });
                }
                match result {
                    Ok(root) => Ok(Settled::Resolve(self.system_handle(ctx, root)?.into())),
                    Err(error) => Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    }),
                }
            }
        }
    }

    fn system_request<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        callbacks: Option<JobCallbacks<'s>>,
        job: bool,
    ) -> JsResult<(u64, Arc<Control>, v8::Local<'s, v8::Object>)> {
        self.system_request_reserved(ctx, callbacks, job, None)
    }

    fn system_request_reserved<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        callbacks: Option<JobCallbacks<'s>>,
        job: bool,
        reservation: Option<(ImagePool, usize)>,
    ) -> JsResult<(u64, Arc<Control>, v8::Local<'s, v8::Object>)> {
        self.require_creation(ctx)?;
        if self.fs.system_pending.borrow().len() >= MAX_SYSTEM_OPERATIONS {
            return Err(throw_file_error(
                ctx,
                "E_LIMIT",
                "too many concurrent system files requests",
            ));
        }
        let (on_progress, on_conflict) = callbacks.unwrap_or_default();
        let id = self.fs.next_internal_id();
        let control = Arc::new(Control::default());
        let pause_ctl = Arc::clone(&control);
        let cancel_ctl = Arc::clone(&control);
        let weak_hook = Rc::downgrade(self);
        let mut spec = SlotSpec::host_request(ClockTag::WallClock)
            .with_serial_preview_job(job)
            .with_pause_probe(move || pause_ctl.waiting())
            .with_on_cancel(move |_| {
                cancel_ctl.cancel();
                if let Some(work) = weak_hook.upgrade() {
                    work.fs.system_pending.borrow_mut().remove(&id);
                }
            });
        if let Some((pool, bytes)) = reservation {
            if !self.images.try_reserve(pool, bytes) {
                return Err(throw_range_error(
                    ctx,
                    "session direct image budget exceeded",
                ));
            }
            spec = spec.with_image_reservation(pool, bytes);
        }

        let (slot, request) = if job {
            let (slot, promise, _) = match self.slots.alloc(ctx, spec) {
                Ok(allocated) => allocated,
                Err(err) => {
                    if let Some((pool, bytes)) = reservation {
                        self.images.refund_reservation(pool, bytes);
                    }
                    return Err(err);
                }
            };
            let initialized = (|| {
                let request = v8::Object::new(ctx);
                set_prop(ctx, request, "promise", promise.into())?;
                let weak = Rc::downgrade(self);
                install_fn(ctx, request, "cancel", move |s, _| {
                    if let Some(work) = weak.upgrade()
                        && let Some(pending) = work.fs.system_pending.borrow().get(&id)
                    {
                        pending.control.cancel();
                    }
                    Ok(v8::undefined(s).into())
                })?;
                Ok(request)
            })();
            match initialized {
                Ok(request) => (slot, request),
                Err(err) => {
                    self.slots.drop_silently(slot, &self.images);
                    return Err(err);
                }
            }
        } else {
            let (slot, _, request) =
                self.admit_slot_request(ctx, spec, "system files request cancelled")?;
            (slot, request)
        };

        self.fs.system_pending.borrow_mut().insert(
            id,
            PendingSystem {
                slot,
                on_progress: on_progress.map(|cb| v8::Global::new(ctx, cb)),
                on_conflict: on_conflict.map(|cb| v8::Global::new(ctx, cb)),
                control: control.clone(),
                job,
            },
        );
        Ok((id, control, request))
    }

    fn system_read<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        run: impl FnOnce(Option<&FixtureFs>) -> SystemOutcome + Send + 'static,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let (id, control, request) = self.system_request(ctx, None, false)?;
        self.dispatch_system_read(id, control, run);
        Ok(request)
    }

    fn dispatch_system_read(
        &self,
        id: u64,
        control: Arc<Control>,
        run: impl FnOnce(Option<&FixtureFs>) -> SystemOutcome + Send + 'static,
    ) {
        let preview = self.fs.fixture_fs().cloned();
        let deterministic = preview.is_some();
        let tx = self.fs.tx.clone();
        let wake = self.wake.clone();
        let task = Box::new(move || {
            if !control.cancelled() {
                let result = run(preview.as_deref());
                if !control.cancelled() && tx.send(FsEvent::SystemDone(id, result)).is_ok() {
                    wake();
                }
            }
        });
        let result = if deterministic {
            self.fs
                .preview_worker()
                .and_then(|worker| worker.submit(id, false, task))
        } else {
            self.fs.submit_live_io(task)
        };
        if let Err(error) = result {
            self.queue_system_result(id, Err(error.into()));
        }
    }

    fn queue_system_result(&self, id: u64, result: SystemOutcome) {
        self.fs
            .push_ready(FsEvent::SystemDone(id, result), &self.wake);
    }

    fn system_handle<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        root: Root,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        if self.fs.system_roots.borrow().len() >= MAX_SYSTEM_HANDLES {
            return Err(throw_file_error(
                ctx,
                "E_LIMIT",
                "too many open system directories",
            ));
        }
        let id = SystemDirId(self.fs.next_internal_id());
        let name = root
            .path()
            .file_name()
            .unwrap_or(root.path().as_os_str())
            .to_string_lossy();
        let handle = new_branded(
            ctx,
            Brand::SystemDir,
            SystemDirBrand {
                id,
                generation: self.generation,
            },
        )?;
        set_string_prop(ctx, handle, "kind", "system-dir")?;
        set_string_prop(ctx, handle, "name", &name)?;
        set_string_prop(ctx, handle, "mode", root.mode().as_str())?;
        let weak = Rc::downgrade(self);
        install_fn(ctx, handle, "close", move |s, _| {
            if let Some(work) = weak.upgrade() {
                work.fs.close_system_root(id);
            }
            Ok(v8::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(ctx, handle, "lstat", move |s, args| {
            let work = owner(&weak, s)?;
            let scope = work.fs.system_scope(
                s,
                id,
                FileMode::Read,
                Arc::new(work.fs.active_system_roots()),
            )?;
            let entry = EntryRef::new(scope, read_relative(s, args.get(0))?);
            Ok(work
                .system_read(s, move |preview| {
                    let entry = match preview {
                        Some(fs) => fs.lstat(&entry),
                        None => entry.scope.lstat(&entry.relative_path),
                    }?;
                    json(&entry)
                })?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(ctx, handle, "readDir", move |s, args| {
            let opts = optional(s, args.get(1), expect_object)?;
            let work = owner(&weak, s)?;
            let scope = work.fs.system_scope(
                s,
                id,
                FileMode::Read,
                Arc::new(work.fs.active_system_roots()),
            )?;
            let entry = EntryRef::new(scope, read_relative(s, args.get(0))?);
            let options = read_options(s, opts)?;
            let locale = work.locale.clone();
            Ok(work
                .system_read(s, move |preview| {
                    let page = match preview {
                        Some(fs) => fs.read_dir(&entry, &options, &locale),
                        None => entry
                            .scope
                            .read_dir(&entry.relative_path, &options, &locale),
                    }?;
                    json(&page)
                })?
                .into())
        })?;
        self.fs.system_roots.borrow_mut().insert(id, root);
        Ok(handle)
    }

    fn system_handle_id(
        &self,
        ctx: &mut v8::PinScope<'_, '_>,
        value: v8::Local<'_, v8::Value>,
    ) -> JsResult<SystemDirId> {
        let brand = read_brand::<SystemDirBrand>(ctx, value, Brand::SystemDir)?;
        if brand.generation != self.generation {
            return Err(throw_file_error(
                ctx,
                "InvalidState",
                "system directory belongs to another session",
            ));
        }
        Ok(brand.id)
    }

    fn parse_system_entry<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Object>,
    ) -> JsResult<(SystemDirId, String)> {
        let path = get_prop(s, value, "relativePath")?;
        // Entry specs use a nullable property; directory method arguments only omit undefined.
        let path = if path.is_null() {
            String::new()
        } else {
            read_relative(s, path)?
        };
        let dir = get_prop(s, value, "dir")?;
        let dir = self.system_handle_id(s, dir)?;
        Ok((dir, path))
    }

    fn scoped_entry(
        &self,
        ctx: &mut v8::PinScope<'_, '_>,
        dir: SystemDirId,
        path: String,
        mode: FileMode,
        roots: &Arc<Vec<Root>>,
    ) -> JsResult<EntryRef> {
        let scope = self.fs.system_scope(ctx, dir, mode, roots.clone())?;
        Ok(EntryRef::new(scope, path))
    }

    fn entry_ref<'s>(
        &self,
        ctx: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Object>,
        mode: FileMode,
        roots: &Arc<Vec<Root>>,
    ) -> JsResult<EntryRef> {
        let (dir, path) = self.parse_system_entry(ctx, value)?;
        self.scoped_entry(ctx, dir, path, mode, roots)
    }

    fn open_system_directory<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        path: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(ctx)?;
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        let path = read_bounded_utf8(ctx, path, 4096, "system directory declaration")?;
        let grant = self
            .resolved
            .system_directories()
            .iter()
            .find(|grant| grant.declaration == path || grant.path.as_os_str() == path.as_str())
            .ok_or_else(|| {
                throw_file_error(
                    ctx,
                    "E_CAPABILITY",
                    "system directory is not declared in the package",
                )
            })?;
        self.fs.require_system_mode(ctx, grant.mode)?;
        let root = self
            .fs
            .open_system(&grant.path, grant.mode)
            .map_err(|error| throw(ctx, error))?;
        self.system_handle(ctx, root)
    }

    fn system_directory_dialog<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        opts: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        if !self.in_user_gesture() {
            return Err(throw_file_error(
                ctx,
                "E_CAPABILITY",
                "system directory dialog requires an active user gesture",
            ));
        }
        let (options, read_only) = parse_dialog_options(ctx, opts)?;
        let mode = if read_only || !self.fs.system_caps.write {
            FileMode::Read
        } else {
            FileMode::ReadWrite
        };
        let (id, control, request) = self.system_request(ctx, None, false)?;
        if let Some(fs) = self.fs.fixture_fs() {
            let scripted = fs.take_system_dialog();
            self.dispatch_system_read(id, control, move |preview| {
                let fs = preview.expect("fixture dialog runs on fixture fs");
                let root = scripted?
                    .map(|path| fs.open_system(&path, mode))
                    .transpose()?;
                Ok(SystemCompleted::Directory(
                    root.map(Root::with_user_authorization),
                ))
            });
        } else {
            // Blocking XDG FileChooser portal dialogs run off-pool so they never starve `FsIoPool`.
            let tx = self.fs.tx.clone();
            let wake = self.wake.clone();
            let result = self.fs.spawn_live_dialog(Box::new(move || {
                if control.cancelled() {
                    return;
                }
                let outcome = (|| {
                    let root = run_file_chooser(PortalDialogKind::OpenDirectory, &options)?
                        .map(|path| Root::open(&path, mode))
                        .transpose()?;
                    Ok(SystemCompleted::Directory(
                        root.map(Root::with_user_authorization),
                    ))
                })();
                if !control.cancelled() && tx.send(FsEvent::SystemDone(id, outcome)).is_ok() {
                    wake();
                }
            }));
            if let Err(error) = result {
                self.queue_system_result(id, Err(error.into()));
            }
        }
        Ok(request)
    }

    fn persist_system_grant<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        let id = self.system_handle_id(ctx, value)?;
        let root = self
            .fs
            .system_roots
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(|| throw_file_error(ctx, "InvalidState", "system directory is closed"))?;
        let allow_write = self.fs.system_caps.write;
        // Compile-time persistence gate: verifies user authorization + write ceiling synchronously.
        root.as_persistable(allow_write)
            .map_err(|error| throw(ctx, error))?;
        if let Some(fixture) = self.fs.fixture_runtime() {
            let now_ms = fixture.worker_now_ms();
            return self.system_read(ctx, move |preview| {
                let fs = preview.expect("fixture grant persists into unified FixtureFs");
                let res = root
                    .as_persistable(allow_write)
                    .and_then(|grant| fs.persist_grant(grant, now_ms));
                Ok(SystemCompleted::SystemGrantPersist(res))
            });
        }
        let app_id = self
            .fs
            .live_app_id()
            .expect("live backend has app_id")
            .to_owned();
        self.system_read(ctx, move |_| {
            let grant = root.as_persistable(allow_write)?;
            let store = resolve_grant_store_path(&app_id)?;
            let record = persist_grant(&store, &app_id, grant)?;
            json(&record.token)
        })
    }

    fn restore_system_grant<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        token: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        let token = read_bounded_utf8(ctx, token, 256, "system grant token")?;
        let allow_write = self.fs.system_caps.write;
        if self.fs.fixture_fs().is_some() {
            return self.system_read(ctx, move |preview| {
                let fs = preview.expect("fixture grant restores from unified FixtureFs");
                let res = fs.restore_system_grant(&token, allow_write);
                Ok(SystemCompleted::SystemGrantRestore(res))
            });
        }
        let app_id = self
            .fs
            .live_app_id()
            .expect("live backend has app_id")
            .to_owned();
        self.system_read(ctx, move |_| {
            let record =
                restore_system_grant(&resolve_grant_store_path(&app_id)?, &token, allow_write)?;
            Ok(SystemCompleted::Directory(Some(
                Root::reopen(record.scope.path.into(), record.mode)?.with_user_authorization(),
            )))
        })
    }

    fn start_file_job<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        spec: v8::Local<'s, v8::Object>,
        callbacks: Option<v8::Local<'s, v8::Object>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(ctx)?;
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        let operation = get_prop(ctx, spec, "operation")?;
        let method = read_bounded_utf8(ctx, operation, 32, "system file job operation")?;
        let read = FileMode::Read;
        let write = FileMode::ReadWrite;
        if matches!(method.as_str(), "trash" | "listTrash" | "restoreFromTrash") {
            require_cap(ctx, self.fs.system_caps.trash, "trash")?;
        }
        if method != "listTrash" {
            self.fs.require_system_mode(ctx, write)?;
        }
        self.fs.reap();
        if self.fs.system_job_count() >= MAX_SYSTEM_JOBS {
            return Err(throw_file_error(
                ctx,
                "E_LIMIT",
                "too many active file jobs",
            ));
        }
        let callbacks = if let Some(options) = callbacks {
            Some((
                optional_prop(ctx, options, "onProgress", expect_function)?,
                optional_prop(ctx, options, "onConflict", expect_function)?,
            ))
        } else {
            None
        };
        let roots = Arc::new(self.fs.active_system_roots());
        let entry = |s: &mut v8::PinScope<'s, '_>, key| {
            let value = get_prop(s, spec, key)?;
            let object = expect_object(s, value)?;
            self.entry_ref(s, object, write, &roots)
        };
        let entries = |s: &mut v8::PinScope<'s, '_>, key, mode| {
            let value = get_prop(s, spec, key)?;
            let array = expect_array(s, value)?;
            bounded_array(s, array, |s, item| {
                let object = expect_object(s, item)?;
                self.entry_ref(s, object, mode, &roots)
            })
        };
        let job = match method.as_str() {
            "copy" => Job::Copy {
                sources: entries(ctx, "sources", read)?,
                destination: entry(ctx, "destination")?,
            },
            "move" => Job::Move {
                sources: entries(ctx, "sources", write)?,
                destination: entry(ctx, "destination")?,
            },
            "trash" => Job::Trash {
                entries: entries(ctx, "entries", write)?,
            },
            "listTrash" => Job::ListTrash {
                roots: (*roots).clone(),
            },
            "restoreFromTrash" => {
                let ids = get_prop(ctx, spec, "ids")?;
                let ids = expect_array(ctx, ids)?;
                Job::RestoreFromTrash {
                    ids: bounded_array(ctx, ids, |s, value| {
                        read_bounded_utf8(s, value, 256, "Trash entry ID")
                    })?,
                    roots: (*roots).clone(),
                }
            }
            "removePermanent" => Job::RemovePermanent {
                entries: entries(ctx, "entries", write)?,
                recursive: optional_prop(ctx, spec, "recursive", expect_bool)?.unwrap_or(false),
            },
            "mkdir" => Job::Mkdir {
                entry: entry(ctx, "entry")?,
            },
            "createSymlink" => {
                let entry = entry(ctx, "entry")?;
                let target = get_prop(ctx, spec, "target")?;
                Job::CreateSymlink {
                    entry,
                    target: read_bounded_utf8(ctx, target, 4096, "symlink target")?,
                }
            }
            "setPermissions" => {
                let entry = entry(ctx, "entry")?;
                let mode = get_prop(ctx, spec, "mode")?;
                Job::SetPermissions {
                    entry,
                    mode: expect_u32(ctx, mode)?,
                }
            }
            "rename" => {
                let items = get_prop(ctx, spec, "items")?;
                let items = expect_array(ctx, items)?;
                let items = bounded_array(ctx, items, |s, item| {
                    let item = expect_object(s, item)?;
                    let source = get_prop(s, item, "sourceName")?;
                    let source_name = read_bounded_utf8(s, source, 1024, "rename source name")?;
                    let destination = get_prop(s, item, "destinationName")?;
                    let destination_name =
                        read_bounded_utf8(s, destination, 1024, "rename destination name")?;
                    Ok(RenameItem {
                        source_name,
                        destination_name,
                    })
                })?;
                Job::Rename {
                    directory: entry(ctx, "directory")?,
                    items,
                }
            }
            _ => {
                return Err(throw_type_error(ctx, "unknown system file job operation"));
            }
        };
        let (id, control, request) = self.system_request(ctx, callbacks, true)?;
        let (conflict_handler, progress_handler) = {
            let pending = self.fs.system_pending.borrow();
            let pending = &pending[&id];
            (pending.on_conflict.is_some(), pending.on_progress.is_some())
        };
        let preview = self.fs.fixture_fs().cloned();
        let deterministic = preview.is_some();
        let fixture_worker = if deterministic {
            match self.fs.preview_worker() {
                Ok(worker) => Some(worker),
                Err(error) => {
                    self.queue_system_result(id, Err(error.into()));
                    return Ok(request);
                }
            }
        } else {
            None
        };
        let fixture_tasks = fixture_worker.map(|worker| worker.tasks.clone());
        let tx = self.fs.tx.clone();
        let wake = self.wake.clone();
        let task = Box::new(move || {
            let conflict = |info| {
                if conflict_handler {
                    control.ask(info, id, &tx, &wake, fixture_tasks.as_ref())
                } else {
                    ConflictResolution::CANCEL
                }
            };
            let mut last = None::<Instant>;
            let progress = |progress: &Progress| {
                if !progress_handler {
                    return;
                }
                if deterministic || progress.items_completed == progress.items_total {
                    if tx
                        .send(FsEvent::SystemProgress(id, progress.clone()))
                        .is_ok()
                    {
                        wake();
                    }
                } else if last.is_none_or(|sent| sent.elapsed() >= PROGRESS_INTERVAL)
                    && tx
                        .try_send(FsEvent::SystemProgress(id, progress.clone()))
                        .is_ok()
                {
                    last = Some(Instant::now());
                    wake();
                }
            };
            let result = match preview {
                Some(fs) => fs.run_job(job, control.flag(), conflict, progress),
                None => host_fs::run_job(
                    job,
                    Trash::from_environment().as_ref(),
                    control.flag(),
                    conflict,
                    progress,
                ),
            }
            .and_then(|result| match result {
                JobResult::Done => Ok(SystemCompleted::Void),
                JobResult::Trash(entries) => json(&entries),
                JobResult::Rename(report) => json(&report),
            });
            if tx.send(FsEvent::SystemDone(id, result)).is_ok() {
                wake();
            }
        });
        let result = if let Some(worker) = fixture_worker {
            worker.submit(id, true, task)
        } else {
            self.fs.spawn_background(task, true)
        };
        if let Err(error) = result {
            self.queue_system_result(id, Err(error.into()));
        }
        Ok(request)
    }

    fn watch_system_volumes<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        callback: v8::Local<'s, v8::Function>,
    ) -> JsResult<v8::Local<'s, v8::Function>> {
        self.require_creation(ctx)?;
        require_cap(ctx, self.fs.system_caps.volumes, "volumes")?;
        self.fs.reap();
        if self.fs.system_watch_count() >= MAX_SYSTEM_WATCHERS {
            return Err(throw_file_error(ctx, "E_LIMIT", "too many volume watches"));
        }
        let id = self.fs.next_internal_id();
        let control = Arc::new(Control::default());
        let weak = Rc::downgrade(self);
        let stop = new_closure(ctx, move |_, _, _| {
            if let Some(work) = weak.upgrade()
                && let Some(watch) = work.fs.volume_watches.borrow_mut().remove(&id)
            {
                watch.control.cancel();
            }
        })?;
        if let Some(preview) = self.fs.fixture_fs() {
            self.fs.push_ready(
                FsEvent::SystemVolumes(id, preview.volumes.clone()),
                &self.wake,
            );
            self.fs.volume_watches.borrow_mut().insert(
                id,
                VolumeWatch {
                    callback: Some(v8::Global::new(ctx, callback)),
                    control,
                },
            );
            return Ok(stop);
        }
        let tx = self.fs.tx.clone();
        let wake = self.wake.clone();
        let watch_control = control.clone();
        self.fs
            .spawn_background(
                Box::new(move || {
                    let mut prior = None;
                    loop {
                        if watch_control.cancelled() {
                            return;
                        }
                        if let Ok(values) = host_fs::list_volumes()
                            && prior.as_ref() != Some(&values)
                            && tx
                                .try_send(FsEvent::SystemVolumes(id, values.clone()))
                                .is_ok()
                        {
                            prior = Some(values);
                            wake();
                        }
                        if watch_control.stop_or_timeout(Duration::from_millis(750)) {
                            return;
                        }
                    }
                }),
                false,
            )
            .map_err(|error| throw(ctx, error.into()))?;
        self.fs.volume_watches.borrow_mut().insert(
            id,
            VolumeWatch {
                callback: Some(v8::Global::new(ctx, callback)),
                control,
            },
        );
        Ok(stop)
    }

    fn watch_system_directory<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        dir: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
        callback: v8::Local<'s, v8::Function>,
    ) -> JsResult<v8::Local<'s, v8::Function>> {
        let (recursive, debounce) = parse_watch_options(ctx, options)?;
        if recursive {
            return Err(throw_type_error(
                ctx,
                "system directory watches are non-recursive",
            ));
        }
        self.require_creation(ctx)?;
        let directory = self.system_handle_id(ctx, dir)?;
        if self.fs.system_watch_count() >= MAX_SYSTEM_WATCHERS {
            return Err(throw_file_error(ctx, "E_LIMIT", "too many system watches"));
        }
        let scope = self.fs.system_scope(
            ctx,
            directory,
            FileMode::Read,
            Arc::new(self.fs.active_system_roots()),
        )?;
        let id = self.fs.next_internal_id();
        let weak = Rc::downgrade(self);
        let stop = new_closure(ctx, move |_, _, _| {
            if let Some(work) = weak.upgrade() {
                work.fs.system_dir_watches.borrow_mut().remove(&id);
            }
        })?;
        let watcher = match self.fs.fixture_fs() {
            Some(fs) => fs.watch_directory(
                &EntryRef::new(scope, String::new()),
                debounce,
                self.wake.clone(),
            ),
            None => SystemDirectoryWatcher::start(&scope, "", debounce, self.wake.clone()),
        }
        .map_err(|error| throw(ctx, error))?;
        self.fs.system_dir_watches.borrow_mut().insert(
            id,
            SystemDirectoryWatch {
                directory,
                callback: Some(v8::Global::new(ctx, callback)),
                watcher,
            },
        );
        Ok(stop)
    }

    fn readable_system_entry<'s>(
        &self,
        ctx: &mut v8::PinScope<'s, '_>,
        entry: v8::Local<'s, v8::Object>,
    ) -> JsResult<EntryRef> {
        let (dir, path) = self.parse_system_entry(ctx, entry)?;
        self.require_creation(ctx)?;
        self.scoped_entry(
            ctx,
            dir,
            path,
            FileMode::Read,
            &Arc::new(self.fs.active_system_roots()),
        )
    }

    fn system_file_text<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        entry: v8::Local<'s, v8::Object>,
        options: Option<v8::Local<'s, v8::Object>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let max = read_integer(
            ctx,
            options,
            "maxBytes",
            MAX_READ_BYTES as u64,
            MAX_READ_BYTES as u64,
        )? as usize;
        let entry = self.readable_system_entry(ctx, entry)?;
        self.system_read(ctx, move |preview| {
            let text = match preview {
                Some(fs) => fs.read_file_text(&entry, max),
                None => entry.scope.read_file_text(&entry.relative_path, max),
            }?;
            Ok(SystemCompleted::Text(text))
        })
    }

    fn system_file_bytes<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        entry: v8::Local<'s, v8::Object>,
        options: Option<v8::Local<'s, v8::Object>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let offset = read_integer(ctx, options, "offset", 0, (1 << 53) - 1)?;
        let max = read_integer(
            ctx,
            options,
            "maxBytes",
            DEFAULT_SYSTEM_BYTE_READ as u64,
            MAX_READ_BYTES as u64,
        )? as usize;
        let entry = self.readable_system_entry(ctx, entry)?;
        self.system_read(ctx, move |preview| {
            read_bytes(preview, &entry, offset, max).map(SystemCompleted::Bytes)
        })
    }

    fn register_system_image<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        entry: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let entry = self.readable_system_entry(ctx, entry)?;
        if !self
            .images
            .can_admit(ImagePool::Direct, MAX_DIRECT_IMAGE_BYTES as usize)
        {
            return Err(throw_range_error(
                ctx,
                "session direct image budget exceeded",
            ));
        }
        let (id, control, request) = self.system_request_reserved(
            ctx,
            None,
            false,
            Some((ImagePool::Direct, MAX_DIRECT_IMAGE_BYTES as usize)),
        )?;
        self.dispatch_system_read(id, control, move |preview| {
            let bytes = read_bytes(preview, &entry, 0, MAX_DIRECT_IMAGE_BYTES as usize + 1)?;
            if bytes.len() > MAX_DIRECT_IMAGE_BYTES as usize {
                return Err(fault("TooLarge", "system image exceeds 8 MiB"));
            }
            if !zgui::runtime::probe_dynamic_image(&bytes) {
                return Err(fault(
                    "UnsupportedFormat",
                    "invalid or unsupported image header",
                ));
            }
            Ok(SystemCompleted::Image(Some(Arc::from(bytes))))
        });
        Ok(request)
    }

    fn save_system_thumbnail<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        require_cap(ctx, self.fs.system_caps.thumbnails, "thumbnails")?;
        let size = thumbnail_size(ctx, options)?;
        let source = get_prop(ctx, options, "png")?;
        let (dir, path) = self.parse_system_entry(ctx, options)?;
        let bytes = self.image_source_bytes(ctx, source)?;
        self.require_creation(ctx)?;
        let entry = self.scoped_entry(
            ctx,
            dir,
            path,
            FileMode::Read,
            &Arc::new(self.fs.active_system_roots()),
        )?;
        self.system_read(ctx, move |preview| {
            match preview {
                Some(fs) => fs.save_cached_thumbnail(&entry, size, &bytes),
                None => {
                    host_fs::save_cached_thumbnail(&entry.scope, &entry.relative_path, size, &bytes)
                }
            }?;
            Ok(SystemCompleted::Void)
        })
    }

    fn cached_system_thumbnail<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        require_cap(ctx, self.fs.system_caps.thumbnails, "thumbnails")?;
        let size = thumbnail_size(ctx, options)?;
        let entry = self.readable_system_entry(ctx, options)?;
        self.system_read(ctx, move |preview| {
            let bytes = match preview {
                Some(fs) => fs.thumbnail(&entry, size)?,
                None => match host_fs::cache_home() {
                    Some(cache) => {
                        host_fs::cached_thumbnail(&entry.scope, &entry.relative_path, size, &cache)?
                            .map(Arc::from)
                    }
                    None => None,
                },
            };
            Ok(SystemCompleted::Image(bytes))
        })
    }

    /// Only tokens minted from a trusted native gesture can replace a gesture.
    pub(crate) fn remember_external_activation(&self, token: &str) {
        if !self.fs.system_caps.open_external || token.is_empty() || token.len() > 4096 {
            return;
        }
        let mut tokens = self.fs.external_tokens.borrow_mut();
        if tokens.iter().any(|issued| issued == token) {
            return;
        }
        if tokens.len() == MAX_EXTERNAL_TOKENS {
            tokens.pop_front();
        }
        tokens.push_back(token.to_owned());
    }

    fn open_external<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        options: v8::Local<'s, v8::Object>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(ctx)?;
        require_cap(ctx, self.fs.system_caps.open_external, "openExternal")?;
        let token = optional_prop(ctx, options, "activationToken", |s, value| {
            read_bounded_utf8(s, value, 4096, "activation token")
        })?;
        if token
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.chars().any(char::is_control))
        {
            return Err(throw_type_error(ctx, "invalid activation token"));
        }
        if token.is_none() && !self.in_user_gesture() {
            return Err(throw_file_error(
                ctx,
                "E_CAPABILITY",
                "openExternal requires an active gesture or activation token",
            ));
        }
        let url = get_prop(ctx, options, "url")?;
        let target = if url.is_null_or_undefined() {
            ExternalTarget::Entry(self.entry_ref(
                ctx,
                options,
                FileMode::Read,
                &Arc::new(self.fs.active_system_roots()),
            )?)
        } else {
            let raw = read_bounded_utf8(ctx, url, 8192, "external URL")?;
            ExternalTarget::Url(host_fs::external_url(&raw).map_err(|error| throw(ctx, error))?)
        };
        if let Some(token) = &token {
            let mut tokens = self.fs.external_tokens.borrow_mut();
            let index = tokens
                .iter()
                .position(|issued| issued == token)
                .ok_or_else(|| {
                    throw_file_error(
                        ctx,
                        "E_CAPABILITY",
                        "activation token was not minted for this session or was already used",
                    )
                })?;
            tokens.remove(index);
        }
        self.system_read(ctx, move |preview| {
            let uri = match target {
                ExternalTarget::Url(url) => Ok(url),
                ExternalTarget::Entry(entry) => follow(preview, &entry, FileMode::Read)
                    .and_then(|path| host_fs::file_uri(&path)),
            };
            if preview.is_some() {
                return Ok(SystemCompleted::External {
                    uri,
                    token_present: token.is_some(),
                });
            }
            host_fs::launch_external(&uri?, token.as_deref())?;
            Ok(SystemCompleted::Void)
        })
    }

    // -------------------------------------------------------------------------
    // Cross-module entry points (DnD, clipboard, invocation, descriptor handoff)
    // -------------------------------------------------------------------------

    /// Reports directory MIME evidence without following a symlink or touching the host FS in preview.
    ///
    /// Queries the single unified `FixtureFs` tree in preview mode, recognizing directories seeded
    /// under either `services.files` or `services.systemFiles`.
    pub(crate) fn dropped_path_is_directory(&self, path: &Path) -> bool {
        match self.fs.fixture_fs() {
            Some(fs) => fs.is_dir_no_follow(path),
            None => std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()),
        }
    }

    /// Mints confined read-only workspace handles and scoped system entries for accepted drops.
    pub(crate) fn mint_dropped_handles<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        paths: &[PathBuf],
        action: zgui::platform::DragAction,
    ) -> JsResult<Option<DroppedEntries<'s>>> {
        let slots = MAX_WORKSPACE_HANDLES - self.fs.workspace_handles.borrow().len();
        let system_slots = MAX_SYSTEM_HANDLES - self.fs.system_roots.borrow().len();
        let mut system = Vec::new();
        let mut represented = 0;
        let mut handles = Vec::new();
        for raw_path in paths {
            let located = self.fs.locate_drop(raw_path);
            let legacy = located.as_ref().and_then(|(path, kind)| {
                let kind = match kind {
                    EntryKind::File => HandleKind::File,
                    EntryKind::Dir => HandleKind::Dir,
                    EntryKind::Symlink | EntryKind::Other => return None,
                };
                Some(OpenHandle {
                    kind,
                    path: path.to_str()?.to_owned(),
                    mode: FileMode::Read,
                    dropped: true,
                })
            });
            let root = located.and_then(|(path, kind)| self.fs.dropped_system_root(path, kind));
            if legacy.is_some() || root.is_some() {
                represented += 1;
            }
            if let Some(handle) = legacy {
                if handles.len() == slots {
                    return Ok(None);
                }
                handles.push(handle);
            }
            if let Some(entry) = root {
                if system.len() == system_slots {
                    return Ok(None);
                }
                system.push(entry);
            }
        }
        // A Move must never acknowledge a partial list: the source can discard its data
        // after receiving the compositor's successful finish.
        if represented == 0
            || (action == zgui::platform::DragAction::Move && represented != paths.len())
        {
            return Ok(None);
        }
        let files = v8::Array::new(s, 0);
        let directories = v8::Array::new(s, 0);
        let (mut file_index, mut directory_index) = (0, 0);
        for handle in handles {
            let (array, index) = match handle.kind {
                HandleKind::File => (files, &mut file_index),
                HandleKind::Dir => (directories, &mut directory_index),
            };
            let handle = self.register_workspace_handle(s, handle)?;
            set_array_index(s, array, *index, handle.into())?;
            *index += 1;
        }
        let system_entries = self.system_entries(s, system)?;
        Ok(Some(DroppedEntries {
            files,
            directories,
            system_entries,
        }))
    }

    pub(crate) fn system_drag_uris<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        entries: v8::Local<'s, v8::Array>,
        mode: FileMode,
    ) -> JsResult<Vec<u8>> {
        self.require_creation(s)?;
        self.fs.require_system_mode(s, mode)?;
        let roots = Arc::new(self.fs.active_system_roots());
        let uris = bounded_array(s, entries, |s, value| {
            let object = expect_object(s, value)?;
            let entry = self.entry_ref(s, object, mode, &roots)?;
            follow(self.fs.fixture_fs().map(Arc::as_ref), &entry, mode)
                .and_then(|path| host_fs::file_uri(&path))
                .map_err(|error| throw(s, error))
        })?;
        let bytes: usize = uris.iter().map(|uri| uri.len() + 2).sum();
        let mut payload = Vec::with_capacity(bytes);
        for uri in uris {
            payload.extend_from_slice(uri.as_bytes());
            payload.extend_from_slice(b"\r\n");
        }
        Ok(payload)
    }

    fn system_entries<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        roots: Vec<(Root, String)>,
    ) -> JsResult<v8::Local<'s, v8::Array>> {
        let entries = v8::Array::new(s, 0);
        for (index, (root, relative)) in (0_u32..).zip(roots) {
            let entry = v8::Object::new(s);
            let dir = self.system_handle(s, root)?;
            set_prop(s, entry, "dir", dir.into())?;
            set_string_prop(s, entry, "relativePath", &relative)?;
            set_array_index(s, entries, index, entry.into())?;
        }
        Ok(entries)
    }

    pub(in crate::work) fn redeem_system_paths<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        paths: &[PathBuf],
    ) -> JsResult<v8::Local<'s, v8::Array>> {
        let mut roots = Vec::new();
        if self.fs.allows_system_read() {
            let slots = MAX_SYSTEM_HANDLES - self.fs.system_roots.borrow().len();
            for path in paths {
                if let Some((path, kind)) = self.fs.locate_drop(path)
                    && let Some(root) = self.fs.dropped_system_root(path, kind)
                {
                    if roots.len() == slots {
                        return Err(throw_file_error(
                            s,
                            "E_LIMIT",
                            "too many open system directories",
                        ));
                    }
                    roots.push(root);
                }
            }
        }
        self.system_entries(s, roots)
    }

    pub(in crate::work) fn clipboard_system_paths<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        entries: v8::Local<'s, v8::Array>,
        mode: FileMode,
    ) -> JsResult<Vec<PathBuf>> {
        self.fs.require_system_mode(s, mode)?;
        let entries = parse_array(s, entries, 1, MAX_CLIPBOARD_ENTRIES, |s, value| {
            let entry = expect_object(s, value)?;
            self.parse_system_entry(s, entry)
        })?;
        self.require_creation(s)?;
        let roots = Arc::new(self.fs.active_system_roots());
        entries
            .into_iter()
            .map(|(dir, path)| {
                let entry = self.scoped_entry(s, dir, path, mode, &roots)?;
                match self.fs.fixture_fs() {
                    Some(fs) => fs.selection_path(&entry, mode),
                    None => entry.scope.selection_path(&entry.relative_path, mode),
                }
                .map_err(|error| throw(s, error))
            })
            .collect()
    }

    pub(in crate::work) fn parse_descriptor_source<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Value>,
        role: DescriptorRole,
    ) -> JsResult<DescriptorSource> {
        if role == DescriptorRole::RegularInput
            && let Some(id) = self.workspace_descriptor_id(s, value)?
        {
            return Ok(DescriptorSource::Workspace(id));
        }
        let entry = v8::Local::<v8::Object>::try_from(value)
            .map_err(|_| throw_type_error(s, "expected a descriptor source handle"))?;
        let (dir, path) = self.parse_system_entry(s, entry)?;
        Ok(DescriptorSource::System { dir, path })
    }

    /// Admit a typed batch of descriptors for `sendDescriptorHandoff` (socket SCM_RIGHTS or fixture).
    pub(in crate::work) fn open_socket_handoff(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        specs: Vec<(DescriptorSource, DescriptorRole)>,
    ) -> JsResult<HandoffBatch> {
        self.require_creation(s)?;
        let roots = OnceCell::new();
        if let Some(fs) = self.fs.fixture_fs() {
            let mut out = Vec::with_capacity(specs.len());
            for (source, role) in specs {
                let logical_path = self.fixture_descriptor_path(s, fs, source, role, &roots)?;
                out.push(LogicalDescriptor { role, logical_path });
            }
            Ok(HandoffBatch::Fixture(out))
        } else {
            let mut out = Vec::with_capacity(specs.len());
            for (source, role) in specs {
                let fd = self.live_descriptor_fd(s, source, role, &roots)?;
                let wire_role = match role {
                    DescriptorRole::RegularInput => HandoffDescriptorRole::RegularInput,
                    DescriptorRole::ArchiveDestinationDir => {
                        HandoffDescriptorRole::ArchiveDestinationDir
                    }
                };
                out.push((fd, wire_role));
            }
            Ok(HandoffBatch::Live(out))
        }
    }

    /// Admit a typed batch of regular-input descriptors for `spawnCommand({ fds })`.
    pub(in crate::work) fn open_command_input_fds(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        sources: Vec<DescriptorSource>,
    ) -> JsResult<CommandFdBatch> {
        self.require_creation(s)?;
        let roots = OnceCell::new();
        let role = DescriptorRole::RegularInput;
        if let Some(fs) = self.fs.fixture_fs() {
            let mut paths = Vec::with_capacity(sources.len());
            for source in sources {
                paths.push(self.fixture_descriptor_path(s, fs, source, role, &roots)?);
            }
            Ok(CommandFdBatch::Fixture(paths))
        } else {
            let mut fds = Vec::with_capacity(sources.len());
            for source in sources {
                fds.push(self.live_descriptor_fd(s, source, role, &roots)?);
            }
            Ok(CommandFdBatch::Live(fds))
        }
    }

    fn fixture_descriptor_path(
        &self,
        ctx: &mut v8::PinScope<'_, '_>,
        fs: &FixtureFs,
        source: DescriptorSource,
        role: DescriptorRole,
        roots: &OnceCell<Arc<Vec<Root>>>,
    ) -> JsResult<PathBuf> {
        match source {
            DescriptorSource::Workspace(id) => {
                let handle = self.lookup_workspace_handle(ctx, id)?;
                fs.stat_workspace(&handle.path)
                    .and_then(|stat| {
                        if stat.is_file {
                            Ok(PathBuf::from(handle.path))
                        } else {
                            Err(fault("InvalidPath", "expected a regular file"))
                        }
                    })
                    .map_err(|error| throw(ctx, error))
            }
            DescriptorSource::System { dir, path } => {
                let mode = match role {
                    DescriptorRole::RegularInput => FileMode::Read,
                    DescriptorRole::ArchiveDestinationDir => FileMode::ReadWrite,
                };
                let entry = self.scoped_entry(
                    ctx,
                    dir,
                    path,
                    mode,
                    roots.get_or_init(|| Arc::new(self.fs.active_system_roots())),
                )?;
                fs.descriptor_path(&entry, role)
                    .map_err(|error| throw(ctx, error))
            }
        }
    }

    fn live_descriptor_fd(
        &self,
        ctx: &mut v8::PinScope<'_, '_>,
        source: DescriptorSource,
        role: DescriptorRole,
        roots: &OnceCell<Arc<Vec<Root>>>,
    ) -> JsResult<std::os::fd::OwnedFd> {
        match source {
            DescriptorSource::Workspace(id) => {
                let handle = self.lookup_workspace_handle(ctx, id)?;
                open_workspace_regular_input(Path::new(&handle.path))
                    .map_err(|error| throw(ctx, error))
            }
            DescriptorSource::System { dir, path } => {
                let mode = match role {
                    DescriptorRole::RegularInput => FileMode::Read,
                    DescriptorRole::ArchiveDestinationDir => FileMode::ReadWrite,
                };
                let entry = self.scoped_entry(
                    ctx,
                    dir,
                    path,
                    mode,
                    roots.get_or_init(|| Arc::new(self.fs.active_system_roots())),
                )?;
                match role {
                    DescriptorRole::RegularInput => {
                        entry.scope.open_regular_input(&entry.relative_path)
                    }
                    DescriptorRole::ArchiveDestinationDir => entry
                        .scope
                        .open_archive_destination_dir(&entry.relative_path),
                }
                .map_err(|error| throw(ctx, error))
            }
        }
    }
}

fn read_bytes(
    preview: Option<&FixtureFs>,
    entry: &EntryRef,
    offset: u64,
    max: usize,
) -> Result<Vec<u8>, ServiceError> {
    match preview {
        Some(fs) => fs.read_file_bytes(entry, offset, max),
        None => entry
            .scope
            .read_file_bytes(&entry.relative_path, offset, max),
    }
}

fn read_integer<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: Option<v8::Local<'s, v8::Object>>,
    name: &str,
    default: u64,
    max: u64,
) -> JsResult<u64> {
    let Some(options) = options else {
        return Ok(default);
    };
    let value = get_prop(s, options, name)?;
    if value.is_undefined() {
        return Ok(default);
    }
    let number = v8::Local::<v8::Number>::try_from(value)
        .map_err(|_| throw_type_error(s, "expected an integer option"))?
        .value();
    if !(0.0..=max as f64).contains(&number) || number.fract() != 0.0 {
        return Err(throw_range_error(
            s,
            &format!("{name} must be an integer between 0 and {max}"),
        ));
    }
    Ok(number as u64)
}

fn thumbnail_size<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Object>,
) -> JsResult<ThumbnailSize> {
    let size = get_prop(s, options, "size")?;
    match optional_string(s, size)?.as_deref() {
        None | Some("normal") => Ok(ThumbnailSize::Normal),
        Some("large") => Ok(ThumbnailSize::Large),
        Some("x-large") => Ok(ThumbnailSize::XLarge),
        Some("xx-large") => Ok(ThumbnailSize::XxLarge),
        _ => Err(throw_type_error(s, "invalid thumbnail size")),
    }
}

fn follow(
    preview: Option<&FixtureFs>,
    entry: &EntryRef,
    mode: FileMode,
) -> Result<PathBuf, ServiceError> {
    match preview {
        Some(fs) => fs.follow(entry, mode),
        None if mode.can_write() => entry.scope.follow_for_move(&entry.relative_path),
        None => entry.scope.follow(&entry.relative_path),
    }
}

fn volumes(preview: Option<&FixtureFs>) -> Result<Vec<Volume>, ServiceError> {
    preview.map_or_else(host_fs::list_volumes, |fs| Ok(fs.volumes.clone()))
}

fn read_relative(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<String> {
    if value.is_undefined() {
        Ok(String::new())
    } else {
        read_bounded_utf8(s, value, 4096, "relative system path")
    }
}

fn bounded_array<'s, R>(
    s: &mut v8::PinScope<'s, '_>,
    array: v8::Local<'s, v8::Array>,
    item: impl FnMut(&mut v8::PinScope<'s, '_>, v8::Local<'s, v8::Value>) -> JsResult<R>,
) -> JsResult<Vec<R>> {
    parse_array(s, array, 1, MAX_ENTRIES_PER_JOB, item)
}

fn call_with_payload<'s>(
    s: &mut v8::PinScope<'s, '_>,
    callback: v8::Local<'s, v8::Function>,
    payload: &impl Serialize,
) -> JsResult<v8::Local<'s, v8::Value>> {
    let bytes =
        serde_json::to_vec(payload).map_err(|error| throw_type_error(s, &error.to_string()))?;
    let value = parse_json_bytes(s, &bytes)?;
    let recv = v8::undefined(s);
    callback
        .call(s, recv.into(), &[value])
        .ok_or(PendingException)
}

fn resolve_conflict<'s>(
    s: &mut v8::PinScope<'s, '_>,
    control: &Control,
    read: impl FnOnce(&mut v8::PinScope<'s, '_>) -> JsResult<Option<ConflictResolution>>,
) -> JsResult<()> {
    v8::tc_scope!(let tc, s);
    tc.set_capture_message(false);
    let result = read(tc);
    if tc.has_terminated() {
        control.resolve(ConflictResolution::CANCEL);
        tc.rethrow();
        return Err(PendingException);
    }
    match result {
        Ok(Some(decision)) => control.resolve(decision),
        Ok(None) => {} // The promise reactions own the reply.
        Err(err) => {
            control.resolve(ConflictResolution::CANCEL);
            if tc
                .exception()
                .is_some_and(|caught| is_array_buffer_quota_error(tc, caught))
                || tc.has_terminated()
            {
                tc.rethrow();
                return Err(PendingException);
            }
            if !tc.has_caught() {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn decision<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<ConflictResolution> {
    let Ok(object) = v8::Local::<v8::Object>::try_from(value) else {
        return Ok(ConflictResolution::CANCEL);
    };
    let action = get_prop(s, object, "action")?;
    let action = match optional_string(s, action)?.as_deref() {
        Some("overwrite") => ConflictAction::Overwrite,
        Some("skip") => ConflictAction::Skip,
        Some("autoRename") => ConflictAction::AutoRename,
        _ => return Ok(ConflictResolution::CANCEL),
    };
    Ok(ConflictResolution {
        action,
        apply_to_all: optional_prop(s, object, "applyToAll", expect_bool)?.unwrap_or(false),
    })
}

fn optional<'s, T>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    parse: impl FnOnce(&mut v8::PinScope<'s, '_>, v8::Local<'s, v8::Value>) -> JsResult<T>,
) -> JsResult<Option<T>> {
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        parse(s, value).map(Some)
    }
}

fn optional_prop<'s, T>(
    s: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
    name: &str,
    parse: impl FnOnce(&mut v8::PinScope<'s, '_>, v8::Local<'s, v8::Value>) -> JsResult<T>,
) -> JsResult<Option<T>> {
    let value = get_prop(s, object, name)?;
    optional(s, value, parse)
}

fn read_options<'s>(
    s: &mut v8::PinScope<'s, '_>,
    opts: Option<v8::Local<'s, v8::Object>>,
) -> JsResult<ReadOptions> {
    let mut options = ReadOptions::default();
    if let Some(opts) = opts {
        options.cursor = optional_prop(s, opts, "cursor", |s, value| {
            read_bounded_utf8(s, value, 64, "pagination cursor")
        })?;
        options.locale = optional_prop(s, opts, "locale", |s, value| {
            read_bounded_utf8(s, value, 128, "collation locale")
        })?;
        if let Some(size) = optional_prop(s, opts, "pageSize", expect_u32)? {
            options.page_size = size as usize;
        }
        if let Some(hidden) = optional_prop(s, opts, "includeHidden", expect_bool)? {
            options.include_hidden = hidden;
        }
        if let Some(first) = optional_prop(s, opts, "directoriesFirst", expect_bool)? {
            options.directories_first = first;
        }
        if let Some(numeric) = optional_prop(s, opts, "numericCollation", expect_bool)? {
            options.numeric_collation = numeric;
        }
        let sort_by = get_prop(s, opts, "sortBy")?;
        options.sort_by = match optional_string(s, sort_by)?.as_deref() {
            None | Some("name") => SortBy::Name,
            Some("size") => SortBy::Size,
            Some("modifiedMs") => SortBy::ModifiedMs,
            Some("kind") => SortBy::Kind,
            _ => return Err(throw_type_error(s, "invalid system directory sort key")),
        };
        let sort_direction = get_prop(s, opts, "sortDirection")?;
        options.sort_direction = match optional_string(s, sort_direction)?.as_deref() {
            None | Some("asc") => SortDirection::Asc,
            Some("desc") => SortDirection::Desc,
            _ => {
                return Err(throw_type_error(
                    s,
                    "invalid system directory sort direction",
                ));
            }
        };
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::coordinator::tests::mounted_work;
    use host_services::fs::Conflict;
    use js_runtime::{DiagnosticKind, JsRuntime};
    use std::{sync::mpsc, thread};

    #[test]
    fn request_and_job_admission_errors_refund_only_the_failed_reservation() {
        js_runtime::ensure_v8_initialized();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let hs, &mut isolate);
        let context = v8::Context::new(hs, Default::default());
        let s = &mut v8::ContextScope::new(hs, context);
        let pool = ImagePool::Direct;
        let bytes = crate::work::MAX_DIRECT_BYTES_PER_SESSION as usize / 2;
        for job in [false, true] {
            // Exhausted IDs fail before insertion. With no callback arena, cancel
            // function creation fails after insertion even though a resolver exists.
            for (next_id, message) in [
                (u64::MAX, "promise slot identifiers exhausted"),
                (1, "native callback arena is unavailable"),
            ] {
                let work = mounted_work(next_id);
                assert!(work.images.try_reserve(pool, bytes));
                v8::tc_scope!(let tc, s);
                assert!(
                    work.system_request_reserved(tc, None, job, Some((pool, bytes)))
                        .is_err()
                );
                let caught = v8::Local::<v8::Object>::try_from(tc.exception().unwrap()).unwrap();
                let actual = get_prop(tc, caught, "message").unwrap();
                let expected = alloc_string(tc, message).unwrap();
                assert!(actual.strict_equals(expected.into()));
                assert!(work.images.can_admit(pool, bytes));
                assert!(!work.images.can_admit(pool, bytes + 1));
            }
        }
    }

    #[test]
    fn conflict_errors_release_the_worker_and_preserve_fatal_exceptions() {
        let mut runtime = JsRuntime::new(Default::default()).unwrap();
        let over_limit = runtime.array_buffer_limit_bytes() + 1;
        runtime
            .evaluate_script(&format!(
                "globalThis.quota = () => new ArrayBuffer({over_limit}); \
                 globalThis.loopForever = () => {{ while (true) {{}} }}; 'ready'"
            ))
            .unwrap();
        let deadline = Duration::from_secs(5);
        for failure in ["ordinary", "missing", "quota", "loopForever"] {
            let control = Arc::new(Control::default());
            let worker_control = Arc::clone(&control);
            let (events, event) = mpsc::sync_channel(1);
            let (answers, answer) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
                let conflict = Conflict {
                    source_path: "old.txt".into(),
                    destination_path: "new.txt".into(),
                };
                let resolution = worker_control.ask(conflict, 1, &events, &wake, None);
                answers.send(resolution).unwrap();
            });
            event.recv_timeout(deadline).unwrap();
            let result = runtime.with_context(|s| {
                resolve_conflict(s, &control, |tc| {
                    match failure {
                        "ordinary" => return Err(throw_type_error(tc, "invalid decision")),
                        "missing" => return Err(PendingException),
                        _ => {}
                    }
                    let global = tc.get_current_context().global(tc);
                    let decide = get_prop(tc, global, failure)?;
                    let decide = expect_function(tc, decide)?;
                    if failure == "loopForever" {
                        tc.terminate_execution();
                    }
                    let recv = v8::undefined(tc);
                    decide.call(tc, recv.into(), &[]).ok_or(PendingException)?;
                    Ok(None)
                })
            });
            let resolution = answer.recv_timeout(deadline);
            control.cancel();
            worker.join().unwrap();
            assert_eq!(resolution.unwrap().action, ConflictAction::Cancel);
            match failure {
                "ordinary" => result.unwrap(),
                "missing" => assert_eq!(
                    result.unwrap_err().message,
                    "V8 returned no result and no exception"
                ),
                "quota" => {
                    let diag = result.unwrap_err();
                    assert_eq!(diag.kind, DiagnosticKind::Engine);
                    assert_eq!(
                        diag.message,
                        "out of memory: ArrayBuffer allocation limit exceeded"
                    );
                }
                _ => assert_eq!(result.unwrap_err().kind, DiagnosticKind::Interrupted),
            }
        }
    }
}
