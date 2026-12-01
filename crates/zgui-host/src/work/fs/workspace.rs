//! Confined workspace handles, XDG Portal dialogs, unified grant ledger JS surface, and
//! recursive path-based directory watching.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
};

use host_services::{
    ServiceError,
    fs::{
        DEFAULT_WATCH_DEBOUNCE_MS, DialogFilter, DialogOptions, DirEntry, DirectoryWatcher,
        FileMode, FileStat, GrantKind, HandleKind, MAX_READ_BYTES, MAX_WATCH_DEBOUNCE_MS,
        MAX_WRITE_BYTES, MIN_WATCH_DEBOUNCE_MS, PortalDialogKind, ScriptedDialogKind, WatchEvent,
        atomic_write_bytes, clear_grants, list_grants, mkdir_scoped, persist_grant,
        read_dir_entries, read_file_bytes, read_file_text, remove_scoped, rename_scoped,
        resolve_grant_store_path, resolve_scoped_path, restore_workspace_grant, revoke_grant,
        revoke_workspace_grant, run_file_chooser, stat_path,
    },
};
use rquickjs::{
    Array, Class, Ctx, Exception, Function, IntoJs, JsLifetime, Object, Persistent, TypedArray,
    Value,
    class::Trace,
    function::{Func, Opt},
};

use super::{
    FsBackend, FsEvent, GrantInfo, MAX_PENDING_WORKSPACE_OPS, MAX_WORKSPACE_HANDLES,
    MAX_WORKSPACE_WATCHERS, OpenHandle, WorkspaceHandleId, WorkspaceValue, WorkspaceWatcher,
    WorkspaceWatcherEntry,
};
use crate::work::{
    Work,
    coordinator::{ClockTag, Settled, SlotSpec},
    data_property, owner, service_error,
};

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct FileHandleBrand {
    #[qjs(skip_trace)]
    id: WorkspaceHandleId,
    #[qjs(skip_trace)]
    generation: u64,
    #[qjs(skip_trace)]
    kind: HandleKind,
}

#[derive(Clone, Copy)]
enum GrantInventory {
    Bookmarks,
    All,
}

impl GrantInventory {
    fn kind_label(self, kind: GrantKind) -> Option<&'static str> {
        match self {
            Self::All => Some(kind.as_str()),
            Self::Bookmarks => match kind.workspace_kind() {
                Some(HandleKind::File) => Some("file"),
                Some(HandleKind::Dir) => Some("dir"),
                None => None,
            },
        }
    }
}

