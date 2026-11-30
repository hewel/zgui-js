//! Bounded Unix stream clients which exchange only owned data with their caller.
//!
//! An outbound handoff on [`Framing::Length`] is `[u32 BE payload length]`
//! followed by `[0x03][version: u8 = 1][fd_count: u8][fd_count role bytes][UTF-8 JSON]`.
//! Roles are ordered with the descriptors: `1` is a regular input, `2` an archive
//! destination directory. The outer length includes all bytes after the length field.
//! Receive `SCM_RIGHTS` with `recvmsg` at byte zero of the outer length field;
//! the descriptors are sent once even when the rest of the frame arrives in pieces.

use crate::{
    ServiceError,
    frame_stream::{self, FrameBudget, FrameStream, Modifiers, protocol},
    worker::{Publisher, UNWATCHED, Worker, pollfd},
};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg, sockopt,
};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    fmt, fs,
    io::{self, IoSlice, IoSliceMut, Write},
    mem,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex},
};

/// Maximum data bytes in an incoming or outgoing frame, excluding framing.
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SENDS: usize = 32;
const TEXT_KIND: u8 = 0x00;
const IMAGE_KIND: u8 = 0x01;
const STREAM_KIND: u8 = 0x02;
/// Length frame kind for host-to-peer descriptor transfers.
pub const HANDOFF_KIND: u8 = 0x03;
const RAW_IMAGE_KIND: u8 = 0x04;
const MAX_RAW_IMAGE_HEADER: usize = 4096;
const MAX_RAW_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const RAW_IMAGE_SEALS: libc::c_int =
    libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
/// Maximum number of handoff descriptors waiting for transfer on one socket.
pub const MAX_INFLIGHT_HANDOFF_FDS: usize = 32;
const HANDOFF_VERSION: u8 = 1;

/// Host-authored descriptor role, encoded in the handoff envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HandoffDescriptorRole {
    RegularInput = 1,
    ArchiveDestinationDir = 2,
}

/// Delimits messages on a Unix stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// UTF-8 text terminated by LF, which is not part of the delivered text.
    Line,
    /// A big-endian `u32` byte count including a kind byte.
    Length,
}

impl Framing {
    /// Checks whether a text message can be sent with this framing.
    ///
    /// # Errors
    ///
    /// Returns `TooLarge` for an oversized message and `InvalidMessage` for an
    /// embedded LF in line framing.
    pub fn validate_send(self, message: &str) -> Result<(), ServiceError> {
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(too_large());
        }
        if self == Self::Line && message.contains('\n') {
            return Err(ServiceError::new(
                "InvalidMessage",
                "line messages cannot contain LF",
            ));
        }
        Ok(())
    }
}

/// One ordered notification from the peer.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A complete UTF-8 message, excluding the wire delimiter.
    Message(String),
    /// A length frame tagged as image data; image decoding occurs separately.
    Image(Arc<[u8]>),
    /// An opted-in, immutable raw image received outside the JavaScript heap.
    RawImage(RawSocketImage),
    /// The first pending submission opened this stream ID.
    FrameStream(u64),
    /// The final notification, with an error for abnormal closure.
    Close(Option<ServiceError>),
}

/// A tightly packed, top-row-first, premultiplied sRGB RGBA8 raster from the peer.
#[derive(Debug, PartialEq, Eq)]
pub struct RawSocketImage {
    /// The request correlation token chosen by the consumer.
    pub ticket: String,
    /// The producer's identity for the raster.
    pub raster_key: String,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Always true for this wire format.
    pub premultiplied: bool,
    /// Exactly four bytes per pixel, without row padding.
    pub pixels: Arc<[u8]>,
}

/// A bounded Unix connection owned by one caller.
///
/// Dropping requests cancellation and detaches the worker without delivering a
/// cancellation event. Use [`Socket::close`] to wait for the endpoint to close.
pub struct Socket {
    worker: Worker<Event>,
    outgoing: Arc<Mutex<Outgoing>>,
    framing: Framing,
    frames: Option<Arc<frame_stream::Endpoint>>,
}

impl fmt::Debug for Socket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Socket")
            .field("framing", &self.framing)
            .field("active", &self.is_active())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Outgoing {
    queue: VecDeque<Frame>,
    bytes: usize,
    handoff_fds: usize,
    closed: bool,
}

impl Socket {
    /// Starts a nonblocking connection to an exact, canonical Unix socket path.
    ///
    /// The caller must authorize the exact path first. On Linux the worker
    /// validates and pins the socket inode through procfs before connecting.
    /// `wake` runs on the worker after an event has been published and must not block.
    ///
    /// # Errors
    ///
    /// An invalid path shape or worker setup failure returns an I/O error.
    /// Filesystem, connection and protocol failures arrive as [`Event::Close`].
    pub fn connect(
        path: PathBuf,
        framing: Framing,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        Self::start(path, framing, None, false, wake)
    }

    /// Starts a length-framed connection which accepts sealed raw image descriptors.
    ///
    /// # Errors
    /// Returns the same setup errors as [`Self::connect`].
    pub fn connect_raw_images(
        path: PathBuf,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        Self::start(path, Framing::Length, None, true, wake)
    }

    /// Starts a length-framed connection which accepts SCM_RIGHTS frame submissions.
    ///
    /// Pass the same budget to all frame sockets in the session. `None` advertises memfd
    /// only; otherwise `modifiers` lists the renderer's supported imports.
    /// `accept_raw_images` also admits independent sealed raw images on the connection.
    ///
    /// # Errors
    /// Returns the same setup errors as [`Self::connect`].
    pub fn connect_frames(
        path: PathBuf,
        budget: FrameBudget,
        modifiers: Option<Modifiers>,
        accept_raw_images: bool,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let frames = Arc::new(frame_stream::Endpoint::new(budget, modifiers, wake.clone()));
        Self::start(path, Framing::Length, Some(frames), accept_raw_images, wake)
    }

