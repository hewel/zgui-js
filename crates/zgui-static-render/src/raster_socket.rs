use std::{
    fmt,
    fs::{self, File, Permissions},
    io::{self, IoSlice, Read, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::AsFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create},
    io::Errno,
    net::{
        AddressFamily, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix,
        SocketFlags, SocketType, bind, connect, listen, sendmsg, socket_with,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    RasterImage, RasterPixels,
    wire::{Fault, MAX_RASTER_BYTES, MAX_RAW_DIMENSION, Result},
};

const MAX_HEADER: usize = 4096;
const TEXT_KIND: u8 = 0x00;
const RAW_IMAGE_KIND: u8 = 0x04;
const AUTH_WINDOW: Duration = Duration::from_secs(1);
const AUTH_OVERHEAD: usize = br#"{"op":"auth","version":1,"token":""}"#.len();
type Peer = Mutex<Option<Arc<UnixStream>>>;

/// Authenticated Unix domain socket listener that streams sealed-`memfd` RGBA8 frames to a host.
pub struct RasterSocket {
    peer: Arc<Peer>,
    stop: UnixStream,
    acceptor: Option<JoinHandle<()>>,
    path: BoundPath,
}

impl fmt::Debug for RasterSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RasterSocket")
            .field("path", &self.path.path)
            .finish_non_exhaustive()
    }
}

impl RasterSocket {
    /// Removes a stale socket at `path`, binds with mode `0600`, and starts accepting peers.
    ///
    /// When `token` is `Some`, each connecting peer must authenticate with a matching hex token
    /// within one second; otherwise filesystem permissions govern admission.
    ///
    /// # Errors
    /// Returns an I/O error if `token` is invalid, `path` is active or not a socket, or binding fails.
    pub fn bind(path: &Path, token: Option<String>) -> io::Result<Self> {
        if token.as_ref().is_some_and(|token| {
            token.is_empty()
                || token.len() > MAX_HEADER - AUTH_OVERHEAD
                || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--raster-token must be nonempty hexadecimal and fit the auth frame",
            ));
        }
        let addr = SocketAddrUnix::new(path)?;
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "raster path is not a socket",
                    ));
                }
                let probe = socket_with(
                    AddressFamily::UNIX,
                    SocketType::STREAM,
                    SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
                    None,
                )?;
                if connect(&probe, &addr) != Err(Errno::CONNREFUSED) {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "raster socket is not stale",
                    ));
                }
                fs::remove_file(path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        bind(&fd, &addr)?;
        let meta = fs::symlink_metadata(path)?;
        let path = BoundPath {
            path: path.into(),
            identity: (meta.dev(), meta.ino()),
        };
        // The socket cannot be connected to before listen, so no peer can bypass this mode.
        fs::set_permissions(&path.path, Permissions::from_mode(0o600))?;
        listen(&fd, 16)?;
        let listener = UnixListener::from(fd);
        let (stop, stopped) = UnixStream::pair()?;
        let peer = Arc::new(Peer::default());
        let active = Arc::clone(&peer);
        let acceptor = thread::Builder::new()
            .name("zgui-raster-socket".into())
            .spawn(move || accept_peers(listener, &stopped, &active, token.as_deref()))?;
        Ok(Self {
            peer,
            stop,
            acceptor: Some(acceptor),
            path,
        })
    }

    /// Returns `Ok(())` when an authenticated peer is currently connected, or `ERR_RESOURCE_DENIED`.
    ///
    /// # Errors
    /// Returns a resource-denied fault when no authenticated client is connected.
    pub fn require_peer(&self) -> Result<()> {
        if self.peer.lock().expect("raster peer lock").is_none() {
            return Err(no_peer());
        }
        Ok(())
    }

    /// Streams one premultiplied RGBA8 [`RasterImage`] to the active peer over a sealed `memfd`.
    ///
    /// # Errors
    /// Returns a fault if `image` does not hold valid premultiplied RGBA pixels, metadata exceeds
    /// limits, or no authenticated peer is connected.
    pub fn send_image(&self, image: &RasterImage, ticket: &str, raster_key: &str) -> Result<()> {
        let RasterPixels::PremultipliedRgba(pixels) = &image.pixels else {
            return Err(Fault::invalid("raster socket delivery requires raw RGBA"));
        };
        let frame = image_frame(ticket, raster_key, image.pixel_width, image.pixel_height)?;
        if pixels.len() != image.pixel_width as usize * image.pixel_height as usize * 4 {
            return Err(Fault::invalid("invalid raw RGBA length"));
        }
        self.send(&frame, pixels)
    }

    pub(crate) fn send(&self, frame: &[u8], pixels: &[u8]) -> Result<()> {
        self.require_peer()?;
        let file = sealed_pixels(pixels)
            .map_err(|error| Fault::denied(format!("cannot seal raster pixels: {error}")))?;
        let mut peer = self.peer.lock().expect("raster peer lock");
        let stream = peer.as_deref().ok_or_else(no_peer)?;
        if send_frame(stream, frame, &file).is_err() {
            // A partial frame cannot be retried on this byte stream.
            let _ = stream.shutdown(Shutdown::Both);
            peer.take();
            return Err(no_peer());
        }
        Ok(())
    }
}