impl Work {
    pub(super) fn install_workspace_fs<'js>(
        self: &Rc<Self>,
        services: &Object<'js>,
    ) -> rquickjs::Result<()> {
        let weak = Rc::downgrade(self);
        services.prop(
            "openFileDialog",
            data_property(Func::from(
                move |ctx: Ctx<'js>, options: Opt<Value<'js>>| {
                    owner(&weak, &ctx)?.start_dialog(&ctx, PortalDialogKind::OpenFile, options.0)
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "saveFileDialog",
            data_property(Func::from(
                move |ctx: Ctx<'js>, options: Opt<Value<'js>>| {
                    owner(&weak, &ctx)?.start_dialog(&ctx, PortalDialogKind::SaveFile, options.0)
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "openDirectoryDialog",
            data_property(Func::from(
                move |ctx: Ctx<'js>, options: Opt<Value<'js>>| {
                    owner(&weak, &ctx)?.start_dialog(
                        &ctx,
                        PortalDialogKind::OpenDirectory,
                        options.0,
                    )
                },
            )),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "openAuthorizedDirectory",
            data_property(Func::from(move |ctx: Ctx<'js>, path: Value<'js>| {
                owner(&weak, &ctx)?.open_authorized_directory(&ctx, path)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "persistHandle",
            data_property(Func::from(move |ctx: Ctx<'js>, handle: Value<'js>| {
                owner(&weak, &ctx)?.persist_file_handle(&ctx, handle)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "restoreBookmark",
            data_property(Func::from(move |ctx: Ctx<'js>, token: Value<'js>| {
                owner(&weak, &ctx)?.restore_file_bookmark(&ctx, token)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "listBookmarks",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                owner(&weak, &ctx)?.list_file_grants(&ctx, GrantInventory::Bookmarks)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "revokeBookmark",
            data_property(Func::from(move |ctx: Ctx<'js>, token: Value<'js>| {
                owner(&weak, &ctx)?.revoke_file_grant(&ctx, token, GrantInventory::Bookmarks)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "listGrants",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                owner(&weak, &ctx)?.list_file_grants(&ctx, GrantInventory::All)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "revokeGrant",
            data_property(Func::from(move |ctx: Ctx<'js>, token: Value<'js>| {
                owner(&weak, &ctx)?.revoke_file_grant(&ctx, token, GrantInventory::All)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "clearGrants",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                owner(&weak, &ctx)?.clear_file_grants(&ctx)
            })),
        )?;
        let weak = Rc::downgrade(self);
        services.prop(
            "watchDirectory",
            data_property(Func::from(
                move |ctx: Ctx<'js>,
                      handle: Value<'js>,
                      options: Value<'js>,
                      callback: Function<'js>| {
                    owner(&weak, &ctx)?.start_watch_directory(&ctx, handle, options, callback)
                },
            )),
        )
    }

    fn require_file_gesture(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        self.require_creation(ctx)?;
        if self.in_user_gesture() {
            return Ok(());
        }
        Err(throw_file_error(
            ctx,
            "E_CAPABILITY",
            "file picker dialogs require an active user gesture",
        ))
    }

    fn create_workspace_request<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
    ) -> rquickjs::Result<(u64, Arc<AtomicBool>, Object<'js>)> {
        self.require_creation(ctx)?;
        if self.fs.workspace_pending.borrow().len() >= MAX_PENDING_WORKSPACE_OPS {
            return Err(Exception::throw_range(
                ctx,
                "concurrent file service operation limit reached",
            ));
        }
        let op_id = self.fs.alloc_id(ctx)?;
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(ClockTag::WallClock).with_on_cancel(move |_| {
            if let Some(work) = weak.upgrade() {
                work.fs.workspace_pending.borrow_mut().remove(&op_id);
            }
        });
        let (slot, cancelled, object) =
            self.admit_slot_request(ctx, spec, "file operation cancelled")?;
        self.fs.workspace_pending.borrow_mut().insert(op_id, slot);
        Ok((op_id, cancelled, object))
    }

    fn queue_workspace_result(
        &self,
        op_id: u64,
        result: Result<WorkspaceValue, ServiceError>,
    ) {
        self.fs
            .push_ready(FsEvent::WorkspaceDone { op_id, result }, &self.wake);
    }

    fn start_dialog<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        kind: PortalDialogKind,
        options_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_file_gesture(ctx)?;
        let (options, read_only) = parse_dialog_options(ctx, options_val)?;
        let mode = if kind == PortalDialogKind::SaveFile || !read_only {
            FileMode::ReadWrite
        } else {
            FileMode::Read
        };
        let handle_kind = match kind {
            PortalDialogKind::OpenFile | PortalDialogKind::SaveFile => HandleKind::File,
            PortalDialogKind::OpenDirectory => HandleKind::Dir,
        };
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let scripted_kind = match kind {
                    PortalDialogKind::OpenFile => ScriptedDialogKind::OpenFile,
                    PortalDialogKind::SaveFile => ScriptedDialogKind::SaveFile,
                    PortalDialogKind::OpenDirectory => ScriptedDialogKind::OpenDirectory,
                };
                let res = fs.take_workspace_dialog(scripted_kind).map(|maybe| {
                    WorkspaceValue::Handle(maybe.map(|path| OpenHandle {
                        kind: handle_kind,
                        path,
                        mode,
                        dropped: false,
                    }))
                });
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs.dispatch_live_workspace_dialog(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        let picked = run_file_chooser(kind, &options)?;
                        let handle = match picked {
                            None => None,
                            Some(path) => {
                                let canonical = if kind == PortalDialogKind::SaveFile {
                                    let parent = path.parent().ok_or_else(|| ServiceError {
                                        code: "InvalidPath",
                                        message: "save target has no parent directory".into(),
                                    })?;
                                    let leaf = path.file_name().ok_or_else(|| ServiceError {
                                        code: "InvalidPath",
                                        message: "save target has no filename".into(),
                                    })?;
                                    std::fs::canonicalize(parent)?.join(leaf)
                                } else {
                                    std::fs::canonicalize(&path)?
                                };
                                Some(OpenHandle {
                                    kind: handle_kind,
                                    path: canonical.to_string_lossy().into_owned(),
                                    mode,
                                    dropped: false,
                                })
                            }
                        };
                        Ok(WorkspaceValue::Handle(handle))
                    },
                );
            }
        }
        Ok(req)
    }

    fn open_authorized_directory<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        path_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;
        let requested = read_bounded_utf8(ctx, path_val, 4096, "directory path")?;
        let grant = self
            .resolved
            .file_directories()
            .iter()
            .find(|grant| {
                grant.declaration == requested || grant.path.as_os_str() == requested.as_str()
            })
            .ok_or_else(|| {
                throw_file_error(
                    ctx,
                    "E_CAPABILITY",
                    &format!(
                        "directory {requested:?} is not authorized by capabilities.files.directories"
                    ),
                )
            })?;
        let resolved_path = match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let resolved = grant.path.to_str().ok_or_else(|| {
                    throw_file_error(ctx, "InvalidPath", "fixture directory path must be UTF-8")
                })?;
                fs.stat_workspace(resolved)
                    .and_then(|s| {
                        if s.is_dir {
                            Ok(())
                        } else {
                            Err(ServiceError {
                                code: "InvalidPath",
                                message: "authorized path is not a directory".into(),
                            })
                        }
                    })
                    .map_err(|e| throw_file_error(ctx, e.code, &e.message))?;
                resolved.to_owned()
            }
            FsBackend::Live { .. } => {
                let canonical = std::fs::canonicalize(&grant.path)
                    .map_err(|e| throw_file_error(ctx, "NotFound", &e.to_string()))?;
                if !canonical.is_dir() {
                    return Err(throw_file_error(
                        ctx,
                        "InvalidPath",
                        "authorized path is not a directory",
                    ));
                }
                canonical.to_string_lossy().into_owned()
            }
        };
        self.register_workspace_handle(
            ctx,
            OpenHandle {
                kind: HandleKind::Dir,
                path: resolved_path,
                mode: grant.mode,
                dropped: false,
            },
        )
    }

    pub(super) fn dropped_directory_path(
        &self,
        ctx: &Ctx<'_>,
        handle: Value<'_>,
    ) -> rquickjs::Result<String> {
        let id = self.extract_workspace_brand(ctx, handle, Some(HandleKind::Dir))?;
        let handle = self.lookup_workspace_handle(ctx, id)?;
        if !handle.dropped {
            return Err(throw_file_error(
                ctx,
                "E_CAPABILITY",
                "directory handle did not originate from an accepted external drop",
            ));
        }
        Ok(handle.path)
    }

    pub(super) fn workspace_descriptor_id(
        &self,
        ctx: &Ctx<'_>,
        value: &Value<'_>,
    ) -> rquickjs::Result<Option<WorkspaceHandleId>> {
        if Class::<FileHandleBrand>::from_value(value).is_err() {
            return Ok(None);
        }
        self.extract_workspace_brand(ctx, value.clone(), Some(HandleKind::File))
            .map(Some)
    }

    pub(super) fn lookup_workspace_handle(
        &self,
        ctx: &Ctx<'_>,
        handle_id: WorkspaceHandleId,
    ) -> rquickjs::Result<OpenHandle> {
        self.fs
            .workspace_handles
            .borrow()
            .get(&handle_id)
            .cloned()
            .ok_or_else(|| throw_file_error(ctx, "InvalidState", "file handle is closed"))
    }

    pub(super) fn register_workspace_handle<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle: OpenHandle,
    ) -> rquickjs::Result<Object<'js>> {
        if self.fs.workspace_handles.borrow().len() >= MAX_WORKSPACE_HANDLES {
            return Err(Exception::throw_range(
                ctx,
                "maximum open file handle limit reached",
            ));
        }
        let handle_id = WorkspaceHandleId(self.fs.alloc_id(ctx)?);
        let kind = handle.kind;
        let mode = handle.mode;
        let name = handle
            .path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_owned();
        let obj = Class::instance(
            ctx.clone(),
            FileHandleBrand {
                id: handle_id,
                generation: self.generation,
                kind,
            },
        )?
        .into_js(ctx)?
        .into_object()
        .expect("native file handle class is an object");
        obj.prop(
            "kind",
            data_property(match kind {
                HandleKind::File => "file",
                HandleKind::Dir => "dir",
            }),
        )?;
        obj.prop("name", data_property(name.as_str()))?;
        obj.prop("mode", data_property(mode.as_str()))?;

        let weak = Rc::downgrade(self);
        obj.prop(
            "close",
            data_property(Func::from(move || {
                if let Some(work) = weak.upgrade() {
                    work.fs.workspace_handles.borrow_mut().remove(&handle_id);
                }
            })),
        )?;

        match kind {
            HandleKind::File => {
                let weak = Rc::downgrade(self);
                obj.prop(
                    "readText",
                    data_property(Func::from(move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| {
                        owner(&weak, &ctx)?.file_read_text(&ctx, handle_id, None, opts.0)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "readBytes",
                    data_property(Func::from(move |ctx: Ctx<'js>, opts: Opt<Value<'js>>| {
                        owner(&weak, &ctx)?.file_read_bytes(&ctx, handle_id, None, opts.0)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "writeText",
                    data_property(Func::from(move |ctx: Ctx<'js>, text: Value<'js>| {
                        owner(&weak, &ctx)?.file_write_text(&ctx, handle_id, None, text)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "writeBytes",
                    data_property(Func::from(move |ctx: Ctx<'js>, bytes: Value<'js>| {
                        owner(&weak, &ctx)?.file_write_bytes(&ctx, handle_id, None, bytes)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "stat",
                    data_property(Func::from(move |ctx: Ctx<'js>| {
                        owner(&weak, &ctx)?.file_stat(&ctx, handle_id, None)
                    })),
                )?;
            }
            HandleKind::Dir => {
                let weak = Rc::downgrade(self);
                obj.prop(
                    "readText",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, opts: Opt<Value<'js>>| {
                            owner(&weak, &ctx)?.file_read_text(&ctx, handle_id, Some(rel), opts.0)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "readBytes",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, opts: Opt<Value<'js>>| {
                            owner(&weak, &ctx)?.file_read_bytes(&ctx, handle_id, Some(rel), opts.0)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "writeText",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, text: Value<'js>| {
                            owner(&weak, &ctx)?.file_write_text(&ctx, handle_id, Some(rel), text)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "writeBytes",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, bytes: Value<'js>| {
                            owner(&weak, &ctx)?.file_write_bytes(&ctx, handle_id, Some(rel), bytes)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "stat",
                    data_property(Func::from(move |ctx: Ctx<'js>, rel: Opt<Value<'js>>| {
                        owner(&weak, &ctx)?.file_stat(&ctx, handle_id, rel.0)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "readDir",
                    data_property(Func::from(move |ctx: Ctx<'js>, rel: Opt<Value<'js>>| {
                        owner(&weak, &ctx)?.dir_read_dir(&ctx, handle_id, rel.0)
                    })),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "mkdir",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, opts: Opt<Value<'js>>| {
                            owner(&weak, &ctx)?.dir_mkdir(&ctx, handle_id, rel, opts.0)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "rename",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, from_rel: Value<'js>, to_rel: Value<'js>| {
                            owner(&weak, &ctx)?.dir_rename(&ctx, handle_id, from_rel, to_rel)
                        },
                    )),
                )?;
                let weak = Rc::downgrade(self);
                obj.prop(
                    "remove",
                    data_property(Func::from(
                        move |ctx: Ctx<'js>, rel: Value<'js>, opts: Opt<Value<'js>>| {
                            owner(&weak, &ctx)?.dir_remove(&ctx, handle_id, rel, opts.0)
                        },
                    )),
                )?;
            }
        }
        self.fs
            .workspace_handles
            .borrow_mut()
            .insert(handle_id, handle);
        Ok(obj)
    }

    fn extract_workspace_brand(
        &self,
        ctx: &Ctx<'_>,
        value: Value<'_>,
        expected_kind: Option<HandleKind>,
    ) -> rquickjs::Result<WorkspaceHandleId> {
        let Ok(brand) = Class::<FileHandleBrand>::from_value(&value) else {
            return Err(Exception::throw_type(
                ctx,
                "invalid or forged file handle object",
            ));
        };
        let b = brand.borrow();
        if b.generation != self.generation {
            return Err(throw_file_error(
                ctx,
                "InvalidState",
                "file handle belongs to another session",
            ));
        }
        if let Some(kind) = expected_kind
            && b.kind != kind
        {
            return Err(Exception::throw_type(ctx, "unexpected file handle kind"));
        }
        Ok(b.id)
    }

    fn file_read_text<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
        opts_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let rel = parse_optional_rel(ctx, rel_val)?;
        let max_bytes = parse_max_bytes(ctx, opts_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = (|| {
                    let target = match (handle.kind, rel.as_deref()) {
                        (HandleKind::File, _) => handle.path.clone(),
                        (HandleKind::Dir, Some(r)) => {
                            fs.resolve_workspace_scoped(&handle.path, r, false)?
                        }
                        (HandleKind::Dir, None) => {
                            return Err(ServiceError {
                                code: "InvalidPath",
                                message: "dir.readText requires a relative file path".into(),
                            });
                        }
                    };
                    fs.read_workspace_text(&target, max_bytes)
                        .map(WorkspaceValue::Text)
                })();
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let target = match (handle.kind, rel.as_deref()) {
                            (HandleKind::File, _) => PathBuf::from(&handle.path),
                            (HandleKind::Dir, Some(r)) => {
                                resolve_scoped_path(Path::new(&handle.path), r, false)?
                            }
                            (HandleKind::Dir, None) => {
                                return Err(ServiceError {
                                    code: "InvalidPath",
                                    message: "dir.readText requires a relative file path".into(),
                                });
                            }
                        };
                        read_file_text(&target, max_bytes).map(WorkspaceValue::Text)
                    });
            }
        }
        Ok(req)
    }

    fn file_read_bytes<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
        opts_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let rel = parse_optional_rel(ctx, rel_val)?;
        let max_bytes = parse_max_bytes(ctx, opts_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = (|| {
                    let target = match (handle.kind, rel.as_deref()) {
                        (HandleKind::File, _) => handle.path.clone(),
                        (HandleKind::Dir, Some(r)) => {
                            fs.resolve_workspace_scoped(&handle.path, r, false)?
                        }
                        (HandleKind::Dir, None) => {
                            return Err(ServiceError {
                                code: "InvalidPath",
                                message: "dir.readBytes requires a relative file path".into(),
                            });
                        }
                    };
                    fs.read_workspace_bytes(&target, max_bytes)
                        .map(WorkspaceValue::Bytes)
                })();
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let target = match (handle.kind, rel.as_deref()) {
                            (HandleKind::File, _) => PathBuf::from(&handle.path),
                            (HandleKind::Dir, Some(r)) => {
                                resolve_scoped_path(Path::new(&handle.path), r, false)?
                            }
                            (HandleKind::Dir, None) => {
                                return Err(ServiceError {
                                    code: "InvalidPath",
                                    message: "dir.readBytes requires a relative file path".into(),
                                });
                            }
                        };
                        read_file_bytes(&target, max_bytes).map(WorkspaceValue::Bytes)
                    });
            }
        }
        Ok(req)
    }

    fn file_write_text<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
        text_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "file handle is read-only",
            ));
        }
        let rel = parse_optional_rel(ctx, rel_val)?;
        let text = read_bounded_utf8(ctx, text_val, MAX_WRITE_BYTES, "file text")?;
        self.write_bytes_inner(ctx, handle, rel, text.into_bytes())
    }

    fn file_write_bytes<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
        bytes_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "file handle is read-only",
            ));
        }
        let rel = parse_optional_rel(ctx, rel_val)?;
        let view = TypedArray::<u8>::from_value(bytes_val)
            .map_err(|_| Exception::throw_type(ctx, "writeBytes requires a Uint8Array"))?;
        let raw = view.as_raw().ok_or_else(|| {
            Exception::throw_type(ctx, "writeBytes Uint8Array is detached or out of bounds")
        })?;
        if raw.len() > MAX_WRITE_BYTES {
            return Err(Exception::throw_range(
                ctx,
                &format!("write payload exceeds maximum of {MAX_WRITE_BYTES} bytes"),
            ));
        }
        // SAFETY: `view` keeps the backing ArrayBuffer alive while copied to owned Vec<u8>.
        let bytes = unsafe { raw.as_ref() }.to_vec();
        self.write_bytes_inner(ctx, handle, rel, bytes)
    }

    fn write_bytes_inner<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle: OpenHandle,
        rel: Option<String>,
        bytes: Vec<u8>,
    ) -> rquickjs::Result<Object<'js>> {
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let now_ms = fixture.worker_now_ms();
                let res = (|| {
                    let target = match (handle.kind, rel.as_deref()) {
                        (HandleKind::File, _) => handle.path.clone(),
                        (HandleKind::Dir, Some(r)) => {
                            fs.resolve_workspace_scoped(&handle.path, r, true)?
                        }
                        (HandleKind::Dir, None) => {
                            return Err(ServiceError {
                                code: "InvalidPath",
                                message: "dir.write requires a relative file path".into(),
                            });
                        }
                    };
                    fs.write_workspace_bytes(&target, bytes, now_ms)
                        .map(|()| WorkspaceValue::Void)
                })();
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let target = match (handle.kind, rel.as_deref()) {
                            (HandleKind::File, _) => PathBuf::from(&handle.path),
                            (HandleKind::Dir, Some(r)) => {
                                resolve_scoped_path(Path::new(&handle.path), r, true)?
                            }
                            (HandleKind::Dir, None) => {
                                return Err(ServiceError {
                                    code: "InvalidPath",
                                    message: "dir.write requires a relative file path".into(),
                                });
                            }
                        };
                        atomic_write_bytes(&target, &bytes, None).map(|()| WorkspaceValue::Void)
                    });
            }
        }
        Ok(req)
    }

    fn file_stat<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let rel = parse_optional_rel(ctx, rel_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = (|| {
                    let target = match (handle.kind, rel.as_deref()) {
                        (HandleKind::Dir, Some(r)) if !r.is_empty() => {
                            fs.resolve_workspace_scoped(&handle.path, r, false)?
                        }
                        _ => handle.path.clone(),
                    };
                    fs.stat_workspace(&target).map(WorkspaceValue::Stat)
                })();
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let target = match (handle.kind, rel.as_deref()) {
                            (HandleKind::Dir, Some(r)) if !r.is_empty() => {
                                resolve_scoped_path(Path::new(&handle.path), r, false)?
                            }
                            _ => PathBuf::from(&handle.path),
                        };
                        stat_path(&target).map(WorkspaceValue::Stat)
                    });
            }
        }
        Ok(req)
    }

    fn dir_read_dir<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let rel = parse_optional_rel(ctx, rel_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = (|| {
                    let target = match rel.as_deref() {
                        Some(r) if !r.is_empty() => {
                            fs.resolve_workspace_scoped(&handle.path, r, false)?
                        }
                        _ => handle.path.clone(),
                    };
                    fs.read_workspace_dir(&handle.path, &target)
                        .map(WorkspaceValue::DirEntries)
                })();
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let root = Path::new(&handle.path);
                        let target = match rel.as_deref() {
                            Some(r) if !r.is_empty() => resolve_scoped_path(root, r, false)?,
                            _ => root.to_path_buf(),
                        };
                        read_dir_entries(root, &target).map(WorkspaceValue::DirEntries)
                    });
            }
        }
        Ok(req)
    }

    fn dir_mkdir<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Value<'js>,
        opts_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "directory handle is read-only",
            ));
        }
        let rel = read_bounded_utf8(ctx, rel_val, 4096, "relative directory path")?;
        let recursive = parse_recursive_option(ctx, opts_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = fs
                    .mkdir_workspace(&handle.path, &rel, recursive)
                    .map(|()| WorkspaceValue::Void);
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        mkdir_scoped(Path::new(&handle.path), &rel, recursive)
                            .map(|()| WorkspaceValue::Void)
                    });
            }
        }
        Ok(req)
    }

    fn dir_rename<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        from_val: Value<'js>,
        to_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "directory handle is read-only",
            ));
        }
        let from_rel = read_bounded_utf8(ctx, from_val, 4096, "rename source path")?;
        let to_rel = read_bounded_utf8(ctx, to_val, 4096, "rename target path")?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = fs
                    .rename_workspace(&handle.path, &from_rel, &to_rel)
                    .map(|()| WorkspaceValue::Void);
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        rename_scoped(Path::new(&handle.path), &from_rel, &to_rel)
                            .map(|()| WorkspaceValue::Void)
                    });
            }
        }
        Ok(req)
    }

    fn dir_remove<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_id: WorkspaceHandleId,
        rel_val: Value<'js>,
        opts_val: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "directory handle is read-only",
            ));
        }
        let rel = read_bounded_utf8(ctx, rel_val, 4096, "remove path")?;
        let recursive = parse_recursive_option(ctx, opts_val)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let res = fs
                    .remove_workspace(&handle.path, &rel, recursive)
                    .map(|()| WorkspaceValue::Void);
                self.queue_workspace_result(op_id, res);
            }
            FsBackend::Live { .. } => {
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        remove_scoped(Path::new(&handle.path), &rel, recursive)
                            .map(|()| WorkspaceValue::Void)
                    });
            }
        }
        Ok(req)
    }

    fn persist_file_handle<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let handle_id = self.extract_workspace_brand(ctx, handle_val, None)?;
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        let ceiling = self.fs.grant_ceiling;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let now_ms = fixture.worker_now_ms();
                let result = fixture.files_call(self.generation, "persistHandle", || {
                    let grant = ceiling.authorize_persist(
                        handle.kind,
                        Path::new(&handle.path),
                        handle.mode,
                    )?;
                    fs.persist_grant(grant, now_ms)
                        .map(WorkspaceValue::BookmarkToken)
                });
                self.queue_workspace_result(op_id, result);
            }
            FsBackend::Live { app_id, .. } => {
                let app_id = app_id.clone();
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let grant = ceiling.authorize_persist(
                            handle.kind,
                            Path::new(&handle.path),
                            handle.mode,
                        )?;
                        let store = resolve_grant_store_path(&app_id)?;
                        let rec = persist_grant(&store, &app_id, grant)?;
                        Ok(WorkspaceValue::BookmarkToken(rec.token))
                    });
            }
        }
        Ok(req)
    }

    fn restore_file_bookmark<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        token_val: Value<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        let token = read_bounded_utf8(ctx, token_val, 256, "bookmark token")?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        let ceiling = self.fs.grant_ceiling;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let result = fixture.files_call(self.generation, "restoreBookmark", || {
                    let rec = fs.restore_workspace_grant(&token, ceiling)?;
                    let kind = rec
                        .kind
                        .workspace_kind()
                        .expect("authorized workspace kind");
                    Ok(WorkspaceValue::Handle(Some(OpenHandle {
                        kind,
                        path: rec.scope.path,
                        mode: rec.mode,
                        dropped: false,
                    })))
                });
                self.queue_workspace_result(op_id, result);
            }
            FsBackend::Live { app_id, .. } => {
                let app_id = app_id.clone();
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let store = resolve_grant_store_path(&app_id)?;
                        let rec = restore_workspace_grant(&store, &token, ceiling)?;
                        let canonical = std::fs::canonicalize(&rec.scope.path)?;
                        Ok(WorkspaceValue::Handle(Some(OpenHandle {
                            kind: rec
                                .kind
                                .workspace_kind()
                                .expect("authorized workspace kind"),
                            path: canonical.to_string_lossy().into_owned(),
                            mode: rec.mode,
                            dropped: false,
                        })))
                    });
            }
        }
        Ok(req)
    }

    fn list_file_grants<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        inventory: GrantInventory,
    ) -> rquickjs::Result<Object<'js>> {
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let method = match inventory {
                    GrantInventory::Bookmarks => "listBookmarks",
                    GrantInventory::All => "listGrants",
                };
                let result = fixture.files_call(self.generation, method, || {
                    let grants = fs
                        .list_grants()
                        .into_iter()
                        .filter_map(|record| {
                            Some(GrantInfo {
                                kind: inventory.kind_label(record.kind)?,
                                token: record.token,
                                label: record.label,
                                mode: record.mode,
                                created_ms: record.created_ms,
                            })
                        })
                        .collect();
                    Ok(WorkspaceValue::Grants(grants))
                });
                self.queue_workspace_result(op_id, result);
            }
            FsBackend::Live { app_id, .. } => {
                let app_id = app_id.clone();
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let store = resolve_grant_store_path(&app_id)?;
                        let grants = list_grants(&store)?
                            .into_iter()
                            .filter_map(|record| {
                                Some(GrantInfo {
                                    kind: inventory.kind_label(record.kind)?,
                                    token: record.token,
                                    label: record.label,
                                    mode: record.mode,
                                    created_ms: record.created_ms,
                                })
                            })
                            .collect();
                        Ok(WorkspaceValue::Grants(grants))
                    });
            }
        }
        Ok(req)
    }

    fn revoke_file_grant<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        token_val: Value<'js>,
        inventory: GrantInventory,
    ) -> rquickjs::Result<Object<'js>> {
        let token = read_bounded_utf8(ctx, token_val, 256, "bookmark token")?;
        let (op_id, cancelled, req) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let method = match inventory {
                    GrantInventory::Bookmarks => "revokeBookmark",
                    GrantInventory::All => "revokeGrant",
                };
                let result = fixture.files_call(self.generation, method, || {
                    let removed = match inventory {
                        GrantInventory::Bookmarks => fs.revoke_workspace_grant(&token),
                        GrantInventory::All => fs.revoke_grant(&token),
                    };
                    Ok(WorkspaceValue::Bool(removed))
                });
                self.queue_workspace_result(op_id, result);
            }
            FsBackend::Live { app_id, .. } => {
                let app_id = app_id.clone();
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        let store = resolve_grant_store_path(&app_id)?;
                        match inventory {
                            GrantInventory::Bookmarks => revoke_workspace_grant(&store, &token),
                            GrantInventory::All => revoke_grant(&store, &token),
                        }
                        .map(WorkspaceValue::Bool)
                    });
            }
        }
        Ok(req)
    }

    fn clear_file_grants<'js>(self: &Rc<Self>, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        let (op_id, cancelled, request) = self.create_workspace_request(ctx)?;
        match &self.fs.backend {
            FsBackend::Fixture { fixture, fs, .. } => {
                let result = fixture.files_call(self.generation, "clearGrants", || {
                    Ok(WorkspaceValue::Count(fs.clear_grants()))
                });
                self.queue_workspace_result(op_id, result);
            }
            FsBackend::Live { app_id, .. } => {
                let app_id = app_id.clone();
                self.fs
                    .dispatch_live_workspace_op(op_id, cancelled, self.wake.clone(), move || {
                        clear_grants(&resolve_grant_store_path(&app_id)?)
                            .map(WorkspaceValue::Count)
                    });
            }
        }
        Ok(request)
    }

    fn start_watch_directory<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        handle_val: Value<'js>,
        options_val: Value<'js>,
        callback: Function<'js>,
    ) -> rquickjs::Result<Function<'js>> {
        self.require_creation(ctx)?;
        if self.fs.workspace_watchers.borrow().len() >= MAX_WORKSPACE_WATCHERS {
            return Err(Exception::throw_range(
                ctx,
                "maximum active directory watcher limit reached",
            ));
        }
        let handle_id = self.extract_workspace_brand(ctx, handle_val, Some(HandleKind::Dir))?;
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let (recursive, debounce_ms) = parse_watch_options(ctx, options_val)?;
        let watcher_id = self.fs.alloc_id(ctx)?;

        let watcher = match &self.fs.backend {
            FsBackend::Fixture { fs, .. } => {
                let pid = fs.add_workspace_watcher(&handle.path, recursive, self.wake.clone());
                WorkspaceWatcher::Fixture(pid)
            }
            FsBackend::Live { .. } => {
                let live = DirectoryWatcher::start(
                    PathBuf::from(&handle.path),
                    recursive,
                    debounce_ms,
                    self.wake.clone(),
                )
                .map_err(|err| throw_file_error(ctx, err.code, &err.message))?;
                WorkspaceWatcher::Live(live)
            }
        };

        self.fs.workspace_watchers.borrow_mut().insert(
            watcher_id,
            WorkspaceWatcherEntry {
                watcher,
                callback: Persistent::save(ctx, callback),
            },
        );

        let weak = Rc::downgrade(self);
        Function::new(ctx.clone(), move || {
            if let Some(work) = weak.upgrade()
                && let Some(entry) = work.fs.workspace_watchers.borrow_mut().remove(&watcher_id)
            {
                match entry.watcher {
                    WorkspaceWatcher::Live(w) => w.stop(),
                    WorkspaceWatcher::Fixture(pid) => {
                        if let Some(fs) = work.fs.fixture_fs() {
                            fs.remove_workspace_watcher(pid);
                        }
                    }
                }
            }
        })
    }

    pub(super) fn settle_workspace_done<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        op_id: u64,
        result: Result<WorkspaceValue, ServiceError>,
    ) -> rquickjs::Result<()> {
        let Some(slot) = self.fs.workspace_pending.borrow_mut().remove(&op_id) else {
            return Ok(());
        };
        self.settle_slot_with(ctx, slot, |work, ctx, _| match result {
            Ok(value) => {
                let js_val = match value {
                    WorkspaceValue::Void => Value::new_undefined(ctx.clone()),
                    WorkspaceValue::Bool(b) => b.into_js(ctx)?,
                    WorkspaceValue::Count(count) => count.into_js(ctx)?,
                    WorkspaceValue::Text(s) => js_runtime::alloc_string(ctx, &s)?.into_value(),
                    WorkspaceValue::Bytes(b) => js_runtime::alloc_bytes(ctx, &b)?.into_value(),
                    WorkspaceValue::Stat(s) => stat_to_js(ctx, s)?.into_value(),
                    WorkspaceValue::DirEntries(entries) => {
                        dir_entries_to_js(ctx, entries)?.into_value()
                    }
                    WorkspaceValue::Handle(None) => Value::new_null(ctx.clone()),
                    WorkspaceValue::Handle(Some(h)) => {
                        work.register_workspace_handle(ctx, h)?.into_value()
                    }
                    WorkspaceValue::BookmarkToken(tok) => tok.into_js(ctx)?,
                    WorkspaceValue::Grants(list) => grants_to_js(ctx, list)?.into_value(),
                };
                Ok(Settled::Resolve(js_val))
            }
            Err(err) => Ok(Settled::Reject {
                code: err.code,
                message: err.message,
            }),
        })?;
        Ok(())
    }

    pub(super) fn settle_workspace_watch<'js>(
        &self,
        ctx: &Ctx<'js>,
        watcher_id: u64,
        events: Vec<WatchEvent>,
    ) -> rquickjs::Result<()> {
        let callback = self
            .fs
            .workspace_watchers
            .borrow()
            .get(&watcher_id)
            .map(|entry| entry.callback.clone());
        let Some(callback) = callback else {
            return Ok(());
        };
        let js_events = watch_events_to_js(ctx, events)?;
        callback.restore(ctx)?.call::<_, ()>((js_events,))
    }
}