    fn start(
        path: PathBuf,
        framing: Framing,
        frames: Option<Arc<frame_stream::Endpoint>>,
        accept_raw_images: bool,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute Unix socket path without NUL",
            ));
        }
        let outgoing = Arc::new(Mutex::new(Outgoing::default()));
        let worker_outgoing = Arc::clone(&outgoing);
        let worker_frames = frames.clone();
        let worker = Worker::start(
            "zgui-unix-socket",
            if accept_raw_images {
                MAX_RAW_IMAGE_BYTES
            } else {
                MAX_MESSAGE_BYTES
            },
            wake,
            move |publisher| {
                let result = connect_and_serve(
                    &path,
                    framing,
                    &worker_outgoing,
                    worker_frames.as_ref(),
                    accept_raw_images,
                    publisher,
                );
                if let Some(frames) = worker_frames {
                    frames.close();
                }
                {
                    let mut outgoing = worker_outgoing
                        .lock()
                        .expect("outgoing lock is not held during I/O");
                    *outgoing = Outgoing {
                        closed: true,
                        ..Outgoing::default()
                    };
                }
                Some(Event::Close(result.err()))
            },
        )?;
        if let Some(frames) = &frames {
            let _ = frames.signal.set(worker.signal_socket()?);
        }
        Ok(Self {
            worker,
            outgoing,
            framing,
            frames,
        })
    }

    /// Gets a stream opened by the peer. Closed sockets cannot supply new frames.
    pub fn frame_stream(&self, id: u64) -> Option<Arc<FrameStream>> {
        self.frames.as_ref()?.stream(id)
    }

    /// Queues one message without waiting for the socket to become writable.
    ///
    /// # Errors
    ///
    /// In addition to framing errors, returns `Closed` for a closed worker or
    /// `Busy` if the bounded queue cannot accept the message.
    pub fn send(&self, message: &str) -> Result<(), ServiceError> {
        self.framing.validate_send(message)?;
        self.enqueue(message.len(), 0, || {
            Frame::new(message.to_owned(), self.framing, TEXT_KIND)
        })
    }

    /// Queues a host-authorized descriptor transfer to the connected same-UID peer.
    ///
    /// Takes ownership even on rejection. Framing/size/admission errors are returned
    /// here; I/O and peer credential failures arrive as [`Event::Close`].
    pub fn send_handoff(
        &self,
        header_json: String,
        descriptors: Vec<(OwnedFd, HandoffDescriptorRole)>,
    ) -> Result<(), ServiceError> {
        if self.framing != Framing::Length || descriptors.is_empty() {
            return Err(ServiceError::new(
                "InvalidMessage",
                "descriptor handoff requires length framing and at least one descriptor",
            ));
        }
        let count = descriptors.len();
        if count > MAX_INFLIGHT_HANDOFF_FDS {
            return Err(too_large());
        }
        let bytes = header_json.len().saturating_add(count + 2);
        if bytes > MAX_MESSAGE_BYTES {
            return Err(too_large());
        }
        serde_json::from_str::<serde::de::IgnoredAny>(&header_json)
            .map_err(|_| ServiceError::new("InvalidMessage", "handoff header is not valid JSON"))?;
        self.enqueue(bytes, count, || Frame::handoff(header_json, descriptors))
    }

    fn enqueue(
        &self,
        bytes: usize,
        handoff_fds: usize,
        frame: impl FnOnce() -> Result<Frame, ServiceError>,
    ) -> Result<(), ServiceError> {
        let mut outgoing = self
            .outgoing
            .lock()
            .expect("outgoing lock is not held during I/O");
        if outgoing.closed || !self.worker.active() {
            return Err(ServiceError::new("Closed", "Unix socket is closed"));
        }
        if outgoing.queue.len() == MAX_SENDS
            || bytes > MAX_MESSAGE_BYTES - outgoing.bytes
            || handoff_fds > MAX_INFLIGHT_HANDOFF_FDS - outgoing.handoff_fds
        {
            return Err(ServiceError::new("Busy", "Unix socket send queue is full"));
        }
        outgoing.queue.push_back(frame()?);
        outgoing.bytes += bytes;
        outgoing.handoff_fds += handoff_fds;
        drop(outgoing);
        self.worker.signal();
        Ok(())
    }

    /// Cancels the connection and blocks until its worker has closed the endpoint.
    ///
    /// Queued sends are not flushed, and no cancellation event is delivered.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the worker panicked.
    pub fn close(self) -> io::Result<()> {
        self.worker.close()
    }

    /// Stops callback delivery without joining. Frame sockets flush held producer credits
    /// before the endpoint closes, subject to a bounded write grace after GPU use ends.
    pub fn retire(self) {
        if let Some(frames) = self.frames {
            frames.retire();
            self.worker.detach();
        }
    }

    /// Returns the next event if one is ready, without waiting.
    pub fn try_recv(&self) -> Option<Event> {
        self.worker.take()
    }

    /// Returns whether the worker is connecting or still owns the endpoint.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.worker.active()
    }
}

fn connect_and_serve(
    path: &Path,
    framing: Framing,
    outgoing: &Mutex<Outgoing>,
    frames: Option<&Arc<frame_stream::Endpoint>>,
    accept_raw_images: bool,
    publisher: &Publisher<Event>,
) -> Result<(), ServiceError> {
    if publisher.stopped() {
        return Ok(());
    }
    let inode = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    // Validate the inode's exact path, then connect without resolving it again.
    let endpoint = PathBuf::from(format!("/proc/self/fd/{}", inode.as_raw_fd()));
    if !inode.metadata()?.file_type().is_socket()
        || fs::read_link(&endpoint)?.as_os_str() != path.as_os_str()
    {
        return Err(ServiceError::new(
            "InvalidPath",
            "endpoint must be an exact canonical path to a Unix socket",
        ));
    }
    if publisher.stopped() {
        return Ok(());
    }
    let (stream, pending) = nonblocking_connect(&endpoint)?;
    drop(inode);
    if pending {
        let mut fds = [UNWATCHED, pollfd(&stream, libc::POLLOUT)];
        while !publisher.stopped() {
            publisher.poll(&mut fds, -1)?;
            if fds[1].revents != 0 {
                if let Some(error) = stream.take_error()? {
                    return Err(error.into());
                }
                break;
            }
        }
    }
    serve(
        &stream,
        framing,
        outgoing,
        frames,
        accept_raw_images,
        publisher,
    )
}

