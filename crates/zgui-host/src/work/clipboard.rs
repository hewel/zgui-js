//! Session-owned clipboard requests routed through the platform `Clipboard` contract.
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use host_services::fs::FileMode;
use js_runtime::{
    JsResult, v8,
    v8_helpers::{alloc_string, get_prop, throw_range_error, throw_type_error},
};
use zgui::platform::{
    Clipboard, ClipboardData, ClipboardError, ClipboardFormat, ClipboardKind, ClipboardSerial,
    ClipboardWriteOptions,
};

use super::{
    MAX_DIRECT_IMAGE_BYTES, Mode, Work,
    coordinator::{ClockTag, ImagePool, PromiseSlot, Settled, SlotSpec},
    expect_array, expect_object, install_fn, optional_string, owner, read_uint8_array, set_prop,
    string_to_utf8, throw_service_error,
};

const MAX_CLIPBOARD_REQUESTS: usize = 64;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 8 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipboardRequestKind {
    ReadText,
    ReadImage,
    ReadFiles,
    Write,
}

enum ClipboardOp {
    Read {
        id: u64,
        format: ClipboardFormat,
    },
    Write {
        id: u64,
        data: ClipboardData,
        options: ClipboardWriteOptions,
    },
}

pub(crate) enum ClipboardResult {
    Void,
    Text(Option<String>),
    Image(Option<Arc<[u8]>>),
    Files { paths: Vec<PathBuf>, cut: bool },
    Err { code: &'static str, message: String },
}

pub(crate) struct ClipboardCompletion {
    id: u64,
    result: ClipboardResult,
}

pub(super) struct ClipboardState {
    allow_read: bool,
    active: RefCell<HashMap<u64, (ClipboardRequestKind, PromiseSlot)>>,
    ops: RefCell<VecDeque<ClipboardOp>>,
    completions: RefCell<VecDeque<ClipboardCompletion>>,
    in_flight_reads: RefCell<HashMap<ClipboardSerial, u64>>,
}

impl ClipboardState {
    pub(super) fn new(allow_read: bool) -> Self {
        Self {
            allow_read,
            active: RefCell::new(HashMap::new()),
            ops: RefCell::new(VecDeque::new()),
            completions: RefCell::new(VecDeque::new()),
            in_flight_reads: RefCell::new(HashMap::new()),
        }
    }

    pub(super) fn has_ops(&self) -> bool {
        !self.ops.borrow().is_empty()
    }

    pub(super) fn has_completions(&self) -> bool {
        !self.completions.borrow().is_empty()
    }

    pub(super) fn next_completion(&self) -> Option<ClipboardCompletion> {
        self.completions.borrow_mut().pop_front()
    }

    pub(super) fn clear(&self) {
        self.ops.borrow_mut().clear();
        self.completions.borrow_mut().clear();
        self.in_flight_reads.borrow_mut().clear();
        self.active.borrow_mut().clear();
    }
}

impl Work {
    pub(super) fn install_clipboard<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        for (name, kind, no_args_error) in [
            (
                "readClipboardText",
                ClipboardRequestKind::ReadText,
                Some("readClipboardText takes no arguments"),
            ),
            (
                "readClipboardImage",
                ClipboardRequestKind::ReadImage,
                Some("readClipboardImage takes no arguments"),
            ),
            (
                "readClipboardSystemEntries",
                ClipboardRequestKind::ReadFiles,
                None,
            ),
        ] {
            let weak = Rc::downgrade(self);
            install_fn(s, services, name, move |s, args| {
                if args.length() != 0
                    && let Some(message) = no_args_error
                {
                    return Err(throw_type_error(s, message));
                }
                Ok(owner(&weak, s)?.start_clipboard_read(s, kind)?.into())
            })?;
        }
        let weak = Rc::downgrade(self);
        install_fn(
            s,
            services,
            "writeClipboardSystemEntries",
            move |s, args| {
                let entries = expect_array(s, args.get(0))?;
                let options = args.get(1);
                let options = if options.is_null_or_undefined() {
                    None
                } else {
                    Some(expect_object(s, options)?)
                };
                Ok(owner(&weak, s)?
                    .start_clipboard_write_files(s, entries, options)?
                    .into())
            },
        )?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "writeClipboardText", move |s, args| {
            match args.length() {
                0 => {
                    return Err(throw_type_error(
                        s,
                        "writeClipboardText requires a text string",
                    ));
                }
                1..=2 => {}
                _ => {
                    return Err(throw_type_error(
                        s,
                        "writeClipboardText accepts at most two arguments",
                    ));
                }
            }
            Ok(owner(&weak, s)?
                .start_clipboard_write_text(s, args.get(0), args.get(1))?
                .into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "writeClipboardImage", move |s, args| {
            match args.length() {
                0 => {
                    return Err(throw_type_error(
                        s,
                        "writeClipboardImage requires a Uint8Array or ImageHandle",
                    ));
                }
                1..=2 => {}
                _ => {
                    return Err(throw_type_error(
                        s,
                        "writeClipboardImage accepts at most two arguments",
                    ));
                }
            }
            Ok(owner(&weak, s)?
                .start_clipboard_write_image(s, args.get(0), args.get(1))?
                .into())
        })
    }