pub(crate) fn throw_file_error(ctx: &Ctx<'_>, code: &str, message: &str) -> rquickjs::Error {
    match service_error(ctx, code, message) {
        Ok(err) => ctx.throw(err.into_value()),
        Err(err) => err,
    }
}

pub(super) fn read_bounded_utf8(
    ctx: &Ctx<'_>,
    value: Value<'_>,
    limit: usize,
    label: &str,
) -> rquickjs::Result<String> {
    let string = value
        .into_string()
        .ok_or_else(|| Exception::throw_type(ctx, &format!("{label} must be a string")))?
        .to_cstring()?;
    if string.len() > limit {
        return Err(Exception::throw_range(
            ctx,
            &format!("{label} exceeds {limit} UTF-8 bytes"),
        ));
    }
    // SAFETY: QuickJS owns these `len` initialized bytes for `string`'s lifetime.
    let raw = unsafe { std::slice::from_raw_parts(string.as_ptr().cast::<u8>(), string.len()) };
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| Exception::throw_type(ctx, &format!("{label} contains invalid UTF-8")))
}

pub(crate) fn parse_array<'js, T, R>(
    ctx: &Ctx<'js>,
    array: &Array<'js>,
    min: u32,
    max: u32,
    mut item: impl FnMut(T) -> rquickjs::Result<R>,
) -> rquickjs::Result<Vec<R>>
where
    T: rquickjs::FromJs<'js>,
{
    let count: u32 = array.as_object().get("length")?;
    if !(min..=max).contains(&count) {
        return Err(Exception::throw_range(
            ctx,
            &format!("expected {min}..={max} entries"),
        ));
    }
    (0..count as usize)
        .map(|index| item(array.get(index)?))
        .collect()
}

