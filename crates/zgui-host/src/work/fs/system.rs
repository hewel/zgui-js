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
use rquickjs::{
    Array, Class, Ctx, Exception, Function, IntoJs, JsLifetime, Object, Persistent, Value,
    class::Trace,
    function::{Func, Opt, This},
};
use serde::Serialize;

use super::{
    CommandFdBatch, DescriptorSource, DroppedEntries, FsEvent, HandoffBatch, MAX_SYSTEM_HANDLES,
    MAX_SYSTEM_JOBS, MAX_SYSTEM_OPERATIONS, MAX_SYSTEM_WATCHERS, MAX_WORKSPACE_HANDLES, OpenHandle,
    PendingSystem, SystemCompleted, SystemDirId, SystemDirectoryWatch, SystemOutcome, VolumeWatch,
    worker::Control,
    workspace::{
        parse_array, parse_dialog_options, parse_watch_options, read_bounded_utf8, throw_file_error,
    },
};
use crate::{
    assets::fixture::LogicalDescriptor,
    work::{
        MAX_DIRECT_IMAGE_BYTES, Work,
        coordinator::{ClockTag, ImageCommit, ImagePool, Settled, SlotSpec},
        data_property, owner,
    },
};

const MAX_ENTRIES_PER_JOB: u32 = 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
const MAX_EXTERNAL_TOKENS: usize = 32;
const DEFAULT_SYSTEM_BYTE_READ: usize = 4 * 1024 * 1024;
const MAX_CLIPBOARD_ENTRIES: u32 = 4096;

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct SystemDirBrand {
    #[qjs(skip_trace)]
    id: SystemDirId,
    #[qjs(skip_trace)]
    generation: u64,
}

type JobCallbacks<'js> = (Option<Function<'js>>, Option<Function<'js>>);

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

fn throw(ctx: &Ctx<'_>, error: ServiceError) -> rquickjs::Error {
    throw_file_error(ctx, error.code, &error.message)
}