    fn require_clipboard_read(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<()> {
        self.require_creation(s)?;
        if self.clipboard.allow_read || self.in_user_gesture() {
            return Ok(());
        }
        Err(throw_service_error(
            s,
            "E_CAPABILITY",
            "clipboard read requires capabilities.clipboard.read or an active user gesture",
        ))
    }

    fn enqueue_clipboard_request<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        kind: ClipboardRequestKind,
        op: impl FnOnce(u64) -> ClipboardOp,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        if self.clipboard.active.borrow().len() >= MAX_CLIPBOARD_REQUESTS {
            return Err(throw_range_error(
                s,
                "concurrent clipboard request limit reached",
            ));
        }
        let id = self.id(s)?;
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(ClockTag::Virtual).with_on_cancel(move |_| {
            if let Some(work) = weak.upgrade() {
                work.cleanup_clipboard_id(id);
            }
        });
        let (slot, _, object) = self.admit_slot_request(s, spec, "clipboard request cancelled")?;
        self.clipboard.active.borrow_mut().insert(id, (kind, slot));
        self.clipboard.ops.borrow_mut().push_back(op(id));
        (self.wake)();
        Ok(object)
    }

    fn start_clipboard_read<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        kind: ClipboardRequestKind,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_clipboard_read(s)?;
        let format = match kind {
            ClipboardRequestKind::ReadText => ClipboardFormat::Text,
            ClipboardRequestKind::ReadImage => ClipboardFormat::Image,
            ClipboardRequestKind::ReadFiles => {
                if !self.fs.allows_system_read() {
                    return Err(throw_service_error(
                        s,
                        "E_CAPABILITY",
                        "requires capabilities.systemFiles.read",
                    ));
                }
                ClipboardFormat::FileSelection
            }
            ClipboardRequestKind::Write => unreachable!(),
        };
        self.enqueue_clipboard_request(s, kind, |id| ClipboardOp::Read { id, format })
    }