fn parse_optional_rel(ctx: &Ctx<'_>, val: Option<Value<'_>>) -> rquickjs::Result<Option<String>> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    Ok(Some(read_bounded_utf8(ctx, v, 4096, "relative path")?))
}

fn parse_max_bytes(ctx: &Ctx<'_>, val: Option<Value<'_>>) -> rquickjs::Result<usize> {
    let Some(v) = val else {
        return Ok(MAX_READ_BYTES);
    };
    if v.is_undefined() || v.is_null() {
        return Ok(MAX_READ_BYTES);
    }
    let obj = v
        .into_object()
        .ok_or_else(|| Exception::throw_type(ctx, "read options must be an object"))?;
    let max_val: Value = obj.get("maxBytes")?;
    if max_val.is_undefined() {
        return Ok(MAX_READ_BYTES);
    }
    let Some(num) = max_val.as_number() else {
        return Err(Exception::throw_type(
            ctx,
            "options.maxBytes must be a positive integer",
        ));
    };
    if !num.is_finite() || num.fract() != 0.0 || num < 1.0 || num > MAX_READ_BYTES as f64 {
        return Err(Exception::throw_range(
            ctx,
            &format!("options.maxBytes must be between 1 and {MAX_READ_BYTES}"),
        ));
    }
    Ok(num as usize)
}

