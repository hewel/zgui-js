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
use js_runtime::{
    Brand, JsResult, PendingException, new_branded, new_closure, read_brand, v8,
    v8_helpers::{alloc_bytes, alloc_string, get_prop, throw_range_error, throw_type_error},
};

use super::{
    FsBackend, FsEvent, GrantInfo, MAX_PENDING_WORKSPACE_OPS, MAX_WORKSPACE_HANDLES,
    MAX_WORKSPACE_WATCHERS, OpenHandle, WorkspaceHandleId, WorkspaceValue, WorkspaceWatcher,
    WorkspaceWatcherEntry,
};
use crate::work::{
    Work,
    coordinator::{ClockTag, Settled, SlotSpec},
    expect_function, install_fn, owner, read_uint8_array, set_array_index, set_prop,
    throw_service_error,
};

struct FileHandleBrand {
    id: WorkspaceHandleId,
    generation: u64,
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
    pub(super) fn install_workspace_fs<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        for (name, kind) in [
            ("openFileDialog", PortalDialogKind::OpenFile),
            ("saveFileDialog", PortalDialogKind::SaveFile),
            ("openDirectoryDialog", PortalDialogKind::OpenDirectory),
        ] {
            let weak = Rc::downgrade(self);
            install_fn(s, services, name, move |s, args| {
                Ok(owner(&weak, s)?.start_dialog(s, kind, args.get(0))?.into())
            })?;
        }
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openAuthorizedDirectory", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?
                .open_authorized_directory(s, args.get(0))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "persistHandle", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?.persist_file_handle(s, args.get(0))?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "restoreBookmark", move |s, args| {
            require_args(s, args.length(), 1)?;
            Ok(owner(&weak, s)?
                .restore_file_bookmark(s, args.get(0))?
                .into())
        })?;
        for (list, revoke, inventory) in [
            ("listBookmarks", "revokeBookmark", GrantInventory::Bookmarks),
            ("listGrants", "revokeGrant", GrantInventory::All),
        ] {
            let weak = Rc::downgrade(self);
            install_fn(s, services, list, move |s, _| {
                Ok(owner(&weak, s)?.list_file_grants(s, inventory)?.into())
            })?;
            let weak = Rc::downgrade(self);
            install_fn(s, services, revoke, move |s, args| {
                require_args(s, args.length(), 1)?;
                Ok(owner(&weak, s)?
                    .revoke_file_grant(s, args.get(0), inventory)?
                    .into())
            })?;
        }
        let weak = Rc::downgrade(self);
        install_fn(s, services, "clearGrants", move |s, _| {
            Ok(owner(&weak, s)?.clear_file_grants(s)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "watchDirectory", move |s, args| {
            let callback = expect_function(s, args.get(2))?;
            Ok(owner(&weak, s)?
                .start_watch_directory(s, args.get(0), args.get(1), callback)?
                .into())
        })
    }

    fn require_file_gesture(&self, ctx: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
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

    fn create_workspace_request<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<(u64, Arc<AtomicBool>, v8::Local<'s, v8::Object>)> {
        self.require_creation(ctx)?;
        if self.fs.workspace_pending.borrow().len() >= MAX_PENDING_WORKSPACE_OPS {
            return Err(throw_range_error(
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

    fn queue_workspace_result(&self, op_id: u64, result: Result<WorkspaceValue, ServiceError>) {
        self.fs
            .push_ready(FsEvent::WorkspaceDone { op_id, result }, &self.wake);
    }

    fn start_dialog<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        kind: PortalDialogKind,
        options_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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

    fn open_authorized_directory<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        path_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
        ctx: &mut v8::PinScope<'_, '_>,
        handle: v8::Local<'_, v8::Value>,
    ) -> JsResult<String> {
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
        s: &mut v8::PinScope<'_, '_>,
        value: v8::Local<'_, v8::Value>,
    ) -> JsResult<Option<WorkspaceHandleId>> {
        let brand = {
            v8::tc_scope!(let tc, s);
            tc.set_capture_message(false);
            let result = read_brand::<FileHandleBrand>(tc, value, Brand::FileHandle);
            if tc.has_terminated() {
                tc.rethrow();
                return Err(PendingException);
            }
            if result.is_err() && !tc.has_caught() {
                return Err(PendingException);
            }
            result
        };
        let Ok(brand) = brand else {
            return Ok(None);
        };
        self.validate_workspace_brand(s, &brand, Some(HandleKind::File))
            .map(Some)
    }

    pub(super) fn lookup_workspace_handle(
        &self,
        ctx: &mut v8::PinScope<'_, '_>,
        handle_id: WorkspaceHandleId,
    ) -> JsResult<OpenHandle> {
        self.fs
            .workspace_handles
            .borrow()
            .get(&handle_id)
            .cloned()
            .ok_or_else(|| throw_file_error(ctx, "InvalidState", "file handle is closed"))
    }

    pub(super) fn register_workspace_handle<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        handle: OpenHandle,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        if self.fs.workspace_handles.borrow().len() >= MAX_WORKSPACE_HANDLES {
            return Err(throw_range_error(
                s,
                "maximum open file handle limit reached",
            ));
        }
        let handle_id = WorkspaceHandleId(self.fs.alloc_id(s)?);
        let kind = handle.kind;
        let is_dir = kind == HandleKind::Dir;
        let path_args = if is_dir { 1 } else { 0 };
        let name = handle
            .path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("/");
        let obj = new_branded(
            s,
            Brand::FileHandle,
            FileHandleBrand {
                id: handle_id,
                generation: self.generation,
                kind,
            },
        )?;
        set_string_prop(s, obj, "kind", if is_dir { "dir" } else { "file" })?;
        set_string_prop(s, obj, "name", name)?;
        set_string_prop(s, obj, "mode", handle.mode.as_str())?;

        let weak = Rc::downgrade(self);
        install_fn(s, obj, "close", move |s, _| {
            if let Some(work) = weak.upgrade() {
                work.fs.workspace_handles.borrow_mut().remove(&handle_id);
            }
            Ok(v8::undefined(s).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, obj, "readText", move |s, args| {
            require_args(s, args.length(), path_args)?;
            let rel = is_dir.then(|| args.get(0));
            Ok(owner(&weak, s)?
                .file_read_text(s, handle_id, rel, args.get(path_args))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, obj, "readBytes", move |s, args| {
            require_args(s, args.length(), path_args)?;
            let rel = is_dir.then(|| args.get(0));
            Ok(owner(&weak, s)?
                .file_read_bytes(s, handle_id, rel, args.get(path_args))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, obj, "writeText", move |s, args| {
            require_args(s, args.length(), path_args + 1)?;
            let rel = is_dir.then(|| args.get(0));
            Ok(owner(&weak, s)?
                .file_write_text(s, handle_id, rel, args.get(path_args))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, obj, "writeBytes", move |s, args| {
            require_args(s, args.length(), path_args + 1)?;
            let rel = is_dir.then(|| args.get(0));
            Ok(owner(&weak, s)?
                .file_write_bytes(s, handle_id, rel, args.get(path_args))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, obj, "stat", move |s, args| {
            let rel = is_dir.then(|| args.get(0));
            Ok(owner(&weak, s)?.file_stat(s, handle_id, rel)?.into())
        })?;
        if is_dir {
            let weak = Rc::downgrade(self);
            install_fn(s, obj, "readDir", move |s, args| {
                Ok(owner(&weak, s)?
                    .dir_read_dir(s, handle_id, Some(args.get(0)))?
                    .into())
            })?;
            let weak = Rc::downgrade(self);
            install_fn(s, obj, "mkdir", move |s, args| {
                require_args(s, args.length(), 1)?;
                Ok(owner(&weak, s)?
                    .dir_mkdir(s, handle_id, args.get(0), args.get(1))?
                    .into())
            })?;
            let weak = Rc::downgrade(self);
            install_fn(s, obj, "rename", move |s, args| {
                require_args(s, args.length(), 2)?;
                Ok(owner(&weak, s)?
                    .dir_rename(s, handle_id, args.get(0), args.get(1))?
                    .into())
            })?;
            let weak = Rc::downgrade(self);
            install_fn(s, obj, "remove", move |s, args| {
                require_args(s, args.length(), 1)?;
                Ok(owner(&weak, s)?
                    .dir_remove(s, handle_id, args.get(0), args.get(1))?
                    .into())
            })?;
        }
        self.fs
            .workspace_handles
            .borrow_mut()
            .insert(handle_id, handle);
        Ok(obj)
    }

    fn extract_workspace_brand(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        value: v8::Local<'_, v8::Value>,
        expected_kind: Option<HandleKind>,
    ) -> JsResult<WorkspaceHandleId> {
        let brand = read_brand::<FileHandleBrand>(s, value, Brand::FileHandle)?;
        self.validate_workspace_brand(s, &brand, expected_kind)
    }

    fn validate_workspace_brand(
        &self,
        s: &mut v8::PinScope<'_, '_>,
        brand: &FileHandleBrand,
        expected_kind: Option<HandleKind>,
    ) -> JsResult<WorkspaceHandleId> {
        if brand.generation != self.generation {
            return Err(throw_file_error(
                s,
                "InvalidState",
                "file handle belongs to another session",
            ));
        }
        if expected_kind.is_some_and(|kind| brand.kind != kind) {
            return Err(throw_type_error(s, "unexpected file handle kind"));
        }
        Ok(brand.id)
    }

    fn file_read_text<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
        opts_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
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
                    },
                );
            }
        }
        Ok(req)
    }

    fn file_read_bytes<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
        opts_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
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
                    },
                );
            }
        }
        Ok(req)
    }

    fn file_write_text<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
        text_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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

    fn file_write_bytes<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
        bytes_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        if !handle.mode.can_write() {
            return Err(throw_file_error(
                ctx,
                "PermissionDenied",
                "file handle is read-only",
            ));
        }
        let rel = parse_optional_rel(ctx, rel_val)?;
        let view = v8::Local::<v8::Uint8Array>::try_from(bytes_val)
            .map_err(|_| throw_type_error(ctx, "writeBytes requires a Uint8Array"))?;
        let bytes = read_uint8_array(ctx, view, MAX_WRITE_BYTES, "write payload")?;
        self.write_bytes_inner(ctx, handle, rel, bytes)
    }

    fn write_bytes_inner<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle: OpenHandle,
        rel: Option<String>,
        bytes: Vec<u8>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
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
                    },
                );
            }
        }
        Ok(req)
    }

    fn file_stat<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        let target = match (handle.kind, rel.as_deref()) {
                            (HandleKind::Dir, Some(r)) if !r.is_empty() => {
                                resolve_scoped_path(Path::new(&handle.path), r, false)?
                            }
                            _ => PathBuf::from(&handle.path),
                        };
                        stat_path(&target).map(WorkspaceValue::Stat)
                    },
                );
            }
        }
        Ok(req)
    }

    fn dir_read_dir<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: Option<v8::Local<'s, v8::Value>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        let root = Path::new(&handle.path);
                        let target = match rel.as_deref() {
                            Some(r) if !r.is_empty() => resolve_scoped_path(root, r, false)?,
                            _ => root.to_path_buf(),
                        };
                        read_dir_entries(root, &target).map(WorkspaceValue::DirEntries)
                    },
                );
            }
        }
        Ok(req)
    }

    fn dir_mkdir<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: v8::Local<'s, v8::Value>,
        opts_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        mkdir_scoped(Path::new(&handle.path), &rel, recursive)
                            .map(|()| WorkspaceValue::Void)
                    },
                );
            }
        }
        Ok(req)
    }

    fn dir_rename<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        from_val: v8::Local<'s, v8::Value>,
        to_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        rename_scoped(Path::new(&handle.path), &from_rel, &to_rel)
                            .map(|()| WorkspaceValue::Void)
                    },
                );
            }
        }
        Ok(req)
    }

    fn dir_remove<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_id: WorkspaceHandleId,
        rel_val: v8::Local<'s, v8::Value>,
        opts_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        remove_scoped(Path::new(&handle.path), &rel, recursive)
                            .map(|()| WorkspaceValue::Void)
                    },
                );
            }
        }
        Ok(req)
    }

    fn persist_file_handle<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        let grant = ceiling.authorize_persist(
                            handle.kind,
                            Path::new(&handle.path),
                            handle.mode,
                        )?;
                        let store = resolve_grant_store_path(&app_id)?;
                        let rec = persist_grant(&store, &app_id, grant)?;
                        Ok(WorkspaceValue::BookmarkToken(rec.token))
                    },
                );
            }
        }
        Ok(req)
    }

    fn restore_file_bookmark<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        token_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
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
                    },
                );
            }
        }
        Ok(req)
    }

    fn list_file_grants<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        inventory: GrantInventory,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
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
                    },
                );
            }
        }
        Ok(req)
    }

    fn revoke_file_grant<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        token_val: v8::Local<'s, v8::Value>,
        inventory: GrantInventory,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        let store = resolve_grant_store_path(&app_id)?;
                        match inventory {
                            GrantInventory::Bookmarks => revoke_workspace_grant(&store, &token),
                            GrantInventory::All => revoke_grant(&store, &token),
                        }
                        .map(WorkspaceValue::Bool)
                    },
                );
            }
        }
        Ok(req)
    }

    fn clear_file_grants<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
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
                self.fs.dispatch_live_workspace_op(
                    op_id,
                    cancelled,
                    self.wake.clone(),
                    move || {
                        clear_grants(&resolve_grant_store_path(&app_id)?).map(WorkspaceValue::Count)
                    },
                );
            }
        }
        Ok(request)
    }

    fn start_watch_directory<'s>(
        self: &Rc<Self>,
        ctx: &mut v8::PinScope<'s, '_>,
        handle_val: v8::Local<'s, v8::Value>,
        options_val: v8::Local<'s, v8::Value>,
        callback: v8::Local<'s, v8::Function>,
    ) -> JsResult<v8::Local<'s, v8::Function>> {
        self.require_creation(ctx)?;
        if self.fs.workspace_watchers.borrow().len() >= MAX_WORKSPACE_WATCHERS {
            return Err(throw_range_error(
                ctx,
                "maximum active directory watcher limit reached",
            ));
        }
        let handle_id = self.extract_workspace_brand(ctx, handle_val, Some(HandleKind::Dir))?;
        let handle = self.lookup_workspace_handle(ctx, handle_id)?;
        let (recursive, debounce_ms) = parse_watch_options(ctx, options_val)?;
        let watcher_id = self.fs.alloc_id(ctx)?;
        let weak = Rc::downgrade(self);
        let stop = new_closure(ctx, move |_, _, _| {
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
        })?;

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
                callback: Some(v8::Global::new(ctx, callback)),
            },
        );

        Ok(stop)
    }

    pub(super) fn settle_workspace_done<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        op_id: u64,
        result: Result<WorkspaceValue, ServiceError>,
    ) -> JsResult<()> {
        let Some(slot) = self.fs.workspace_pending.borrow_mut().remove(&op_id) else {
            return Ok(());
        };
        self.settle_slot_with(s, slot, |work, s, _| match result {
            Ok(value) => {
                let js_val = match value {
                    WorkspaceValue::Void => v8::undefined(s).into(),
                    WorkspaceValue::Bool(b) => v8::Boolean::new(s, b).into(),
                    WorkspaceValue::Count(count) => v8::Number::new(s, count as f64).into(),
                    WorkspaceValue::Text(text) => alloc_string(s, &text)?.into(),
                    WorkspaceValue::Bytes(bytes) => alloc_bytes(s, &bytes)?.into(),
                    WorkspaceValue::Stat(stat) => stat_to_js(s, stat)?.into(),
                    WorkspaceValue::DirEntries(entries) => dir_entries_to_js(s, entries)?.into(),
                    WorkspaceValue::Handle(None) => v8::null(s).into(),
                    WorkspaceValue::Handle(Some(handle)) => {
                        work.register_workspace_handle(s, handle)?.into()
                    }
                    WorkspaceValue::BookmarkToken(token) => alloc_string(s, &token)?.into(),
                    WorkspaceValue::Grants(list) => grants_to_js(s, list)?.into(),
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

    pub(super) fn settle_workspace_watch<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        watcher_id: u64,
        events: Vec<WatchEvent>,
    ) -> JsResult<()> {
        let callback = self
            .fs
            .workspace_watchers
            .borrow()
            .get(&watcher_id)
            .and_then(|entry| entry.callback.as_ref())
            .map(|callback| v8::Local::new(s, callback));
        let Some(callback) = callback else {
            return Ok(());
        };
        let js_events = watch_events_to_js(s, events)?;
        let recv = v8::undefined(s);
        callback
            .call(s, recv.into(), &[js_events.into()])
            .ok_or(PendingException)?;
        Ok(())
    }
}

pub(crate) fn throw_file_error(
    s: &mut v8::PinScope<'_, '_>,
    code: &str,
    message: &str,
) -> PendingException {
    throw_service_error(s, code, message)
}

pub(super) fn require_args(s: &mut v8::PinScope<'_, '_>, given: i32, min: i32) -> JsResult<()> {
    if given < min {
        return Err(throw_type_error(
            s,
            &format!("expected at least {min} arguments, got {given}"),
        ));
    }
    Ok(())
}

pub(super) fn read_bounded_utf8(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    limit: usize,
    label: &str,
) -> JsResult<String> {
    let string = v8::Local::<v8::String>::try_from(value)
        .map_err(|_| throw_type_error(s, &format!("{label} must be a string")))?;
    let len = string.utf8_length(s);
    if len > limit {
        return Err(throw_range_error(
            s,
            &format!("{label} exceeds {limit} UTF-8 bytes"),
        ));
    }
    let mut bytes = vec![0; len];
    let written = string.write_utf8_v2(s, &mut bytes, v8::WriteFlags::empty(), None);
    bytes.truncate(written);
    String::from_utf8(bytes)
        .map_err(|_| throw_type_error(s, &format!("{label} contains invalid UTF-8")))
}

pub(crate) fn parse_array<'s, R>(
    s: &mut v8::PinScope<'s, '_>,
    array: v8::Local<'s, v8::Array>,
    min: u32,
    max: u32,
    mut item: impl FnMut(&mut v8::PinScope<'s, '_>, v8::Local<'s, v8::Value>) -> JsResult<R>,
) -> JsResult<Vec<R>> {
    let count = array.length();
    if !(min..=max).contains(&count) {
        return Err(throw_range_error(
            s,
            &format!("expected {min}..={max} entries"),
        ));
    }
    let mut result = Vec::with_capacity(count as usize);
    for index in 0..count {
        let value = array.get_index(s, index).ok_or(PendingException)?;
        result.push(item(s, value)?);
    }
    Ok(result)
}

fn parse_optional_rel(
    s: &mut v8::PinScope<'_, '_>,
    value: Option<v8::Local<'_, v8::Value>>,
) -> JsResult<Option<String>> {
    value
        .filter(|v| !v.is_null_or_undefined())
        .map(|v| read_bounded_utf8(s, v, 4096, "relative path"))
        .transpose()
}

fn parse_max_bytes<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<usize> {
    if value.is_null_or_undefined() {
        return Ok(MAX_READ_BYTES);
    }
    let obj = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| throw_type_error(s, "read options must be an object"))?;
    let max = get_prop(s, obj, "maxBytes")?;
    if max.is_undefined() {
        return Ok(MAX_READ_BYTES);
    }
    let num = v8::Local::<v8::Number>::try_from(max)
        .map_err(|_| throw_type_error(s, "options.maxBytes must be a positive integer"))?
        .value();
    if !(1.0..=MAX_READ_BYTES as f64).contains(&num) || num.fract() != 0.0 {
        return Err(throw_range_error(
            s,
            &format!("options.maxBytes must be between 1 and {MAX_READ_BYTES}"),
        ));
    }
    Ok(num as usize)
}

fn parse_recursive_option<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<bool> {
    if value.is_null_or_undefined() {
        return Ok(false);
    }
    let obj = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| throw_type_error(s, "options must be an object"))?;
    let rec = get_prop(s, obj, "recursive")?;
    if rec.is_undefined() {
        return Ok(false);
    }
    v8::Local::<v8::Boolean>::try_from(rec)
        .map(|value| value.is_true())
        .map_err(|_| throw_type_error(s, "options.recursive must be a boolean"))
}

pub(super) fn parse_dialog_options<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<(DialogOptions, bool)> {
    if value.is_null_or_undefined() {
        return Ok((DialogOptions::default(), false));
    }
    let obj = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| throw_type_error(s, "dialog options must be an object"))?;
    let mut opts = DialogOptions::default();
    let title = get_prop(s, obj, "title")?;
    if !title.is_undefined() {
        opts.title = Some(read_bounded_utf8(s, title, 256, "dialog title")?);
    }
    let suggested = get_prop(s, obj, "suggestedName")?;
    if !suggested.is_undefined() {
        opts.suggested_name = Some(read_bounded_utf8(
            s,
            suggested,
            256,
            "dialog suggestedName",
        )?);
    }
    let ro = get_prop(s, obj, "readOnly")?;
    let read_only = if ro.is_undefined() {
        false
    } else {
        v8::Local::<v8::Boolean>::try_from(ro)
            .map_err(|_| throw_type_error(s, "dialog options.readOnly must be a boolean"))?
            .is_true()
    };
    let filters = get_prop(s, obj, "filters")?;
    if !filters.is_undefined() {
        let arr = v8::Local::<v8::Array>::try_from(filters)
            .map_err(|_| throw_type_error(s, "dialog options.filters must be an array"))?;
        for idx in 0..arr.length().min(32) {
            let item = arr.get_index(s, idx).ok_or(PendingException)?;
            let filter = v8::Local::<v8::Object>::try_from(item)
                .map_err(|_| throw_type_error(s, "each dialog filter must be an object"))?;
            let name = get_prop(s, filter, "name")?;
            let name = read_bounded_utf8(s, name, 128, "filter name")?;
            let extensions = get_prop(s, filter, "extensions")?;
            let extensions = v8::Local::<v8::Array>::try_from(extensions)
                .map_err(|_| throw_type_error(s, "filter.extensions must be a string array"))?;
            let count = extensions.length().min(64);
            let mut parsed = Vec::with_capacity(count as usize);
            for index in 0..count {
                let extension = extensions.get_index(s, index).ok_or(PendingException)?;
                parsed.push(read_bounded_utf8(s, extension, 32, "filter extension")?);
            }
            opts.filters.push(DialogFilter {
                name,
                extensions: parsed,
            });
        }
    }
    Ok((opts, read_only))
}