    fn start_clipboard_write_text<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        let string = v8::Local::<v8::String>::try_from(value)
            .map_err(|_| throw_type_error(s, "clipboard text must be a string"))?;
        let len = string.utf8_length(s);
        if len > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(throw_range_error(s, "clipboard text exceeds 8 MiB limit"));
        }
        // Clipboard MIME payloads are length-delimited, including any embedded NUL.
        let text = string_to_utf8(s, string, len)?;
        let write_options = parse_write_options(s, options)?;
        self.enqueue_clipboard_request(s, ClipboardRequestKind::Write, |id| ClipboardOp::Write {
            id,
            data: ClipboardData::Text(text.into()),
            options: write_options,
        })
    }

    fn start_clipboard_write_image<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        source: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        let write_options = parse_write_options(s, options)?;
        let handle;
        let bytes = if let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(source) {
            Cow::Owned(clipboard_image_bytes(s, view)?)
        } else {
            handle = self.image_handle_bytes(s, source)?;
            Cow::Borrowed(handle.as_ref())
        };
        if !bytes.starts_with(&PNG_SIGNATURE) {
            return Err(throw_service_error(
                s,
                "UnsupportedFormat",
                "clipboard image bytes must be PNG-encoded",
            ));
        }
        self.enqueue_clipboard_request(s, ClipboardRequestKind::Write, |id| ClipboardOp::Write {
            id,
            data: ClipboardData::Image {
                media_type: "image/png".into(),
                bytes: bytes.into_owned(),
            },
            options: write_options,
        })
    }

    pub(super) fn image_source_bytes<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        source: v8::Local<'s, v8::Value>,
    ) -> JsResult<Arc<[u8]>> {
        if let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(source) {
            Ok(Arc::from(clipboard_image_bytes(s, view)?))
        } else {
            self.image_handle_bytes(s, source)
        }
    }

    fn image_handle_bytes<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        source: v8::Local<'s, v8::Value>,
    ) -> JsResult<Arc<[u8]>> {
        let invalid = |s: &mut v8::PinScope<'_, '_>| {
            throw_type_error(s, "expected a Uint8Array or live ImageHandle")
        };
        let handle = v8::Local::<v8::Object>::try_from(source).map_err(|_| invalid(s))?;
        let src = get_prop(s, handle, "src")?;
        let src = v8::Local::<v8::String>::try_from(src).map_err(|_| invalid(s))?;
        let len = src.utf8_length(s);
        let src = string_to_utf8(s, src, len)?;
        self.image_blobs.lookup(&src).ok_or_else(|| {
            throw_service_error(
                s,
                "InvalidState",
                "image handle is released or does not belong to this session",
            )
        })
    }

    fn start_clipboard_write_files<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        entries: v8::Local<'s, v8::Array>,
        options: Option<v8::Local<'s, v8::Object>>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        let action = if let Some(options) = options {
            let action = get_prop(s, options, "action")?;
            optional_string(s, action)?
        } else {
            None
        };
        let cut = match action.as_deref() {
            None | Some("copy") => false,
            Some("cut") => true,
            _ => return Err(throw_type_error(s, "clipboard action must be copy or cut")),
        };
        let options = options.map_or_else(|| v8::undefined(s).into(), Into::into);
        let options = parse_write_options(s, options)?;
        let mode = if cut {
            FileMode::ReadWrite
        } else {
            FileMode::Read
        };
        let paths = self.clipboard_system_paths(s, entries, mode)?;
        self.enqueue_clipboard_request(s, ClipboardRequestKind::Write, |id| ClipboardOp::Write {
            id,
            data: ClipboardData::FileSelection { paths, cut },
            options,
        })
    }

    fn cleanup_clipboard_id(&self, id: u64) {
        self.clipboard.active.borrow_mut().remove(&id);
        self.clipboard.ops.borrow_mut().retain(|op| match op {
            ClipboardOp::Read { id: other, .. } | ClipboardOp::Write { id: other, .. } => {
                *other != id
            }
        });
        self.clipboard
            .completions
            .borrow_mut()
            .retain(|completion| completion.id != id);
        self.clipboard
            .in_flight_reads
            .borrow_mut()
            .retain(|_, other| *other != id);
    }

    /// Dispatches queued clipboard requests against the active platform backend.
    pub(crate) fn drain_clipboard(&self, clipboard: &dyn Clipboard) -> bool {
        let mut produced_completion = false;
        while let Some(op) = self.clipboard.ops.borrow_mut().pop_front() {
            match op {
                ClipboardOp::Write { id, data, options } => {
                    if !self.clipboard.active.borrow().contains_key(&id) {
                        continue;
                    }
                    let result = match clipboard.write(ClipboardKind::Standard, data, options) {
                        Ok(()) => ClipboardResult::Void,
                        Err(error) => map_clipboard_error(error),
                    };
                    self.clipboard
                        .completions
                        .borrow_mut()
                        .push_back(ClipboardCompletion { id, result });
                    produced_completion = true;
                }
                ClipboardOp::Read { id, format } => {
                    if !self.clipboard.active.borrow().contains_key(&id) {
                        continue;
                    }
                    let serial = clipboard.read(ClipboardKind::Standard, format);
                    self.clipboard
                        .in_flight_reads
                        .borrow_mut()
                        .insert(serial, id);
                }
            }
        }
        if produced_completion {
            (self.wake)();
        }
        produced_completion
    }

    pub(crate) fn owns_clipboard_read(&self, serial: ClipboardSerial) -> bool {
        self.clipboard
            .in_flight_reads
            .borrow()
            .contains_key(&serial)
    }

    pub(crate) fn finish_clipboard_read(
        &self,
        serial: ClipboardSerial,
        result: Result<ClipboardData, ClipboardError>,
    ) {
        let Some(id) = self.clipboard.in_flight_reads.borrow_mut().remove(&serial) else {
            return;
        };
        let kind = match self.clipboard.active.borrow().get(&id) {
            Some(&(kind, _)) => kind,
            None => return,
        };
        let mapped = match (kind, result) {
            (ClipboardRequestKind::ReadText, Ok(ClipboardData::Text(text))) => {
                ClipboardResult::Text(Some(text.as_str().to_owned()))
            }
            (ClipboardRequestKind::ReadImage, Ok(ClipboardData::Image { bytes, .. })) => {
                ClipboardResult::Image(Some(Arc::from(bytes)))
            }
            (
                ClipboardRequestKind::ReadText,
                Err(ClipboardError::Empty(_) | ClipboardError::UnavailableFormat(_)),
            ) => ClipboardResult::Text(None),
            (
                ClipboardRequestKind::ReadImage,
                Err(ClipboardError::Empty(_) | ClipboardError::UnavailableFormat(_)),
            ) => ClipboardResult::Image(None),
            (ClipboardRequestKind::ReadFiles, Ok(ClipboardData::FileSelection { paths, cut }))
                if !paths.is_empty() =>
            {
                ClipboardResult::Files { paths, cut }
            }
            (
                ClipboardRequestKind::ReadFiles,
                Ok(ClipboardData::FileSelection { .. })
                | Err(
                    ClipboardError::Empty(_)
                    | ClipboardError::UnsupportedFormat(_)
                    | ClipboardError::UnavailableFormat(_),
                ),
            ) => ClipboardResult::Files {
                paths: Vec::new(),
                cut: false,
            },
            (_, Err(error)) => map_clipboard_error(error),
            (_, Ok(_)) => ClipboardResult::Err {
                code: "UnsupportedFormat",
                message: "clipboard returned an unexpected format".into(),
            },
        };
        self.clipboard
            .completions
            .borrow_mut()
            .push_back(ClipboardCompletion { id, result: mapped });
    }

    pub(crate) fn settle_clipboard<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        completion: ClipboardCompletion,
    ) -> JsResult<()> {
        if self.mode.get() != Mode::Mounted {
            return Ok(());
        }
        let Some((_, slot)) = self.clipboard.active.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        self.settle_slot_with(s, slot, |work, s, _| match completion.result {
            ClipboardResult::Void => Ok(Settled::Resolve(v8::undefined(s).into())),
            ClipboardResult::Text(Some(text)) => {
                Ok(Settled::Resolve(alloc_string(s, &text)?.into()))
            }
            ClipboardResult::Text(None) | ClipboardResult::Image(None) => {
                Ok(Settled::Resolve(v8::null(s).into()))
            }
            ClipboardResult::Files { paths, cut } => {
                if paths.is_empty() {
                    return Ok(Settled::Resolve(v8::null(s).into()));
                }
                let entries = work.redeem_system_paths(s, &paths)?;
                let value = v8::Object::new(s);
                let action = alloc_string(s, if cut { "cut" } else { "copy" })?;
                set_prop(s, value, "action", action.into())?;
                set_prop(s, value, "entries", entries.into())?;
                Ok(Settled::Resolve(value.into()))
            }
            ClipboardResult::Image(Some(bytes)) => {
                if !(1..=MAX_DIRECT_IMAGE_BYTES as usize).contains(&bytes.len()) {
                    return Ok(Settled::Reject {
                        code: "TooLarge",
                        message: "clipboard image exceeds 8 MiB limit".into(),
                    });
                }
                if !work.images.can_admit(ImagePool::Direct, bytes.len()) {
                    return Ok(Settled::Reject {
                        code: "TooLarge",
                        message: "session direct image budget exceeded".into(),
                    });
                }
                let handle = work.lease_encoded_image(s, ImagePool::Direct, bytes)?;
                Ok(Settled::Resolve(handle.into()))
            }
            ClipboardResult::Err { code, message } => Ok(Settled::Reject { code, message }),
        })?;
        Ok(())
    }
}