fn parse_recursive_option(ctx: &Ctx<'_>, val: Option<Value<'_>>) -> rquickjs::Result<bool> {
    let Some(v) = val else {
        return Ok(false);
    };
    if v.is_undefined() || v.is_null() {
        return Ok(false);
    }
    let obj = v
        .into_object()
        .ok_or_else(|| Exception::throw_type(ctx, "options must be an object"))?;
    let rec: Value = obj.get("recursive")?;
    if rec.is_undefined() {
        return Ok(false);
    }
    rec.as_bool()
        .ok_or_else(|| Exception::throw_type(ctx, "options.recursive must be a boolean"))
}

pub(super) fn parse_dialog_options(
    ctx: &Ctx<'_>,
    val: Option<Value<'_>>,
) -> rquickjs::Result<(DialogOptions, bool)> {
    let Some(v) = val else {
        return Ok((DialogOptions::default(), false));
    };
    if v.is_undefined() || v.is_null() {
        return Ok((DialogOptions::default(), false));
    }
    let obj = v
        .into_object()
        .ok_or_else(|| Exception::throw_type(ctx, "dialog options must be an object"))?;
    let mut opts = DialogOptions::default();
    let title_val: Value = obj.get("title")?;
    if !title_val.is_undefined() {
        opts.title = Some(read_bounded_utf8(ctx, title_val, 256, "dialog title")?);
    }
    let suggested_val: Value = obj.get("suggestedName")?;
    if !suggested_val.is_undefined() {
        opts.suggested_name = Some(read_bounded_utf8(
            ctx,
            suggested_val,
            256,
            "dialog suggestedName",
        )?);
    }
    let ro_val: Value = obj.get("readOnly")?;
    let read_only = if ro_val.is_undefined() {
        false
    } else {
        ro_val.as_bool().ok_or_else(|| {
            Exception::throw_type(ctx, "dialog options.readOnly must be a boolean")
        })?
    };
    let filters_val: Value = obj.get("filters")?;
    if !filters_val.is_undefined() {
        let arr = filters_val
            .into_array()
            .ok_or_else(|| Exception::throw_type(ctx, "dialog options.filters must be an array"))?;
        for idx in 0..arr.len().min(32) {
            let item: Value = arr.get(idx)?;
            let fobj = item.into_object().ok_or_else(|| {
                Exception::throw_type(ctx, "each dialog filter must be an object")
            })?;
            let name = read_bounded_utf8(ctx, fobj.get("name")?, 128, "filter name")?;
            let exts_val: Value = fobj.get("extensions")?;
            let exts_arr = exts_val.into_array().ok_or_else(|| {
                Exception::throw_type(ctx, "filter.extensions must be a string array")
            })?;
            let mut extensions = Vec::with_capacity(exts_arr.len());
            for j in 0..exts_arr.len().min(64) {
                extensions.push(read_bounded_utf8(
                    ctx,
                    exts_arr.get(j)?,
                    32,
                    "filter extension",
                )?);
            }
            opts.filters.push(DialogFilter { name, extensions });
        }
    }
    Ok((opts, read_only))
}