pub(super) fn require_cap(ctx: &Ctx<'_>, allowed: bool, capability: &str) -> rquickjs::Result<()> {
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
    pub(super) fn install_system_fs<'js>(
        self: &Rc<Self>,
        services: &Object<'js>,
    ) -> rquickjs::Result<()> {
        let weak = Rc::downgrade(self);
        services.prop(
            "openSystemDirectory",
            data_property(Func::from(move |ctx: Ctx<'js>, path: Value<'js>| {
                owner(&weak, &ctx)?.open_system_directory(&ctx, path)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "openSystemDirectoryDialog",
            data_property(Func::from(move |ctx: Ctx<'js>, opt: Opt<Value<'js>>| {
                owner(&weak, &ctx)?.system_directory_dialog(&ctx, opt.0)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "openDroppedSystemDirectory",
            data_property(Func::from(move |ctx: Ctx<'js>, handle: Value<'js>| {
                let work = owner(&weak, &ctx)?;
                work.require_creation(&ctx)?;
                work.fs.require_system_mode(&ctx, FileMode::Read)?;
                let path = work.dropped_directory_path(&ctx, handle)?;
                let dir = work
                    .fs
                    .reopen_system(path.into(), FileMode::Read)
                    .map_err(|error| throw(&ctx, error))?
                    .with_user_authorization();
                work.system_handle(&ctx, dir)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "persistSystemGrant",
            data_property(Func::from(move |ctx: Ctx<'js>, handle: Value<'js>| {
                owner(&weak, &ctx)?.persist_system_grant(&ctx, handle)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "restoreSystemGrant",
            data_property(Func::from(move |ctx: Ctx<'js>, token: Value<'js>| {
                owner(&weak, &ctx)?.restore_system_grant(&ctx, token)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "startFileJob",
            data_property(Func::from(
                move |ctx: Ctx<'js>, spec: Object<'js>, opts: Opt<Option<Object<'js>>>| {
                    owner(&weak, &ctx)?.start_file_job(&ctx, spec, opts.0.flatten())
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "listVolumes",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                let work = owner(&weak, &ctx)?;
                require_cap(&ctx, work.fs.system_caps.volumes, "volumes")?;
                work.system_read(&ctx, |preview| json(&volumes(preview)?))
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "watchVolumes",
            data_property(Func::from(move |ctx: Ctx<'js>, callback: Function<'js>| {
                owner(&weak, &ctx)?.watch_system_volumes(&ctx, callback)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "readSystemFileText",
            data_property(Func::from(
                move |ctx: Ctx<'js>, entry: Object<'js>, opt: Opt<Option<Object<'js>>>| {
                    owner(&weak, &ctx)?.system_file_text(&ctx, entry, opt.0.flatten())
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "readSystemFileBytes",
            data_property(Func::from(
                move |ctx: Ctx<'js>, entry: Object<'js>, opt: Opt<Option<Object<'js>>>| {
                    owner(&weak, &ctx)?.system_file_bytes(&ctx, entry, opt.0.flatten())
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "registerSystemImage",
            data_property(Func::from(move |ctx: Ctx<'js>, entry: Object<'js>| {
                owner(&weak, &ctx)?.register_system_image(&ctx, entry)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "saveCachedThumbnail",
            data_property(Func::from(move |ctx: Ctx<'js>, options: Object<'js>| {
                owner(&weak, &ctx)?.save_system_thumbnail(&ctx, options)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "watchSystemDirectory",
            data_property(Func::from(
                move |ctx: Ctx<'js>,
                      dir: Value<'js>,
                      options: Value<'js>,
                      callback: Function<'js>| {
                    owner(&weak, &ctx)?.watch_system_directory(&ctx, dir, options, callback)
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "loadCachedThumbnail",
            data_property(Func::from(move |ctx: Ctx<'js>, options: Object<'js>| {
                owner(&weak, &ctx)?.cached_system_thumbnail(&ctx, options)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "openExternal",
            data_property(Func::from(move |ctx: Ctx<'js>, options: Object<'js>| {
                owner(&weak, &ctx)?.open_external(&ctx, options)
            })),
        )
    }

    pub(super) fn settle_system_event<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        event: FsEvent,
    ) -> rquickjs::Result<()> {
        match event {
            FsEvent::SystemDone(id, result) => {
                let Some(pending) = self.fs.system_pending.borrow_mut().remove(&id) else {
                    return Ok(());
                };
                self.settle_slot_with(ctx, pending.slot, |work, ctx, commit| {
                    match result.and_then(|value| {
                        if pending.control.cancelled() && !pending.job {
                            Err(cancelled())
                        } else {
                            Ok(value)
                        }
                    }) {
                        Ok(value) => work.system_value(ctx, commit, value),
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
                    .and_then(|request| request.on_progress.clone());
                if let Some(callback) = callback {
                    callback
                        .restore(ctx)?
                        .call::<_, ()>((serialize(ctx, &progress)?,))?;
                }
                Ok(())
            }
            FsEvent::SystemConflict(id, conflict) => {
                let Some((control, callback)) = self
                    .fs
                    .system_pending
                    .borrow()
                    .get(&id)
                    .and_then(|request| {
                        (!request.control.cancelled())
                            .then(|| (request.control.clone(), request.on_conflict.clone()))
                    })
                else {
                    return Ok(());
                };
                let result = (|| {
                    let Some(callback) = callback else {
                        control.resolve(ConflictResolution::CANCEL);
                        return Ok(());
                    };
                    let value: Value =
                        callback.restore(ctx)?.call((serialize(ctx, &conflict)?,))?;
                    if let Some(promise) = value.as_promise() {
                        let success_control = Arc::downgrade(&control);
                        let settle = Function::new(ctx.clone(), move |value: Value<'js>| {
                            if let Some(control) = success_control.upgrade() {
                                control.resolve(decision(&value));
                            }
                        })?;
                        let error_control = Arc::downgrade(&control);
                        let reject = Function::new(ctx.clone(), move || {
                            if let Some(control) = error_control.upgrade() {
                                control.resolve(ConflictResolution::CANCEL);
                            }
                        })?;
                        let then = promise.then()?;
                        then.call::<_, ()>((This(promise.clone()), settle, reject))?;
                    } else {
                        control.resolve(decision(&value));
                    }
                    Ok::<(), rquickjs::Error>(())
                })();
                if let Err(error) = result {
                    control.resolve(ConflictResolution::CANCEL);
                    if error.is_exception() {
                        let _ = ctx.catch();
                    } else {
                        return Err(error);
                    }
                }
                Ok(())
            }
            FsEvent::SystemVolumes(id, volumes) => {
                let callback = self
                    .fs
                    .volume_watches
                    .borrow()
                    .get(&id)
                    .map(|watch| watch.callback.clone());
                if let Some(callback) = callback {
                    callback
                        .restore(ctx)?
                        .call::<_, ()>((serialize(ctx, &volumes)?,))?;
                }
                Ok(())
            }
            FsEvent::SystemDirectory(id, batch) => {
                let callback = {
                    let mut watches = self.fs.system_dir_watches.borrow_mut();
                    if batch.invalidated {
                        watches.remove(&id).map(|watch| watch.callback)
                    } else {
                        watches.get(&id).map(|watch| watch.callback.clone())
                    }
                };
                if let Some(callback) = callback {
                    callback
                        .restore(ctx)?
                        .call::<_, ()>((serialize(ctx, &batch)?,))?;
                }
                Ok(())
            }
            FsEvent::WorkspaceDone { .. } | FsEvent::WorkspaceWatch { .. } => {
                unreachable!("workspace events routed before settle_system_event")
            }
        }
    }

    fn system_value<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        commit: &mut ImageCommit<'_>,
        value: SystemCompleted,
    ) -> rquickjs::Result<Settled<'js>> {
        match value {
            SystemCompleted::Void => Ok(Settled::Resolve(().into_js(ctx)?)),
            SystemCompleted::Json(bytes) => {
                Ok(Settled::Resolve(js_runtime::parse_json_bytes(ctx, &bytes)?))
            }
            SystemCompleted::Text(text) => Ok(Settled::Resolve(
                js_runtime::alloc_string(ctx, &text)?.into_value(),
            )),
            SystemCompleted::Bytes(bytes) => Ok(Settled::Resolve(
                js_runtime::alloc_bytes(ctx, &bytes)?.into_value(),
            )),
            SystemCompleted::Directory(Some(root)) => Ok(Settled::Resolve(
                self.system_handle(ctx, root)?.into_value(),
            )),
            SystemCompleted::Directory(None) | SystemCompleted::Image(None) => {
                Ok(Settled::Resolve(Value::new_null(ctx.clone())))
            }
            SystemCompleted::Image(Some(bytes)) => {
                u32::try_from(bytes.len())
                    .ok()
                    .filter(|len| *len <= MAX_DIRECT_IMAGE_BYTES)
                    .ok_or_else(|| {
                        Exception::throw_range(ctx, "thumbnail exceeds the direct image limit")
                    })?;
                Ok(Settled::Resolve(
                    self.lease_committed_image(ctx, commit, bytes)?.into_value(),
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
                    Ok(_) => Ok(Settled::Resolve(().into_js(ctx)?)),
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
                    Ok(token) => Ok(Settled::Resolve(token.into_js(ctx)?)),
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
                    Ok(root) => Ok(Settled::Resolve(
                        self.system_handle(ctx, root)?.into_value(),
                    )),
                    Err(error) => Ok(Settled::Reject {
                        code: error.code,
                        message: error.message,
                    }),
                }
            }
        }
    }

    fn system_request<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        callbacks: Option<JobCallbacks<'js>>,
        job: bool,
    ) -> rquickjs::Result<(u64, Arc<Control>, Object<'js>)> {
        self.system_request_reserved(ctx, callbacks, job, None)
    }

    fn system_request_reserved<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        callbacks: Option<JobCallbacks<'js>>,
        job: bool,
        reservation: Option<(ImagePool, usize)>,
    ) -> rquickjs::Result<(u64, Arc<Control>, Object<'js>)> {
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
                return Err(Exception::throw_range(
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
                let request = Object::new(ctx.clone())?;
                request.prop("promise", data_property(promise))?;
                let weak = Rc::downgrade(self);
                request.prop(
                    "cancel",
                    data_property(Func::from(move || {
                        if let Some(work) = weak.upgrade()
                            && let Some(pending) = work.fs.system_pending.borrow().get(&id)
                        {
                            pending.control.cancel();
                        }
                    })),
                )?;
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
            match self.admit_slot_request(ctx, spec, "system files request cancelled") {
                Ok((slot, _, request)) => (slot, request),
                Err(err) => {
                    if let Some((pool, bytes)) = reservation {
                        self.images.refund_reservation(pool, bytes);
                    }
                    return Err(err);
                }
            }
        };

        self.fs.system_pending.borrow_mut().insert(
            id,
            PendingSystem {
                slot,
                on_progress: on_progress.map(|cb| Persistent::save(ctx, cb)),
                on_conflict: on_conflict.map(|cb| Persistent::save(ctx, cb)),
                control: control.clone(),
                job,
            },
        );
        Ok((id, control, request))
    }

    fn system_read<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        run: impl FnOnce(Option<&FixtureFs>) -> SystemOutcome + Send + 'static,
    ) -> rquickjs::Result<Object<'js>> {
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

    fn system_handle<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        root: Root,
    ) -> rquickjs::Result<Object<'js>> {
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
        let handle = Class::instance(
            ctx.clone(),
            SystemDirBrand {
                id,
                generation: self.generation,
            },
        )?
        .into_js(ctx)?
        .into_object()
        .expect("native system directory class is an object");
        handle.prop("kind", data_property("system-dir"))?;
        handle.prop("name", data_property(name.as_ref()))?;
        handle.prop("mode", data_property(root.mode().as_str()))?;
        let weak = Rc::downgrade(self);
        handle.prop(
            "close",
            data_property(Func::from(move || {
                if let Some(work) = weak.upgrade() {
                    work.fs.close_system_root(id);
                }
            })),
        )?;
        let weak = Rc::downgrade(self);
        handle.prop(
            "lstat",
            data_property(Func::from(move |ctx: Ctx<'js>, rel: Opt<Value<'js>>| {
                let work = owner(&weak, &ctx)?;
                let scope = work.fs.system_scope(
                    &ctx,
                    id,
                    FileMode::Read,
                    Arc::new(work.fs.active_system_roots()),
                )?;
                let entry = EntryRef::new(scope, read_relative(&ctx, rel.0)?);
                work.system_read(&ctx, move |preview| {
                    let entry = match preview {
                        Some(fs) => fs.lstat(&entry),
                        None => entry.scope.lstat(&entry.relative_path),
                    }?;
                    json(&entry)
                })
            })),
        )?;
        let weak = Rc::downgrade(self);
        handle.prop(
            "readDir",
            data_property(Func::from(
                move |ctx: Ctx<'js>, rel: Opt<Value<'js>>, opts: Opt<Option<Object<'js>>>| {
                    let work = owner(&weak, &ctx)?;
                    let scope = work.fs.system_scope(
                        &ctx,
                        id,
                        FileMode::Read,
                        Arc::new(work.fs.active_system_roots()),
                    )?;
                    let entry = EntryRef::new(scope, read_relative(&ctx, rel.0)?);
                    let options = read_options(&ctx, opts.0.flatten())?;
                    let locale = work.locale.clone();
                    work.system_read(&ctx, move |preview| {
                        let page = match preview {
                            Some(fs) => fs.read_dir(&entry, &options, &locale),
                            None => entry
                                .scope
                                .read_dir(&entry.relative_path, &options, &locale),
                        }?;
                        json(&page)
                    })
                },
            )),
        )?;
        self.fs.system_roots.borrow_mut().insert(id, root);
        Ok(handle)
    }

    fn system_handle_id(&self, ctx: &Ctx<'_>, value: Value<'_>) -> rquickjs::Result<SystemDirId> {
        let brand = Class::<SystemDirBrand>::from_value(&value)
            .map_err(|_| Exception::throw_type(ctx, "invalid or forged SystemDirHandle"))?;
        let brand = brand.borrow();
        if brand.generation != self.generation {
            return Err(throw_file_error(
                ctx,
                "InvalidState",
                "system directory belongs to another session",
            ));
        }
        Ok(brand.id)
    }

    fn parse_system_entry(
        &self,
        ctx: &Ctx<'_>,
        value: &Object<'_>,
    ) -> rquickjs::Result<(SystemDirId, String)> {
        let path = read_relative(ctx, value.get("relativePath")?)?;
        let dir = self.system_handle_id(ctx, value.get("dir")?)?;
        Ok((dir, path))
    }

    fn scoped_entry(
        &self,
        ctx: &Ctx<'_>,
        dir: SystemDirId,
        path: String,
        mode: FileMode,
        roots: &Arc<Vec<Root>>,
    ) -> rquickjs::Result<EntryRef> {
        let scope = self.fs.system_scope(ctx, dir, mode, roots.clone())?;
        Ok(EntryRef::new(scope, path))
    }

    fn entry_ref(
        &self,
        ctx: &Ctx<'_>,
        value: &Object<'_>,
        mode: FileMode,
        roots: &Arc<Vec<Root>>,
    ) -> rquickjs::Result<EntryRef> {
        let (dir, path) = self.parse_system_entry(ctx, value)?;
        self.scoped_entry(ctx, dir, path, mode, roots)
    }

    fn open_system_directory<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        path: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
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

    fn system_directory_dialog<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        opts: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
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

    fn persist_system_grant<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        value: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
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

    fn restore_system_grant<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        token: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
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

    fn start_file_job<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        spec: Object<'js>,
        callbacks: Option<Object<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;
        self.fs.require_system_mode(ctx, FileMode::Read)?;
        let method =
            read_bounded_utf8(ctx, spec.get("operation")?, 32, "system file job operation")?;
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
        let callbacks = callbacks
            .map(|options| {
                Ok::<_, rquickjs::Error>((options.get("onProgress")?, options.get("onConflict")?))
            })
            .transpose()?;
        let roots = Arc::new(self.fs.active_system_roots());
        let entry = |key| self.entry_ref(ctx, &spec.get::<_, Object>(key)?, write, &roots);
        let entries = |key, mode| {
            let array: Array = spec.get(key)?;
            bounded_array(ctx, &array, |item| self.entry_ref(ctx, &item, mode, &roots))
        };
        let job = match method.as_str() {
            "copy" => Job::Copy {
                sources: entries("sources", read)?,
                destination: entry("destination")?,
            },
            "move" => Job::Move {
                sources: entries("sources", write)?,
                destination: entry("destination")?,
            },
            "trash" => Job::Trash {
                entries: entries("entries", write)?,
            },
            "listTrash" => Job::ListTrash {
                roots: (*roots).clone(),
            },
            "restoreFromTrash" => Job::RestoreFromTrash {
                ids: bounded_array(ctx, &spec.get("ids")?, |value| {
                    read_bounded_utf8(ctx, value, 256, "Trash entry ID")
                })?,
                roots: (*roots).clone(),
            },
            "removePermanent" => Job::RemovePermanent {
                entries: entries("entries", write)?,
                recursive: spec.get::<_, Option<bool>>("recursive")?.unwrap_or(false),
            },
            "mkdir" => Job::Mkdir {
                entry: entry("entry")?,
            },
            "createSymlink" => Job::CreateSymlink {
                entry: entry("entry")?,
                target: read_bounded_utf8(ctx, spec.get("target")?, 4096, "symlink target")?,
            },
            "setPermissions" => Job::SetPermissions {
                entry: entry("entry")?,
                mode: spec.get("mode")?,
            },
            "rename" => {
                let items = bounded_array(ctx, &spec.get("items")?, |item: Object| {
                    Ok(RenameItem {
                        source_name: read_bounded_utf8(
                            ctx,
                            item.get("sourceName")?,
                            1024,
                            "rename source name",
                        )?,
                        destination_name: read_bounded_utf8(
                            ctx,
                            item.get("destinationName")?,
                            1024,
                            "rename destination name",
                        )?,
                    })
                })?;
                Job::Rename {
                    directory: entry("directory")?,
                    items,
                }
            }
            _ => {
                return Err(Exception::throw_type(
                    ctx,
                    "unknown system file job operation",
                ));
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

    fn watch_system_volumes<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        callback: Function<'js>,
    ) -> rquickjs::Result<Function<'js>> {
        self.require_creation(ctx)?;
        require_cap(ctx, self.fs.system_caps.volumes, "volumes")?;
        self.fs.reap();
        if self.fs.system_watch_count() >= MAX_SYSTEM_WATCHERS {
            return Err(throw_file_error(ctx, "E_LIMIT", "too many volume watches"));
        }
        let id = self.fs.next_internal_id();
        let control = Arc::new(Control::default());
        let weak = Rc::downgrade(self);
        let stop = Function::new(ctx.clone(), move || {
            if let Some(work) = weak.upgrade()
                && let Some(watch) = work.fs.volume_watches.borrow_mut().remove(&id)
            {
                watch.control.cancel();
            }
        })?;
        if let Some(preview) = self.fs.fixture_fs() {
            self.fs
                .push_ready(FsEvent::SystemVolumes(id, preview.volumes.clone()), &self.wake);
            self.fs.volume_watches.borrow_mut().insert(
                id,
                VolumeWatch {
                    callback: Persistent::save(ctx, callback),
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
                callback: Persistent::save(ctx, callback),
                control,
            },
        );
        Ok(stop)
    }

    fn watch_system_directory<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        dir: Value<'js>,
        options: Value<'js>,
        callback: Function<'js>,
    ) -> rquickjs::Result<Function<'js>> {
        let (recursive, debounce) = parse_watch_options(ctx, options)?;
        if recursive {
            return Err(Exception::throw_type(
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
        let stop = Function::new(ctx.clone(), move || {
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
                callback: Persistent::save(ctx, callback),
                watcher,
            },
        );
        Ok(stop)
    }

    fn readable_system_entry(
        &self,
        ctx: &Ctx<'_>,
        entry: &Object<'_>,
    ) -> rquickjs::Result<EntryRef> {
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

    fn system_file_text<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        entry: Object<'js>,
        options: Option<Object<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let max = read_integer(
            ctx,
            options.as_ref(),
            "maxBytes",
            MAX_READ_BYTES as u64,
            MAX_READ_BYTES as u64,
        )? as usize;
        let entry = self.readable_system_entry(ctx, &entry)?;
        self.system_read(ctx, move |preview| {
            let text = match preview {
                Some(fs) => fs.read_file_text(&entry, max),
                None => entry.scope.read_file_text(&entry.relative_path, max),
            }?;
            Ok(SystemCompleted::Text(text))
        })
    }

    fn system_file_bytes<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        entry: Object<'js>,
        options: Option<Object<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let offset = read_integer(ctx, options.as_ref(), "offset", 0, (1 << 53) - 1)?;
        let max = read_integer(
            ctx,
            options.as_ref(),
            "maxBytes",
            DEFAULT_SYSTEM_BYTE_READ as u64,
            MAX_READ_BYTES as u64,
        )? as usize;
        let entry = self.readable_system_entry(ctx, &entry)?;
        self.system_read(ctx, move |preview| {
            read_bytes(preview, &entry, offset, max).map(SystemCompleted::Bytes)
        })
    }

    fn register_system_image<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        entry: Object<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let entry = self.readable_system_entry(ctx, &entry)?;
        if !self
            .images
            .can_admit(ImagePool::Direct, MAX_DIRECT_IMAGE_BYTES as usize)
        {
            return Err(Exception::throw_range(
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

    fn save_system_thumbnail<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        options: Object<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        require_cap(ctx, self.fs.system_caps.thumbnails, "thumbnails")?;
        let size = thumbnail_size(ctx, &options)?;
        let source = options.get("png")?;
        let (dir, path) = self.parse_system_entry(ctx, &options)?;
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

    fn cached_system_thumbnail<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        options: Object<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        require_cap(ctx, self.fs.system_caps.thumbnails, "thumbnails")?;
        let size = thumbnail_size(ctx, &options)?;
        let entry = self.readable_system_entry(ctx, &options)?;
        self.system_read(ctx, move |preview| {
            let bytes = match preview {
                Some(fs) => fs.thumbnail(&entry, size)?,
                None => match host_fs::cache_home() {
                    Some(cache) => host_fs::cached_thumbnail(
                        &entry.scope,
                        &entry.relative_path,
                        size,
                        &cache,
                    )?
                    .map(Arc::from),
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

    fn open_external<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        options: Object<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;
        require_cap(ctx, self.fs.system_caps.open_external, "openExternal")?;
        let token = options
            .get::<_, Option<Value>>("activationToken")?
            .map(|v| read_bounded_utf8(ctx, v, 4096, "activation token"))
            .transpose()?;
        if token
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.chars().any(char::is_control))
        {
            return Err(Exception::throw_type(ctx, "invalid activation token"));
        }
        if token.is_none() && !self.in_user_gesture() {
            return Err(throw_file_error(
                ctx,
                "E_CAPABILITY",
                "openExternal requires an active gesture or activation token",
            ));
        }
        let url = options
            .get::<_, Option<Value>>("url")?
            .filter(|url| !url.is_undefined());
        let target = match url {
            Some(value) => {
                let raw = read_bounded_utf8(ctx, value, 8192, "external URL")?;
                ExternalTarget::Url(host_fs::external_url(&raw).map_err(|error| throw(ctx, error))?)
            }
            None => ExternalTarget::Entry(self.entry_ref(
                ctx,
                &options,
                FileMode::Read,
                &Arc::new(self.fs.active_system_roots()),
            )?),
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
                ExternalTarget::Entry(entry) => {
                    follow(preview, &entry, FileMode::Read).and_then(|path| host_fs::file_uri(&path))
                }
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
    pub(crate) fn mint_dropped_handles<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        paths: &[PathBuf],
        action: zgui::platform::DragAction,
    ) -> rquickjs::Result<Option<DroppedEntries<'js>>> {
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
        let files = Array::new(ctx.clone())?;
        let directories = Array::new(ctx.clone())?;
        let (mut file_index, mut directory_index) = (0, 0);
        for handle in handles {
            let (array, index) = match handle.kind {
                HandleKind::File => (&files, &mut file_index),
                HandleKind::Dir => (&directories, &mut directory_index),
            };
            array.set(*index, self.register_workspace_handle(ctx, handle)?)?;
            *index += 1;
        }
        let system_entries = self.system_entries(ctx, system)?;
        Ok(Some(DroppedEntries {
            files,
            directories,
            system_entries,
        }))
    }

    pub(crate) fn system_drag_uris<'js>(
        &self,
        ctx: &Ctx<'js>,
        entries: Array<'js>,
        mode: FileMode,
    ) -> rquickjs::Result<Vec<u8>> {
        self.require_creation(ctx)?;
        self.fs.require_system_mode(ctx, mode)?;
        let roots = Arc::new(self.fs.active_system_roots());
        let uris = bounded_array(ctx, &entries, |object| {
            let entry = self.entry_ref(ctx, &object, mode, &roots)?;
            follow(self.fs.fixture_fs().map(Arc::as_ref), &entry, mode)
                .and_then(|path| host_fs::file_uri(&path))
                .map_err(|error| throw(ctx, error))
        })?;
        let bytes: usize = uris.iter().map(|uri| uri.len() + 2).sum();
        let mut payload = Vec::with_capacity(bytes);
        for uri in uris {
            payload.extend_from_slice(uri.as_bytes());
            payload.extend_from_slice(b"\r\n");
        }
        Ok(payload)
    }

    pub(super) fn system_entries<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        roots: Vec<(Root, String)>,
    ) -> rquickjs::Result<Array<'js>> {
        let entries = Array::new(ctx.clone())?;
        for (index, (root, relative)) in (0_u32..).zip(roots) {
            let entry = Object::new(ctx.clone())?;
            entry.prop("dir", data_property(self.system_handle(ctx, root)?))?;
            entry.prop("relativePath", data_property(relative))?;
            entries.as_object().prop(index, data_property(entry))?;
        }
        Ok(entries)
    }

    pub(in crate::work) fn redeem_system_paths<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        paths: &[PathBuf],
    ) -> rquickjs::Result<Array<'js>> {
        let mut roots = Vec::new();
        if self.fs.allows_system_read() {
            let slots = MAX_SYSTEM_HANDLES - self.fs.system_roots.borrow().len();
            for path in paths {
                if let Some((path, kind)) = self.fs.locate_drop(path)
                    && let Some(root) = self.fs.dropped_system_root(path, kind)
                {
                    if roots.len() == slots {
                        return Err(throw_file_error(
                            ctx,
                            "E_LIMIT",
                            "too many open system directories",
                        ));
                    }
                    roots.push(root);
                }
            }
        }
        self.system_entries(ctx, roots)
    }

    pub(in crate::work) fn clipboard_system_paths<'js>(
        &self,
        ctx: &Ctx<'js>,
        entries: Array<'js>,
        mode: FileMode,
    ) -> rquickjs::Result<Vec<PathBuf>> {
        self.fs.require_system_mode(ctx, mode)?;
        let entries = parse_array(ctx, &entries, 1, MAX_CLIPBOARD_ENTRIES, |entry: Object| {
            self.parse_system_entry(ctx, &entry)
        })?;
        self.require_creation(ctx)?;
        let roots = Arc::new(self.fs.active_system_roots());
        entries
            .into_iter()
            .map(|(dir, path)| {
                let entry = self.scoped_entry(ctx, dir, path, mode, &roots)?;
                match self.fs.fixture_fs() {
                    Some(fs) => fs.selection_path(&entry, mode),
                    None => entry.scope.selection_path(&entry.relative_path, mode),
                }
                .map_err(|error| throw(ctx, error))
            })
            .collect()
    }

    pub(in crate::work) fn parse_descriptor_source(
        &self,
        ctx: &Ctx<'_>,
        value: Value<'_>,
        role: DescriptorRole,
    ) -> rquickjs::Result<DescriptorSource> {
        if role == DescriptorRole::RegularInput
            && let Some(id) = self.workspace_descriptor_id(ctx, &value)?
        {
            return Ok(DescriptorSource::Workspace(id));
        }
        let entry = value
            .into_object()
            .ok_or_else(|| Exception::throw_type(ctx, "expected a descriptor source handle"))?;
        let (dir, path) = self.parse_system_entry(ctx, &entry)?;
        Ok(DescriptorSource::System { dir, path })
    }

    /// Admit a typed batch of descriptors for `sendDescriptorHandoff` (socket SCM_RIGHTS or fixture).
    pub(in crate::work) fn open_socket_handoff(
        &self,
        ctx: &Ctx<'_>,
        specs: Vec<(DescriptorSource, DescriptorRole)>,
    ) -> rquickjs::Result<HandoffBatch> {
        self.require_creation(ctx)?;
        let roots = OnceCell::new();
        if let Some(fs) = self.fs.fixture_fs() {
            let mut out = Vec::with_capacity(specs.len());
            for (source, role) in specs {
                let logical_path = self.fixture_descriptor_path(ctx, fs, source, role, &roots)?;
                out.push(LogicalDescriptor { role, logical_path });
            }
            Ok(HandoffBatch::Fixture(out))
        } else {
            let mut out = Vec::with_capacity(specs.len());
            for (source, role) in specs {
                let fd = self.live_descriptor_fd(ctx, source, role, &roots)?;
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
        ctx: &Ctx<'_>,
        sources: Vec<DescriptorSource>,
    ) -> rquickjs::Result<CommandFdBatch> {
        self.require_creation(ctx)?;
        let roots = OnceCell::new();
        let role = DescriptorRole::RegularInput;
        if let Some(fs) = self.fs.fixture_fs() {
            let mut paths = Vec::with_capacity(sources.len());
            for source in sources {
                paths.push(self.fixture_descriptor_path(ctx, fs, source, role, &roots)?);
            }
            Ok(CommandFdBatch::Fixture(paths))
        } else {
            let mut fds = Vec::with_capacity(sources.len());
            for source in sources {
                fds.push(self.live_descriptor_fd(ctx, source, role, &roots)?);
            }
            Ok(CommandFdBatch::Live(fds))
        }
    }

    fn fixture_descriptor_path(
        &self,
        ctx: &Ctx<'_>,
        fs: &FixtureFs,
        source: DescriptorSource,
        role: DescriptorRole,
        roots: &OnceCell<Arc<Vec<Root>>>,
    ) -> rquickjs::Result<PathBuf> {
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
        ctx: &Ctx<'_>,
        source: DescriptorSource,
        role: DescriptorRole,
        roots: &OnceCell<Arc<Vec<Root>>>,
    ) -> rquickjs::Result<std::os::fd::OwnedFd> {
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

fn read_integer(
    ctx: &Ctx<'_>,
    options: Option<&Object<'_>>,
    name: &str,
    default: u64,
    max: u64,
) -> rquickjs::Result<u64> {
    let Some(value) = options
        .map(|options| options.get::<_, Value>(name))
        .transpose()?
        .filter(|value| !value.is_undefined())
    else {
        return Ok(default);
    };
    let number = value
        .as_number()
        .ok_or_else(|| Exception::throw_type(ctx, "expected an integer option"))?;
    if !(0.0..=max as f64).contains(&number) || number.fract() != 0.0 {
        return Err(Exception::throw_range(
            ctx,
            &format!("{name} must be an integer between 0 and {max}"),
        ));
    }
    Ok(number as u64)
}

fn thumbnail_size(ctx: &Ctx<'_>, options: &Object<'_>) -> rquickjs::Result<ThumbnailSize> {
    match options.get::<_, Option<String>>("size")?.as_deref() {
        None | Some("normal") => Ok(ThumbnailSize::Normal),
        Some("large") => Ok(ThumbnailSize::Large),
        Some("x-large") => Ok(ThumbnailSize::XLarge),
        Some("xx-large") => Ok(ThumbnailSize::XxLarge),
        _ => Err(Exception::throw_type(ctx, "invalid thumbnail size")),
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

fn read_relative(ctx: &Ctx<'_>, value: Option<Value<'_>>) -> rquickjs::Result<String> {
    value.filter(|value| !value.is_undefined()).map_or_else(
        || Ok(String::new()),
        |value| read_bounded_utf8(ctx, value, 4096, "relative system path"),
    )
}

fn bounded_array<'js, T, R>(
    ctx: &Ctx<'js>,
    array: &Array<'js>,
    item: impl FnMut(T) -> rquickjs::Result<R>,
) -> rquickjs::Result<Vec<R>>
where
    T: rquickjs::FromJs<'js>,
{
    parse_array(ctx, array, 1, MAX_ENTRIES_PER_JOB, item)
}

fn serialize<'js>(ctx: &Ctx<'js>, value: &impl Serialize) -> rquickjs::Result<Value<'js>> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| Exception::throw_type(ctx, &error.to_string()))?;
    ctx.json_parse(bytes)
}

fn decision(value: &Value<'_>) -> ConflictResolution {
    let read = || -> rquickjs::Result<ConflictResolution> {
        let Some(value) = value.as_object() else {
            return Ok(ConflictResolution::CANCEL);
        };
        let action = match value.get::<_, String>("action")?.as_str() {
            "overwrite" => ConflictAction::Overwrite,
            "skip" => ConflictAction::Skip,
            "autoRename" => ConflictAction::AutoRename,
            _ => return Ok(ConflictResolution::CANCEL),
        };
        Ok(ConflictResolution {
            action,
            apply_to_all: value.get::<_, Option<bool>>("applyToAll")?.unwrap_or(false),
        })
    };
    match read() {
        Ok(decision) => decision,
        Err(error) => {
            if error.is_exception() {
                let _ = value.ctx().catch();
            }
            ConflictResolution::CANCEL
        }
    }
}

fn read_options(ctx: &Ctx<'_>, opts: Option<Object<'_>>) -> rquickjs::Result<ReadOptions> {
    let mut options = ReadOptions::default();
    if let Some(opts) = opts {
        options.cursor = opts
            .get::<_, Option<Value>>("cursor")?
            .map(|value| read_bounded_utf8(ctx, value, 64, "pagination cursor"))
            .transpose()?;
        options.locale = opts
            .get::<_, Option<Value>>("locale")?
            .map(|value| read_bounded_utf8(ctx, value, 128, "collation locale"))
            .transpose()?;
        if let Some(size) = opts.get::<_, Option<u32>>("pageSize")? {
            options.page_size = size as usize;
        }
        if let Some(hidden) = opts.get("includeHidden")? {
            options.include_hidden = hidden;
        }
        if let Some(first) = opts.get("directoriesFirst")? {
            options.directories_first = first;
        }
        if let Some(numeric) = opts.get("numericCollation")? {
            options.numeric_collation = numeric;
        }
        options.sort_by = match opts.get::<_, Option<String>>("sortBy")?.as_deref() {
            None | Some("name") => SortBy::Name,
            Some("size") => SortBy::Size,
            Some("modifiedMs") => SortBy::ModifiedMs,
            Some("kind") => SortBy::Kind,
            _ => {
                return Err(Exception::throw_type(
                    ctx,
                    "invalid system directory sort key",
                ));
            }
        };
        options.sort_direction = match opts.get::<_, Option<String>>("sortDirection")?.as_deref() {
            None | Some("asc") => SortDirection::Asc,
            Some("desc") => SortDirection::Desc,
            _ => {
                return Err(Exception::throw_type(
                    ctx,
                    "invalid system directory sort direction",
                ));
            }
        };
    }
    Ok(options)
}