pub(super) fn nonblocking_connect(path: &Path) -> io::Result<(UnixStream, bool)> {
    // SAFETY: sockaddr_un has no fields with invalid all-zero representations.
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
    let path = path.as_os_str().as_bytes();
    if path.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket path exceeds the platform address limit",
        ));
    }
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    // SAFETY: the destination has room for these bytes and its zero terminator.
    unsafe {
        ptr::copy_nonoverlapping(
            path.as_ptr(),
            address.sun_path.as_mut_ptr().cast(),
            path.len(),
        )
    };
    let length =
        libc::socklen_t::try_from(mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1)
            .map_err(io::Error::other)?;
    // SAFETY: the socket accepts these type flags and on success returns a fresh fd.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the freshly created file descriptor is owned solely by this function.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the initialized Unix address has at least `length` readable bytes.
    let result = unsafe { libc::connect(fd.as_raw_fd(), ptr::from_ref(&address).cast(), length) };
    let pending = if result == 0 {
        false
    } else {
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) {
            return Err(error);
        }
        true
    };
    Ok((UnixStream::from(fd), pending))
}

fn serve(
    stream: &UnixStream,
    framing: Framing,
    outgoing: &Mutex<Outgoing>,
    frames: Option<&Arc<frame_stream::Endpoint>>,
    accept_raw_images: bool,
    publisher: &Publisher<Event>,
) -> Result<(), ServiceError> {
    let mut buffer = [0; 8192];
    let (mut start, mut end) = (0, 0);
    let mut decoder = Decoder::new(framing);
    let accept_descriptors = frames.is_some() || accept_raw_images;
    let mut pending_event = None;
    let mut outgoing_frame = frames
        .map(|frames| Frame::new(frames.hello(), framing, STREAM_KIND))
        .transpose()?;
    let mut flush_deadline = None;
    let mut peer_verified = false;
    while !publisher.stopped() {
        let retiring = frames.is_some_and(|frames| frames.retiring());
        if retiring {
            decoder.fds.clear();
        }
        let waiting_for_fences = frames
            .filter(|_| !retiring)
            .map(|frames| frames.prepare())
            .transpose()?
            .unwrap_or(false);
        let mut progressed = false;
        if !retiring && let Some((event, bytes)) = pending_event.take() {
            pending_event = publisher.offer(event, bytes).err();
            progressed = pending_event.is_none();
        }
        if !retiring
            && pending_event.is_none()
            && frames.is_none_or(|frames| frames.allow_receive())
        {
            if start == end {
                let limit = if accept_descriptors {
                    decoder.recv_limit().min(buffer.len())
                } else {
                    buffer.len()
                };
                match receive(stream, &mut buffer[..limit]) {
                    Ok((_, fds))
                        if !fds.is_empty() && (!accept_descriptors || decoder.is_partial()) =>
                    {
                        return Err(protocol(
                            "SCM_RIGHTS must accompany the first byte of an opted-in frame",
                        ));
                    }
                    Ok((0, _)) if decoder.is_partial() => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer closed in the middle of a frame",
                        )
                        .into());
                    }
                    Ok((0, _)) => return Ok(()),
                    Ok((size, fds)) => {
                        start = 0;
                        end = size;
                        if !fds.is_empty() {
                            decoder.fds = fds;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => progressed = true,
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        return Err(protocol("truncated Unix socket ancillary data"));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if start != end {
                let (consumed, event) =
                    decoder.read(&buffer[start..end], frames, accept_raw_images)?;
                start += consumed;
                pending_event =
                    event.and_then(|(event, bytes)| publisher.offer(event, bytes).err());
                progressed = true;
            }
        }
        if outgoing_frame.is_none()
            && let Some(frames) = frames
            && let Some(message) = frames.next_release()?
        {
            outgoing_frame = Some(Frame::new(message, framing, STREAM_KIND)?);
        }
        if !retiring && outgoing_frame.is_none() {
            let mut outgoing = outgoing
                .lock()
                .expect("outgoing lock is not held during I/O");
            if let Some(frame) = outgoing.queue.pop_front() {
                outgoing.bytes -= frame.queued_bytes();
                outgoing_frame = Some(frame);
            }
        }
        if retiring
            && outgoing_frame
                .as_ref()
                .is_some_and(|frame| !frame.descriptors.is_empty())
        {
            outgoing_frame = None;
        }
        if let Some(frame) = outgoing_frame.as_mut() {
            let fds = frame.descriptors.len();
            if fds != 0 && !peer_verified {
                // SAFETY: geteuid takes no arguments and does not access Rust memory.
                if sockopt::socket_peercred(stream)
                    .map_err(io::Error::from)?
                    .uid
                    .as_raw()
                    != unsafe { libc::geteuid() }
                {
                    return Err(ServiceError::new(
                        "PermissionDenied",
                        "descriptor handoff requires a same-UID Unix peer",
                    ));
                }
                peer_verified = true;
            }
            let written = frame.write(stream, framing);
            if fds != 0 && frame.descriptors.is_empty() {
                outgoing
                    .lock()
                    .expect("outgoing lock is not held during I/O")
                    .handoff_fds -= fds;
            }
            match written {
                Ok(true) => {
                    outgoing_frame = None;
                    progressed = true;
                }
                Ok(false) => progressed = true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => progressed = true,
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(frames) = frames
            && retiring
            && frames.claims_done()
        {
            if outgoing_frame.is_none() && frames.credits_sent() {
                return Ok(());
            }
            let now = std::time::Instant::now();
            let deadline =
                flush_deadline.get_or_insert_with(|| now + std::time::Duration::from_millis(250));
            if now >= *deadline {
                return Ok(());
            }
        }
        if !progressed {
            let mut interest = 0;
            if !retiring
                && pending_event.is_none()
                && frames.is_none_or(|frames| frames.allow_receive())
            {
                interest |= libc::POLLIN;
            }
            if outgoing_frame.is_some() {
                interest |= libc::POLLOUT;
            }
            let data = if interest == 0 {
                UNWATCHED
            } else {
                pollfd(stream, interest)
            };
            publisher.poll(
                &mut [UNWATCHED, data],
                if flush_deadline.is_some() {
                    250
                } else if waiting_for_fences {
                    5
                } else {
                    -1
                },
            )?;
        }
    }
    Ok(())
}

fn receive(stream: &UnixStream, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut control =
        [mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(frame_stream::MAX_PLANES))];
    let mut control = RecvAncillaryBuffer::new(&mut control);
    let msg = recvmsg(
        stream,
        &mut [IoSliceMut::new(buffer)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    // Rustix owns the ancillary buffer: even on truncation, its drain/drop closes every
    // installed descriptor. Linux closes rights that did not fit in the control buffer.
    if msg.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut rights = Vec::new();
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            rights.extend(fds);
        }
    }
    Ok((msg.bytes, rights))
}

struct Frame {
    message: String,
    header: [u8; 7 + MAX_INFLIGHT_HANDOFF_FDS],
    header_len: usize,
    descriptors: Vec<(OwnedFd, HandoffDescriptorRole)>,
    offset: usize,
}

impl Frame {
    fn new(message: String, framing: Framing, kind: u8) -> Result<Self, ServiceError> {
        let mut header = [0; 7 + MAX_INFLIGHT_HANDOFF_FDS];
        if framing == Framing::Length {
            let length = u32::try_from(message.len() + 1).map_err(|_| too_large())?;
            header[..4].copy_from_slice(&length.to_be_bytes());
            header[4] = kind;
        }
        Ok(Self {
            message,
            header,
            header_len: if framing == Framing::Length { 5 } else { 0 },
            descriptors: Vec::new(),
            offset: 0,
        })
    }

    fn handoff(
        message: String,
        descriptors: Vec<(OwnedFd, HandoffDescriptorRole)>,
    ) -> Result<Self, ServiceError> {
        let mut frame = Self::new(message, Framing::Length, HANDOFF_KIND)?;
        let count = descriptors.len();
        frame.header_len = 7 + count;
        let length = u32::try_from(frame.message.len() + 3 + count).map_err(|_| too_large())?;
        frame.header[..4].copy_from_slice(&length.to_be_bytes());
        frame.header[5] = HANDOFF_VERSION;
        frame.header[6] = count as u8;
        for (byte, (_, role)) in frame.header[7..frame.header_len]
            .iter_mut()
            .zip(&descriptors)
        {
            *byte = *role as u8;
        }
        frame.descriptors = descriptors;
        Ok(frame)
    }

    fn queued_bytes(&self) -> usize {
        self.message.len() + self.header_len.saturating_sub(5)
    }

    fn write(&mut self, mut stream: &UnixStream, framing: Framing) -> io::Result<bool> {
        let (first, second): (&[u8], &[u8]) = match framing {
            Framing::Line => (self.message.as_bytes(), b"\n"),
            Framing::Length => (&self.header[..self.header_len], self.message.as_bytes()),
        };
        let written = if self.offset == 0 && !self.descriptors.is_empty() {
            let mut rights = [stream.as_fd(); MAX_INFLIGHT_HANDOFF_FDS];
            for (slot, (fd, _)) in rights.iter_mut().zip(&self.descriptors) {
                *slot = fd.as_fd();
            }
            let mut storage = [mem::MaybeUninit::uninit();
                rustix::cmsg_space!(ScmRights(MAX_INFLIGHT_HANDOFF_FDS))];
            let mut control = SendAncillaryBuffer::new(&mut storage);
            if !control.push(SendAncillaryMessage::ScmRights(
                &rights[..self.descriptors.len()],
            )) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let sent = sendmsg(
                stream,
                &[IoSlice::new(first), IoSlice::new(second)],
                &mut control,
                SendFlags::NOSIGNAL,
            )?;
            if sent != 0 {
                self.descriptors.clear();
            }
            sent
        } else if self.offset < first.len() {
            stream.write_vectored(&[IoSlice::new(&first[self.offset..]), IoSlice::new(second)])?
        } else {
            stream.write(&second[self.offset - first.len()..])?
        };
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write Unix socket frame",
            ));
        }
        self.offset += written;
        Ok(self.offset == first.len() + second.len())
    }
}