pub(super) fn parse_watch_options(ctx: &Ctx<'_>, val: Value<'_>) -> rquickjs::Result<(bool, u64)> {
    if val.is_undefined() || val.is_null() {
        return Ok((false, DEFAULT_WATCH_DEBOUNCE_MS));
    }
    let obj = val
        .into_object()
        .ok_or_else(|| Exception::throw_type(ctx, "watchDirectory options must be an object"))?;
    let rec_val: Value = obj.get("recursive")?;
    let recursive = if rec_val.is_undefined() {
        false
    } else {
        rec_val
            .as_bool()
            .ok_or_else(|| Exception::throw_type(ctx, "options.recursive must be a boolean"))?
    };
    let deb_val: Value = obj.get("debounceMs")?;
    let debounce_ms = if deb_val.is_undefined() {
        DEFAULT_WATCH_DEBOUNCE_MS
    } else {
        let Some(num) = deb_val.as_number() else {
            return Err(Exception::throw_type(
                ctx,
                "options.debounceMs must be a positive integer",
            ));
        };
        if !num.is_finite()
            || num.fract() != 0.0
            || num < MIN_WATCH_DEBOUNCE_MS as f64
            || num > MAX_WATCH_DEBOUNCE_MS as f64
        {
            return Err(Exception::throw_range(
                ctx,
                &format!(
                    "options.debounceMs must be between {MIN_WATCH_DEBOUNCE_MS} and {MAX_WATCH_DEBOUNCE_MS}"
                ),
            ));
        }
        num as u64
    };
    Ok((recursive, debounce_ms))
}