impl Drop for RasterSocket {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

struct BoundPath {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for BoundPath {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn accept_peers(listener: UnixListener, stop: &UnixStream, active: &Peer, token: Option<&str>) {
    loop {
        let peer = active.lock().expect("raster peer lock").clone();
        let mut fds = [
            PollFd::new(stop, PollFlags::IN),
            PollFd::new(&listener, PollFlags::IN),
            // Watch for full hangup only; a peer can half-close its write direction.
            PollFd::new(peer.as_deref().unwrap_or(stop), PollFlags::empty()),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => break,
        }
        if !fds[0].revents().is_empty() {
            break;
        }
        if !fds[2].revents().is_empty()
            && let Some(peer) = &peer
        {
            let mut current = active.lock().expect("raster peer lock");
            if current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, peer))
            {
                current.take();
            }
        }
        if fds[1].revents().contains(PollFlags::IN) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if token.is_none_or(|token| authenticate(&mut stream, token).is_ok())
                        && stream.set_nonblocking(true).is_ok()
                    {
                        *active.lock().expect("raster peer lock") = Some(Arc::new(stream));
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(_) => break,
            }
        }
    }
    active.lock().expect("raster peer lock").take();
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Auth {
    op: String,
    version: u32,
    token: String,
}

fn authenticate(peer: &mut UnixStream, token: &str) -> io::Result<()> {
    let deadline = Instant::now() + AUTH_WINDOW;
    let mut prefix = [0; 4];
    read_before(peer, &mut prefix, deadline)?;
    let length = u32::from_be_bytes(prefix) as usize;
    let mut body = [0; MAX_HEADER + 1];
    let body = body
        .get_mut(..length)
        .filter(|body| body.len() > 1)
        .ok_or(io::ErrorKind::InvalidData)?;
    read_before(peer, &mut body[..1], deadline)?;
    if body[0] != TEXT_KIND {
        return Err(io::ErrorKind::InvalidData.into());
    }
    read_before(peer, &mut body[1..], deadline)?;
    let auth: Auth = serde_json::from_slice(&body[1..])?;
    if auth.op != "auth" || auth.version != 1 || auth.token != token {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn read_before(peer: &mut UnixStream, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buffer.is_empty() {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        peer.set_read_timeout(Some(deadline - now))?;
        match peer.read(buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buffer = &mut buffer[n..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RawImageHeader<'a> {
    version: u32,
    ticket: &'a str,
    raster_key: &'a str,
    width: u32,
    height: u32,
    stride: u32,
    format: &'static str,
    byte_length: u64,
}

pub(crate) fn image_frame(
    ticket: &str,
    raster_key: &str,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    if ticket.is_empty() {
        return Err(Fault::invalid("rasterSocket requires a nonempty ticket"));
    }
    if ticket.len() + raster_key.len() > MAX_HEADER {
        return Err(Fault::limit("raw image metadata exceeds 4096 bytes"));
    }
    let max_axis = MAX_RAW_DIMENSION as u32;
    if !(1..=max_axis).contains(&width)
        || !(1..=max_axis).contains(&height)
        || width as usize * height as usize * 4 > MAX_RASTER_BYTES
    {
        return Err(Fault::limit(
            "raw image exceeds 8192 pixels per axis or 64 MiB",
        ));
    }
    let stride = width * 4;
    let header = RawImageHeader {
        version: 1,
        ticket,
        raster_key,
        width,
        height,
        stride,
        format: "rgba8_srgb_premul",
        byte_length: u64::from(stride) * u64::from(height),
    };
    let mut frame = vec![0; 5];
    serde_json::to_writer(&mut frame, &header)
        .map_err(|error| Fault::invalid(error.to_string()))?;
    let length = frame.len() - 4;
    if length > MAX_HEADER + 1 {
        return Err(Fault::limit("raw image metadata exceeds 4096 bytes"));
    }
    frame[..4].copy_from_slice(&(length as u32).to_be_bytes());
    frame[4] = RAW_IMAGE_KIND;
    Ok(frame)
}

pub(crate) fn no_peer() -> Fault {
    Fault::denied("no authenticated raster socket client connected")
}

pub(crate) fn sealed_pixels(pixels: &[u8]) -> io::Result<File> {
    let mut file = File::from(memfd_create(
        "zgui-raster",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    file.write_all(pixels)?;
    fcntl_add_seals(
        &file,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )?;
    Ok(file)
}

pub(crate) fn send_frame(mut peer: &UnixStream, frame: &[u8], file: &File) -> io::Result<()> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut storage);
    let rights = [file.as_fd()];
    assert!(
        control.push(SendAncillaryMessage::ScmRights(&rights)),
        "ancillary buffer sized for one descriptor"
    );
    let sent = loop {
        match sendmsg(
            peer,
            &[IoSlice::new(frame)],
            &mut control,
            SendFlags::NOSIGNAL,
        ) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(sent) => break sent,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    };
    peer.write_all(&frame[sent..])
}