type Decoded = (usize, Option<(Event, usize)>);

struct Decoder {
    frame: Vec<u8>,
    length: Option<LengthHeader>,
    fds: Vec<OwnedFd>,
}

#[derive(Default)]
struct LengthHeader {
    prefix: [u8; 4],
    filled: usize,
    size: usize,
    kind: Option<FrameKind>,
}

#[derive(Clone, Copy)]
enum FrameKind {
    Text,
    Image,
    Stream,
    RawImage,
}

impl Decoder {
    fn new(framing: Framing) -> Self {
        Self {
            frame: Vec::new(),
            length: (framing == Framing::Length).then(LengthHeader::default),
            fds: Vec::new(),
        }
    }

    fn is_partial(&self) -> bool {
        !self.frame.is_empty()
            || self
                .length
                .as_ref()
                .is_some_and(|header| header.filled != 0)
    }

    // A stream recvmsg reports an ancillary barrier but not the byte offset. Reading the
    // first byte separately, and never reading across the boundary, makes the pairing exact.
    fn recv_limit(&self) -> usize {
        let header = self
            .length
            .as_ref()
            .expect("descriptor reception uses length framing");
        match (header.filled, header.kind) {
            (0, _) => 1,
            (1..4, _) => 4 - header.filled,
            (_, None) => 1,
            (_, Some(_)) => header.size - self.frame.len(),
        }
    }