fn clipboard_image_bytes(
    s: &mut v8::PinScope<'_, '_>,
    view: v8::Local<'_, v8::Uint8Array>,
) -> JsResult<Vec<u8>> {
    let bytes = read_uint8_array(
        s,
        view,
        MAX_DIRECT_IMAGE_BYTES as usize,
        "clipboard image bytes",
    )?;
    if bytes.is_empty() {
        return Err(throw_range_error(
            s,
            "clipboard image bytes must be between 1 byte and 8 MiB",
        ));
    }
    Ok(bytes)
}

fn parse_write_options<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<ClipboardWriteOptions> {
    if value.is_null_or_undefined() {
        return Ok(ClipboardWriteOptions::default());
    }
    let object = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| throw_type_error(s, "clipboard write options must be an object"))?;
    let value = get_prop(s, object, "secret")?;
    let secret = if value.is_undefined() {
        false
    } else {
        v8::Local::<v8::Boolean>::try_from(value)
            .map(|flag| flag.is_true())
            .map_err(|_| throw_type_error(s, "clipboard write options.secret must be a boolean"))?
    };
    Ok(if secret {
        ClipboardWriteOptions::SECRET
    } else {
        ClipboardWriteOptions::default()
    })
}

fn map_clipboard_error(error: ClipboardError) -> ClipboardResult {
    let code = match &error {
        ClipboardError::Empty(_) => "Empty",
        ClipboardError::UnavailableFormat(_) => "UnavailableFormat",
        ClipboardError::UnsupportedFormat(_) => "UnsupportedFormat",
        ClipboardError::UnsupportedKind(_) => "UnsupportedKind",
        ClipboardError::TimedOut => "TimedOut",
        ClipboardError::Backend(_) => "Backend",
        _ => "Backend",
    };
    ClipboardResult::Err {
        code,
        message: error.to_string(),
    }
}