pub(super) fn parse_watch_options<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<(bool, u64)> {
    if value.is_null_or_undefined() {
        return Ok((false, DEFAULT_WATCH_DEBOUNCE_MS));
    }
    let obj = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| throw_type_error(s, "watchDirectory options must be an object"))?;
    let rec = get_prop(s, obj, "recursive")?;
    let recursive = if rec.is_undefined() {
        false
    } else {
        v8::Local::<v8::Boolean>::try_from(rec)
            .map_err(|_| throw_type_error(s, "options.recursive must be a boolean"))?
            .is_true()
    };
    let debounce = get_prop(s, obj, "debounceMs")?;
    let debounce_ms = if debounce.is_undefined() {
        DEFAULT_WATCH_DEBOUNCE_MS
    } else {
        let num = v8::Local::<v8::Number>::try_from(debounce)
            .map_err(|_| throw_type_error(s, "options.debounceMs must be a positive integer"))?
            .value();
        if !(MIN_WATCH_DEBOUNCE_MS as f64..=MAX_WATCH_DEBOUNCE_MS as f64).contains(&num)
            || num.fract() != 0.0
        {
            return Err(throw_range_error(
                s,
                &format!(
                    "options.debounceMs must be between {MIN_WATCH_DEBOUNCE_MS} and {MAX_WATCH_DEBOUNCE_MS}"
                ),
            ));
        }
        num as u64
    };
    Ok((recursive, debounce_ms))
}