    fn read(
        &mut self,
        input: &[u8],
        endpoint: Option<&Arc<frame_stream::Endpoint>>,
        accept_raw_images: bool,
    ) -> Result<Decoded, ServiceError> {
        if let Some(header) = &mut self.length {
            let mut consumed = 0;
            if header.filled < header.prefix.len() {
                consumed = input.len().min(header.prefix.len() - header.filled);
                header.prefix[header.filled..header.filled + consumed]
                    .copy_from_slice(&input[..consumed]);
                header.filled += consumed;
                if header.filled != header.prefix.len() {
                    return Ok((consumed, None));
                }
                let wire_size =
                    usize::try_from(u32::from_be_bytes(header.prefix)).map_err(|_| too_large())?;
                header.size = wire_size.checked_sub(1).ok_or_else(|| {
                    ServiceError::new("InvalidMessage", "Unix socket frame has no kind byte")
                })?;
                if header.size > MAX_MESSAGE_BYTES {
                    return Err(too_large());
                }
            }
            let kind = match header.kind {
                Some(kind) => kind,
                None => {
                    let Some(byte) = input.get(consumed) else {
                        return Ok((consumed, None));
                    };
                    consumed += 1;
                    let kind = match *byte {
                        TEXT_KIND => FrameKind::Text,
                        IMAGE_KIND => FrameKind::Image,
                        STREAM_KIND if endpoint.is_some() => FrameKind::Stream,
                        STREAM_KIND => {
                            return Err(protocol("frame streams were not enabled on this socket"));
                        }
                        RAW_IMAGE_KIND if accept_raw_images => FrameKind::RawImage,
                        RAW_IMAGE_KIND => {
                            return Err(protocol("raw images were not enabled on this socket"));
                        }
                        _ => {
                            return Err(ServiceError::new(
                                "InvalidMessage",
                                "Unix socket frame has an unknown kind byte",
                            ));
                        }
                    };
                    match kind {
                        FrameKind::Stream => {
                            if self.fds.is_empty() || header.size > frame_stream::MAX_HEADER {
                                return Err(protocol(
                                    "frame submit requires descriptors and bounded header data",
                                ));
                            }
                        }
                        FrameKind::RawImage => {
                            if self.fds.len() != 1 || header.size > MAX_RAW_IMAGE_HEADER {
                                return Err(protocol(
                                    "raw image requires one descriptor and at most 4096 header bytes",
                                ));
                            }
                        }
                        FrameKind::Text | FrameKind::Image if !self.fds.is_empty() => {
                            return Err(protocol("SCM_RIGHTS sent with a non-descriptor message"));
                        }
                        FrameKind::Text | FrameKind::Image => {}
                    }
                    header.kind = Some(kind);
                    kind
                }
            };
            let data = (input.len() - consumed).min(header.size - self.frame.len());
            self.frame
                .extend_from_slice(&input[consumed..consumed + data]);
            consumed += data;
            if self.frame.len() != header.size {
                return Ok((consumed, None));
            }
            let size = header.size;
            header.filled = 0;
            header.kind = None;
            let payload = mem::take(&mut self.frame);
            let event = match kind {
                FrameKind::Text => Event::Message(String::from_utf8(payload).map_err(|_| {
                    ServiceError::new("InvalidUtf8", "Unix socket text frame is not valid UTF-8")
                })?),
                FrameKind::Image => Event::Image(Arc::from(payload)),
                FrameKind::RawImage => {
                    let fd = self.fds.pop().expect("raw image requires one descriptor");
                    let image = read_raw_image(&payload, fd)?;
                    let bytes = image.pixels.len();
                    return Ok((consumed, Some((Event::RawImage(image), bytes))));
                }
                FrameKind::Stream => {
                    let endpoint = endpoint.expect("stream kind requires an opted-in connection");
                    let frame =
                        frame_stream::Inbound::new(&payload, mem::take(&mut self.fds), endpoint)?;
                    return Ok((
                        consumed,
                        endpoint.offer(frame)?.map(|id| (Event::FrameStream(id), 0)),
                    ));
                }
            };
            Ok((consumed, Some((event, size))))
        } else {
            let newline = input.iter().position(|byte| *byte == b'\n');
            let bytes = newline.unwrap_or(input.len());
            if bytes > MAX_MESSAGE_BYTES - self.frame.len() {
                return Err(too_large());
            }
            self.frame.extend_from_slice(&input[..bytes]);
            if newline.is_none() {
                return Ok((bytes, None));
            }
            let payload = mem::take(&mut self.frame);
            let size = payload.len();
            let message = String::from_utf8(payload).map_err(|_| {
                ServiceError::new("InvalidUtf8", "Unix socket line is not valid UTF-8")
            })?;
            Ok((bytes + 1, Some((Event::Message(message), size))))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawImageHeader {
    version: u32,
    ticket: String,
    raster_key: String,
    width: u32,
    height: u32,
    stride: u32,
    format: String,
    byte_length: u64,
}

fn read_raw_image(payload: &[u8], fd: OwnedFd) -> Result<RawSocketImage, ServiceError> {
    let header: RawImageHeader =
        serde_json::from_slice(payload).map_err(|_| protocol("invalid raw image header"))?;
    if header.version != 1 || header.ticket.is_empty() || header.format != "rgba8_srgb_premul" {
        return Err(protocol("invalid raw image version, ticket or format"));
    }
    if !(1..=8192).contains(&header.width)
        || !(1..=8192).contains(&header.height)
        || header.width.checked_mul(4) != Some(header.stride)
        || u64::from(header.stride).checked_mul(u64::from(header.height))
            != Some(header.byte_length)
    {
        return Err(protocol(
            "invalid raw image dimensions, stride or byte length",
        ));
    }
    if header.byte_length > MAX_RAW_IMAGE_BYTES as u64 {
        return Err(too_large());
    }
    // SAFETY: fd is owned and F_GET_SEALS takes no third argument.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 || seals & RAW_IMAGE_SEALS != RAW_IMAGE_SEALS {
        return Err(protocol("raw image requires an immutable sealed memfd"));
    }
    let file = fs::File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() < header.byte_length {
        return Err(protocol("raw image exceeds its regular file size"));
    }

    // Read into the shared allocation itself rather than copying a Vec into an Arc.
    let mut pixels = Arc::<[u8]>::new_uninit_slice(header.byte_length as usize);
    let buffer = Arc::get_mut(&mut pixels).expect("image allocation has a single owner");
    let mut offset = 0;
    while offset < buffer.len() {
        let remaining = &mut buffer[offset..];
        // SAFETY: pread initializes at most remaining.len() bytes of the writable slice.
        let read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                remaining.as_mut_ptr().cast(),
                remaining.len(),
                offset as libc::off_t,
            )
        };
        if read == 0 {
            return Err(protocol("raw image descriptor ended before byteLength"));
        }
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        offset += read as usize;
    }
    drop(file);
    // SAFETY: pread initialized the entire slice, starting at offset zero.
    let pixels = unsafe { pixels.assume_init() };
    Ok(RawSocketImage {
        ticket: header.ticket,
        raster_key: header.raster_key,
        width: header.width,
        height: header.height,
        premultiplied: true,
        pixels,
    })
}