fn stat_to_js<'js>(ctx: &Ctx<'js>, s: FileStat) -> rquickjs::Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.prop("isFile", data_property(s.is_file))?;
    obj.prop("isDir", data_property(s.is_dir))?;
    obj.prop("size", data_property(s.size as f64))?;
    match s.modified_ms {
        Some(ms) => obj.prop("modifiedMs", data_property(ms as f64))?,
        None => obj.prop("modifiedMs", data_property(Value::new_null(ctx.clone())))?,
    }
    Ok(obj)
}

fn dir_entries_to_js<'js>(ctx: &Ctx<'js>, entries: Vec<DirEntry>) -> rquickjs::Result<Array<'js>> {
    let arr = Array::new(ctx.clone())?;
    for (idx, entry) in entries.into_iter().enumerate() {
        let obj = Object::new(ctx.clone())?;
        obj.prop("name", data_property(entry.name.as_str()))?;
        obj.prop("isFile", data_property(entry.is_file))?;
        obj.prop("isDir", data_property(entry.is_dir))?;
        obj.prop("size", data_property(entry.size as f64))?;
        arr.set(idx, obj)?;
    }
    Ok(arr)
}

fn grants_to_js<'js>(ctx: &Ctx<'js>, records: Vec<GrantInfo>) -> rquickjs::Result<Array<'js>> {
    let arr = Array::new(ctx.clone())?;
    for (idx, rec) in records.into_iter().enumerate() {
        let obj = Object::new(ctx.clone())?;
        obj.prop("token", data_property(rec.token.as_str()))?;
        obj.prop("kind", data_property(rec.kind))?;
        obj.prop("label", data_property(rec.label.as_str()))?;
        obj.prop("mode", data_property(rec.mode.as_str()))?;
        obj.prop("createdMs", data_property(rec.created_ms as f64))?;
        arr.set(idx, obj)?;
    }
    Ok(arr)
}

fn watch_events_to_js<'js>(
    ctx: &Ctx<'js>,
    events: Vec<WatchEvent>,
) -> rquickjs::Result<Array<'js>> {
    let arr = Array::new(ctx.clone())?;
    for (idx, ev) in events.into_iter().enumerate() {
        let obj = Object::new(ctx.clone())?;
        obj.prop("path", data_property(ev.path.as_str()))?;
        obj.prop("kind", data_property(ev.kind.as_str()))?;
        arr.set(idx, obj)?;
    }
    Ok(arr)
}