pub(super) fn set_string_prop<'s>(
    s: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    name: &str,
    value: &str,
) -> JsResult<()> {
    let value = alloc_string(s, value)?;
    set_prop(s, obj, name, value.into())
}

fn stat_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    stat: FileStat,
) -> JsResult<v8::Local<'s, v8::Object>> {
    let obj = v8::Object::new(s);
    let is_file = v8::Boolean::new(s, stat.is_file);
    let is_dir = v8::Boolean::new(s, stat.is_dir);
    let size = v8::Number::new(s, stat.size as f64);
    let modified = match stat.modified_ms {
        Some(ms) => v8::Number::new(s, ms as f64).into(),
        None => v8::null(s).into(),
    };
    set_prop(s, obj, "isFile", is_file.into())?;
    set_prop(s, obj, "isDir", is_dir.into())?;
    set_prop(s, obj, "size", size.into())?;
    set_prop(s, obj, "modifiedMs", modified)?;
    Ok(obj)
}

fn dir_entries_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    entries: Vec<DirEntry>,
) -> JsResult<v8::Local<'s, v8::Array>> {
    let arr = v8::Array::new(s, 0);
    for (idx, entry) in (0_u32..).zip(entries) {
        let obj = v8::Object::new(s);
        let is_file = v8::Boolean::new(s, entry.is_file);
        let is_dir = v8::Boolean::new(s, entry.is_dir);
        let size = v8::Number::new(s, entry.size as f64);
        set_string_prop(s, obj, "name", &entry.name)?;
        set_prop(s, obj, "isFile", is_file.into())?;
        set_prop(s, obj, "isDir", is_dir.into())?;
        set_prop(s, obj, "size", size.into())?;
        set_array_index(s, arr, idx, obj.into())?;
    }
    Ok(arr)
}

fn grants_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    records: Vec<GrantInfo>,
) -> JsResult<v8::Local<'s, v8::Array>> {
    let arr = v8::Array::new(s, 0);
    for (idx, rec) in (0_u32..).zip(records) {
        let obj = v8::Object::new(s);
        set_string_prop(s, obj, "token", &rec.token)?;
        set_string_prop(s, obj, "kind", rec.kind)?;
        set_string_prop(s, obj, "label", &rec.label)?;
        set_string_prop(s, obj, "mode", rec.mode.as_str())?;
        let created = v8::Number::new(s, rec.created_ms as f64);
        set_prop(s, obj, "createdMs", created.into())?;
        set_array_index(s, arr, idx, obj.into())?;
    }
    Ok(arr)
}

fn watch_events_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    events: Vec<WatchEvent>,
) -> JsResult<v8::Local<'s, v8::Array>> {
    let arr = v8::Array::new(s, 0);
    for (idx, ev) in (0_u32..).zip(events) {
        let obj = v8::Object::new(s);
        set_string_prop(s, obj, "path", &ev.path)?;
        set_string_prop(s, obj, "kind", ev.kind.as_str())?;
        set_array_index(s, arr, idx, obj.into())?;
    }
    Ok(arr)
}
