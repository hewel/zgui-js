//! The desktop's clipboards, over the connection the window already owns.

mod files;
pub mod mime;
pub mod pipe;
pub mod selection;

pub use crate::clipboard::selection::Selections;

use std::sync::Arc;

use zgui_platform::{
    Clipboard, ClipboardData, ClipboardError, ClipboardFormat, ClipboardKind, ClipboardSerial,
    ClipboardSerials, ClipboardWriteOptions, WakeReason,
};

/// The compositor's data device, seen as the two clipboards a desktop has.
///
/// # Why a read is a request and not a return value
///
/// The content belongs to another process. Reading it means asking that process to write into a
/// pipe and then reading the pipe, and there is no bound on how long it takes to answer.
/// [`Clipboard::read`] therefore starts the transfer on a thread of its own and the answer arrives
/// later as a wake — which is the shape the contract already has and the only shape this desktop
/// can honestly satisfy.
///
/// [`Clipboard::read_blocking`] still answers where it can. Two cases where it can: this
/// application owns the selection, in which case the value is here and no process has to be asked
/// at all; and another process answers within a quarter of a second, which is what this project
/// elsewhere calls a human-visible wait. Past that it refuses and the caller falls back to the
/// request, where the wait is on a thread nobody is watching.
///
/// # What crosses
///
/// Plain text and PNG images cross both clipboards. File selections cross only the standard
/// clipboard, using the native file-manager formats without discarding copy or cut intent.
/// Markup and the legacy bare file-list representation are unsupported.
#[derive(Debug)]
pub struct WaylandClipboard {
    /// Identifiers for reads answered through the loop.
    serials: ClipboardSerials,
    /// The devices, the offers, and what this application owns.
    selections: Arc<Selections>,
}

impl Default for WaylandClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl WaylandClipboard {
    /// A clipboard with no devices yet, which every request refuses until one arrives.
    pub fn new() -> Self {
        Self {
            serials: ClipboardSerials::new(),
            selections: Arc::new(Selections::default()),
        }
    }

    /// The devices and offers, which the loop keeps up to date.
    pub const fn selections(&self) -> &Arc<Selections> {
        &self.selections
    }
}

impl Clipboard for WaylandClipboard {
    fn read(&self, kind: ClipboardKind, format: ClipboardFormat) -> ClipboardSerial {
        let serial = self.serials.take();
        if let Err(error) = validate_read(kind, format) {
            self.selections.answer(serial, Err(error));
            return serial;
        }
        // Owned by this application: the value is here, and asking a process for what it already
        // has would be a round trip to itself — which on a single connection is a deadlock.
        if let Some(answer) = self.selections.owned(kind, format) {
            self.selections.answer(serial, answer);
            return serial;
        }
        match self.selections.start_read(kind, format) {
            Ok(pending) => pending.answer_on_a_thread(Arc::clone(&self.selections), serial),
            Err(error) => self.selections.answer(serial, Err(error)),
        }
        serial
    }

    fn read_blocking(
        &self,
        kind: ClipboardKind,
        format: ClipboardFormat,
    ) -> Result<ClipboardData, ClipboardError> {
        validate_read(kind, format)?;
        if let Some(answer) = self.selections.owned(kind, format) {
            return answer;
        }
        // Bounded by what a person would notice, because the thread waiting here is the one that
        // also reads input. Past the bound the caller is told to ask again through the loop.
        self.selections
            .start_read(kind, format)?
            .answer_now(pipe::IMPATIENCE)
    }

    fn write(
        &self,
        kind: ClipboardKind,
        data: ClipboardData,
        options: ClipboardWriteOptions,
    ) -> Result<(), ClipboardError> {
        match &data {
            ClipboardData::Text(_) => {}
            ClipboardData::Image { media_type, .. }
                if media_type.eq_ignore_ascii_case(mime::PNG) => {}
            ClipboardData::FileSelection { .. } => validate_read(kind, data.format())?,
            _ => return Err(ClipboardError::UnsupportedFormat(data.format())),
        }
        self.selections.take_selection(kind, Some(data), options)
    }

    fn clear(&self, kind: ClipboardKind) -> Result<(), ClipboardError> {
        self.selections
            .take_selection(kind, None, ClipboardWriteOptions::default())
    }
}

fn validate_read(kind: ClipboardKind, format: ClipboardFormat) -> Result<(), ClipboardError> {
    if !mime::is_supported(format) {
        return Err(ClipboardError::UnsupportedFormat(format));
    }
    if format == ClipboardFormat::FileSelection && kind != ClipboardKind::Standard {
        return Err(ClipboardError::UnsupportedKind(kind));
    }
    Ok(())
}

/// Where a clipboard answer goes.
pub(crate) fn deliver(
    waker: Option<&Arc<dyn zgui_platform::Waker>>,
    serial: ClipboardSerial,
    result: Result<ClipboardData, ClipboardError>,
) {
    let Some(waker) = waker else {
        tracing::warn!("a clipboard read was started before the loop could answer it");
        return;
    };
    waker.wake(WakeReason::ClipboardRead { serial, result });
}