fn too_large() -> ServiceError {
    ServiceError::new("TooLarge", "Unix socket message exceeds the byte limit")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{
        MAX_EVENTS,
        tests::{DEADLINE, TempDir, observe, waiter},
    };
    use std::{
        io::Read,
        os::unix::{
            fs::{FileExt, symlink},
            net::UnixListener,
        },
        thread,
        time::{Duration, Instant},
    };

    fn accept(listener: &UnixListener) -> UnixStream {
        listener
            .set_nonblocking(true)
            .expect("set a deadline-compatible test listener");
        let deadline = Instant::now() + DEADLINE;
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "worker must connect to the test listener"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("test listener failed to accept: {error}"),
            }
        }
    }

    #[test]
    fn handoff_delivers_roles_and_rights_once_between_text_frames() {
        use HandoffDescriptorRole::{ArchiveDestinationDir, RegularInput};
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (wake, _inbox) = waiter();
        let client = Socket::connect(path, Framing::Length, wake).unwrap();
        let peer = accept(&listener);
        peer.set_read_timeout(Some(DEADLINE)).unwrap();
        let input = dir.join("input");
        fs::write(&input, b"contents").unwrap();
        let root = fs::File::open(input.parent().unwrap()).unwrap();
        let json = format!("{{\"payload\":\"{}\"}}", "x".repeat(2 * 1024 * 1024));
        client.send("before").unwrap();
        client
            .send_handoff(
                json.clone(),
                vec![
                    (fs::File::open(&input).unwrap().into(), RegularInput),
                    (root.into(), ArchiveDestinationDir),
                ],
            )
            .unwrap();
        client.send("after").unwrap();

        let mut before = [0; 11];
        (&peer).read_exact(&mut before).unwrap();
        assert_eq!(&before, b"\0\0\0\x07\0before");
        let mut header = [0; 9];
        let (bytes, rights) = receive(&peer, &mut header[..1]).unwrap();
        assert_eq!(bytes, 1);
        let [file, directory]: [OwnedFd; 2] =
            rights.try_into().expect("two rights on the first byte");
        let mut contents = String::new();
        fs::File::from(file).read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "contents");
        assert!(fs::File::from(directory).metadata().unwrap().is_dir());
        let mut filled = 1;
        while filled < header.len() {
            let (n, rights) = receive(&peer, &mut header[filled..]).unwrap();
            assert!(
                n > 0 && rights.is_empty(),
                "roles are not new ancillary sends"
            );
            filled += n;
        }
        assert_eq!(
            u32::from_be_bytes(header[..4].try_into().unwrap()) as usize,
            json.len() + 5
        );
        assert_eq!(&header[4..], &[0x03, 1, 2, 1, 2]);
        let mut offset = 0;
        let mut chunk = [0; 4096];
        while offset < json.len() {
            let count = (json.len() - offset).min(chunk.len());
            let (n, rights) = receive(&peer, &mut chunk[..count]).unwrap();
            assert!(
                n > 0 && rights.is_empty(),
                "continued writes never resend rights"
            );
            assert_eq!(&chunk[..n], &json.as_bytes()[offset..offset + n]);
            offset += n;
        }
        let mut after = [0; 10];
        (&peer).read_exact(&mut after).unwrap();
        assert_eq!(&after, b"\0\0\0\x06\0after");
    }

    #[test]
    fn handoff_retains_rights_on_would_block_and_sends_only_one_control_message_after_retry() {
        let (writer, reader) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        sockopt::set_socket_send_buffer_size(&writer, 4096).unwrap();
        let mut padding = 0;
        while let Ok(n) = (&writer).write(&[0; 4096]) {
            assert!(n > 0);
            padding += n;
        }
        let fd = fs::File::open("/dev/null").unwrap();
        let mut frame = Frame::handoff(
            format!("\"{}\"", "x".repeat(128 * 1024)),
            vec![(fd.into(), HandoffDescriptorRole::RegularInput)],
        )
        .unwrap();
        assert_eq!(
            frame.write(&writer, Framing::Length).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut bytes = vec![0; padding];
        (&reader).read_exact(&mut bytes).unwrap();
        assert!(
            !frame.write(&writer, Framing::Length).unwrap(),
            "the first successful send must be short"
        );
        let (n, rights) = receive(&reader, &mut bytes).unwrap();
        assert!(n > 0);
        assert_eq!(rights.len(), 1, "the retried write retained the descriptor");
        assert!(!frame.write(&writer, Framing::Length).unwrap());
        let (n, rights) = receive(&reader, &mut bytes).unwrap();
        assert!(
            n > 0 && rights.is_empty(),
            "positive short send transferred the descriptor exactly once"
        );
    }

    #[test]
    fn handoff_queue_releases_every_descriptor_on_disconnect_and_rejects_line_framing() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (wake, inbox) = waiter();
        let line = Socket::connect(path.clone(), Framing::Line, wake.clone()).unwrap();
        let (fd, mut check) = UnixStream::pair().unwrap();
        check.set_read_timeout(Some(DEADLINE)).unwrap();
        assert_eq!(
            line.send_handoff(
                "{}".into(),
                vec![(fd.into(), HandoffDescriptorRole::RegularInput)]
            )
            .unwrap_err()
            .code,
            "InvalidMessage"
        );
        assert_eq!(
            check.read(&mut [0]).unwrap(),
            0,
            "rejection released the handoff descriptor"
        );
        drop(accept(&listener));
        line.close().unwrap();

        let socket = Socket::connect(path, Framing::Length, wake).unwrap();
        let peer = accept(&listener);
        peer.set_read_timeout(Some(DEADLINE)).unwrap();
        socket.send(&"x".repeat(MAX_MESSAGE_BYTES)).unwrap();
        (&peer).read_exact(&mut [0; 5]).unwrap();
        let (fd, mut check) = UnixStream::pair().unwrap();
        check.set_read_timeout(Some(DEADLINE)).unwrap();
        let descriptors = (0..MAX_INFLIGHT_HANDOFF_FDS)
            .map(|_| {
                (
                    fd.try_clone().unwrap().into(),
                    HandoffDescriptorRole::RegularInput,
                )
            })
            .collect();
        socket.send_handoff("{}".into(), descriptors).unwrap();
        assert_eq!(
            socket
                .send_handoff(
                    "{}".into(),
                    vec![(fd.into(), HandoffDescriptorRole::RegularInput)]
                )
                .unwrap_err()
                .code,
            "Busy"
        );
        drop(peer);
        assert!(matches!(
            observe(&inbox, || socket.try_recv()),
            Event::Close(_)
        ));
        assert_eq!(
            check.read(&mut [0]).unwrap(),
            0,
            "worker closed all queued duplicates"
        );
    }

    #[test]
    fn line_socket_exchanges_text_and_delivers_eof_after_the_messages() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).expect("bind a local socket for the line peer");
        let (wake, inbox) = waiter();
        let socket = Socket::connect(path, Framing::Line, wake).expect("start line client");
        assert_eq!(
            socket
                .send("one\ntwo")
                .expect_err("LF would inject a second frame")
                .code,
            "InvalidMessage",
            "line send must reject embedded LF"
        );
        socket
            .send("hé")
            .expect("queue non-ASCII line before connection completes");
        let mut peer = accept(&listener);
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound the peer read");
        let mut wire = [0; 4];
        peer.read_exact(&mut wire)
            .expect("read one line from client");
        assert_eq!(
            &wire, b"h\xc3\xa9\n",
            "line framing uses UTF-8 with exactly one LF"
        );
        peer.write_all(b"first\n\nlast\n")
            .expect("send three framed lines");
        drop(peer);
        for expected in ["first", "", "last"] {
            assert_eq!(
                observe(&inbox, || socket.try_recv()),
                Event::Message(expected.into()),
                "line events preserve wire order and empty frames"
            );
        }
        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Close(None),
            "clean EOF delivers exactly one successful close after text"
        );
        assert!(
            !socket.is_active(),
            "close must only publish after the endpoint has closed"
        );
    }

    #[test]
    fn length_socket_exchanges_tagged_frames_and_rejects_an_oversized_header() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).expect("bind a local socket for the length peer");
        let (wake, inbox) = waiter();
        let socket = Socket::connect(path, Framing::Length, wake).expect("start length client");
        socket
            .send("é\nlast")
            .expect("length-framed messages can contain LF");
        let mut peer = accept(&listener);
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound the peer read");
        let mut wire = [0; 12];
        peer.read_exact(&mut wire)
            .expect("read one length-prefixed UTF-8 message");
        assert_eq!(
            &wire, b"\0\0\0\x08\0\xc3\xa9\nlast",
            "length framing counts the kind byte and uses a big-endian prefix"
        );
        peer.write_all(b"\0\0")
            .expect("send the first part of the length header");
        peer.write_all(b"\0\x04")
            .expect("send the rest of the length header");
        peer.write_all(b"\0\xc3")
            .expect("send the text kind and first UTF-8 byte");
        peer.write_all(b"\xa9!\0\0\0\x01\0")
            .expect("finish the UTF-8 text and send an empty text frame");
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
        let image_size = u32::try_from(svg.len() + 1).expect("SVG fits the wire header");
        peer.write_all(&image_size.to_be_bytes())
            .expect("send the SVG frame size");
        peer.write_all(b"\x01").expect("send the image kind");
        peer.write_all(svg).expect("send UTF-8 SVG bytes");
        let oversize =
            u32::try_from(MAX_MESSAGE_BYTES + 2).expect("socket limit fits the wire header");
        peer.write_all(&oversize.to_be_bytes())
            .expect("send only an oversized length header");
        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Message("é!".into()),
            "UTF-8 length frames remain textual"
        );
        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Message(String::new()),
            "the kind alone can frame empty text"
        );
        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Image(Arc::from(svg.as_slice())),
            "the image kind routes SVG bytes even when they are valid UTF-8"
        );
        let Event::Close(Some(error)) = observe(&inbox, || socket.try_recv()) else {
            panic!("expected an ordered error close for an oversized length header");
        };
        assert_eq!(
            error.code, "TooLarge",
            "an excessive length must be rejected before its body arrives"
        );
    }

    #[test]
    fn length_socket_closes_on_invalid_kind_or_text_without_delivering_an_image() {
        for (wire, code, eof) in [
            (&b"\0\0\0\0"[..], "InvalidMessage", false),
            (&b"\0\0\0\x04\x03"[..], "InvalidMessage", false),
            (&b"\0\0\0\x04\x02"[..], "E_PROTOCOL", false),
            (&b"\0\0\0\x03\0\xffx"[..], "InvalidUtf8", false),
            (&b"\0\0\0\x01"[..], "Io", true),
        ] {
            let dir = TempDir::new();
            let path = dir.join("peer.sock");
            let listener = UnixListener::bind(&path).expect("bind an invalid-frame test peer");
            let (wake, inbox) = waiter();
            let socket = Socket::connect(path, Framing::Length, wake).expect("start length client");
            let mut peer = accept(&listener);
            peer.write_all(wire).expect("send invalid frame");
            if eof {
                peer.shutdown(std::net::Shutdown::Write)
                    .expect("end the stream before sending the kind");
            }
            let Event::Close(Some(error)) = observe(&inbox, || socket.try_recv()) else {
                panic!("bad frame {wire:?} must close without delivering a message or image");
            };
            assert_eq!(error.code, code, "bad frame {wire:?} reports its error");
        }
    }

    #[test]
    fn length_socket_budget_excludes_header_and_kind() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).expect("bind the byte-limit test peer");
        let (wake, inbox) = waiter();
        let socket = Socket::connect(path, Framing::Length, wake).expect("start length client");
        let mut peer = accept(&listener);
        peer.set_write_timeout(Some(DEADLINE))
            .expect("bound the peer write");
        peer.set_read_timeout(Some(DEADLINE))
            .expect("bound the peer read");
        let mut payload = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert_eq!(
            socket
                .send(&payload)
                .expect_err("reject text over 8 MiB before queuing")
                .code,
            "TooLarge"
        );
        payload.pop().expect("remove the byte over budget");
        socket.send(&payload).expect("queue exactly 8 MiB of text");
        let mut header = [0; 5];
        peer.read_exact(&mut header)
            .expect("read the largest outgoing frame header");
        assert_eq!(header, [0, 0x80, 0, 1, 0], "header counts data and kind");
        let mut chunk = [0; 8192];
        for expected in payload.as_bytes().chunks(chunk.len()) {
            let actual = &mut chunk[..expected.len()];
            peer.read_exact(actual).expect("read outgoing data chunk");
            assert!(&*actual == expected, "preserve data across partial writes");
        }

        let size = u32::try_from(MAX_MESSAGE_BYTES + 1).expect("socket limit fits the wire header");
        peer.write_all(&size.to_be_bytes())
            .expect("send the largest permitted frame size");
        peer.write_all(b"\0").expect("send the text kind");
        peer.write_all(payload.as_bytes())
            .expect("send exactly 8 MiB of text across multiple reads");
        let Event::Message(message) = observe(&inbox, || socket.try_recv()) else {
            panic!("8 MiB of length-framed text must be delivered");
        };
        assert!(message == payload, "preserve data across partial reads");
    }

    fn raw_memfd(size: u64, sealed: bool) -> fs::File {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};

        let file =
            fs::File::from(memfd_create("zgui-raw-image-test", MemfdFlags::ALLOW_SEALING).unwrap());
        file.set_len(size).unwrap();
        (&file).write_all(&[0x40, 0x20, 0x10, 0x80]).unwrap();
        file.write_at(&[0x10, 0x20, 0x30, 0xff], size - 4).unwrap();
        if sealed {
            fcntl_add_seals(
                &file,
                SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
            )
            .unwrap();
        }
        file
    }

    fn raw_header(width: u32, height: u32, stride: u32) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": 1, "ticket": "t-1", "rasterKey": "stage/frame",
            "width": width, "height": height, "stride": stride,
            "format": "rgba8_srgb_premul", "byteLength": u64::from(stride) * u64::from(height)
        }))
        .unwrap()
    }

    fn send_with_rights(mut peer: &UnixStream, kind: u8, body: &[u8], file: &fs::File, at: usize) {
        let mut wire = ((body.len() as u32) + 1).to_be_bytes().to_vec();
        wire.push(kind);
        wire.extend_from_slice(body);
        peer.write_all(&wire[..at]).unwrap();
        let mut space = [mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        let rights = [file.as_fd()];
        assert!(control.push(SendAncillaryMessage::ScmRights(&rights)));
        assert_eq!(
            sendmsg(
                peer,
                &[IoSlice::new(&wire[at..at + 1])],
                &mut control,
                SendFlags::NOSIGNAL
            )
            .unwrap(),
            1
        );
        // A rejected frame can close the socket before this write.
        if let Err(error) = peer.write_all(&wire[at + 1..]) {
            assert!(matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ));
        }
    }

    #[test]
    fn raw_image_accepts_large_sealed_pixels_at_offset_zero_between_text_frames() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (wake, inbox) = waiter();
        let socket = Socket::connect_raw_images(path, wake).unwrap();
        let mut peer = accept(&listener);
        let len = 2560 * 1440 * 4;
        let file = raw_memfd(len as u64, true);
        peer.write_all(b"\0\0\0\x07\0before").unwrap();
        send_with_rights(&peer, 4, &raw_header(2560, 1440, 10240), &file, 0);
        drop(file);
        peer.write_all(b"\0\0\0\x06\0after").unwrap();

        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Message("before".into())
        );
        let Event::RawImage(image) = observe(&inbox, || socket.try_recv()) else {
            panic!("expected the sealed raster between the text messages");
        };
        assert_eq!((&*image.ticket, &*image.raster_key), ("t-1", "stage/frame"));
        assert_eq!((image.width, image.height), (2560, 1440));
        assert!(image.premultiplied);
        assert_eq!(image.pixels.len(), len);
        assert_eq!(image.pixels[..4], [0x40, 0x20, 0x10, 0x80]);
        assert_eq!(image.pixels[len - 4..], [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(
            observe(&inbox, || socket.try_recv()),
            Event::Message("after".into())
        );
    }

    #[test]
    fn raw_image_rejects_unsealed_bad_layout_late_or_unsolicited_rights() {
        let valid = raw_header(2, 2, 8);
        for (opt_in, sealed, kind, header, at, code) in [
            (false, true, 4, valid.clone(), 0, "E_PROTOCOL"),
            (true, false, 4, valid.clone(), 0, "E_PROTOCOL"),
            (true, true, 4, raw_header(2, 2, 4), 0, "E_PROTOCOL"),
            (true, true, 4, raw_header(0, 2, 0), 0, "E_PROTOCOL"),
            (true, true, 4, raw_header(8193, 2, 32772), 0, "E_PROTOCOL"),
            (true, true, 4, raw_header(8192, 8192, 32768), 0, "TooLarge"),
            (true, true, 4, raw_header(3, 2, 12), 0, "E_PROTOCOL"),
            (true, true, 4, vec![b' '; 4097], 0, "E_PROTOCOL"),
            (true, true, 4, valid.clone(), 1, "E_PROTOCOL"),
            (true, true, 0, b"text".to_vec(), 0, "E_PROTOCOL"),
            (true, true, 1, b"image".to_vec(), 0, "E_PROTOCOL"),
        ] {
            let dir = TempDir::new();
            let path = dir.join("peer.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let (wake, inbox) = waiter();
            let socket = if opt_in {
                Socket::connect_raw_images(path, wake)
            } else {
                Socket::connect(path, Framing::Length, wake)
            }
            .unwrap();
            let peer = accept(&listener);
            send_with_rights(&peer, kind, &header, &raw_memfd(16, sealed), at);
            let Event::Close(Some(error)) = observe(&inbox, || socket.try_recv()) else {
                panic!("invalid raw frame must close without a delivery");
            };
            assert_eq!(error.code, code);
        }
    }

    #[test]
    fn exact_socket_path_rejects_symlinks_and_non_socket_files() {
        let dir = TempDir::new();
        let target = dir.join("peer.sock");
        let _listener = UnixListener::bind(&target).expect("bind target of the forbidden alias");
        let alias = dir.join("alias.sock");
        symlink(&target, &alias).expect("create a symlink to the socket");
        let parent_alias = dir.join("parent");
        symlink(
            target.parent().expect("test socket has a parent"),
            &parent_alias,
        )
        .expect("create alias for the socket's parent");
        let file = dir.join("plain-file");
        fs::write(&file, b"not a socket").expect("create a non-socket endpoint");
        for path in [alias, parent_alias.join("peer.sock"), file] {
            let (wake, inbox) = waiter();
            let socket = Socket::connect(path, Framing::Line, wake)
                .expect("dispatch endpoint validation to worker");
            let Event::Close(Some(error)) = observe(&inbox, || socket.try_recv()) else {
                panic!("expected the worker to close a forbidden endpoint");
            };
            assert_eq!(
                error.code, "InvalidPath",
                "only an exact canonical Unix socket can be opened"
            );
        }
    }

    #[test]
    fn explicitly_closing_a_backpressured_socket_waits_for_its_fd() {
        let dir = TempDir::new();
        let path = dir.join("peer.sock");
        let listener = UnixListener::bind(&path).expect("bind peer for the backpressure test");
        let (wake, inbox) = waiter();
        let socket =
            Socket::connect(path, Framing::Line, wake).expect("start backpressured client");
        let mut peer = accept(&listener);
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound peer closure detection");
        peer.write_all(&b"\n".repeat(MAX_EVENTS + 2))
            .expect("put more frames on the wire than the event queue can retain");
        for _ in 0..MAX_EVENTS {
            inbox
                .recv_timeout(DEADLINE)
                .expect("fill the event queue without consuming any events");
        }
        socket.close().expect("join the backpressured worker");
        let result = peer.read(&mut [0; 1]);
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset),
            "close waits for the actual endpoint even when nobody drains events"
        );
    }
}
