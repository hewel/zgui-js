//! Serve a read-only Markdown page to the native preview shell.

mod markdown;
mod viewer;

use std::{
    borrow::Cow,
    env, fs,
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    process::ExitCode,
};

use host_services::unix_socket::MAX_MESSAGE_BYTES;
use serde::{Deserialize, Serialize};
use zgui_static_render::{LogicalPoint, Rect};

use viewer::{Page, Viewer};

const TEXT_KIND: u8 = 0x00;
const MAX_REQUEST_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Layout {
        generation: u64,
        width: f64,
        scale: f64,
    },
    Select {
        generation: u64,
        seq: u64,
        anchor: Point,
        // A point without a drag endpoint requests the paragraph under the pointer.
        focus: Option<Point>,
    },
}

#[derive(Deserialize)]
struct Point {
    x: f64,
    y: f64,
}

impl From<Point> for LogicalPoint {
    fn from(point: Point) -> Self {
        Self {
            x: point.x,
            y: point.y,
        }
    }
}

#[derive(Deserialize)]
struct RequestIdentity {
    generation: u64,
}

#[derive(Serialize)]
struct Reply<'a> {
    generation: u64,
    #[serde(flatten)]
    op: ReplyOp<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum ReplyOp<'a> {
    Page {
        width: f64,
        height: f64,
        scale: f64,
    },
    Ready,
    Selection {
        seq: u64,
        text: String,
        rectangles: Vec<Rect>,
    },
    Error {
        message: &'a str,
    },
}

struct Connection {
    peer: UnixStream,
    output: Vec<u8>,
}

struct BoundedJson<'a>(&'a mut Vec<u8>);

impl Write for BoundedJson<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len() - 5 + bytes.len() > MAX_MESSAGE_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Connection {
    fn send(&mut self, generation: u64, op: ReplyOp<'_>) -> io::Result<()> {
        self.output.clear();
        self.output.extend_from_slice(&[0, 0, 0, 0, TEXT_KIND]);
        let result =
            serde_json::to_writer(BoundedJson(&mut self.output), &Reply { generation, op });
        if let Err(error) = result {
            if error.io_error_kind() != Some(io::ErrorKind::FileTooLarge) {
                return Err(error.into());
            }
            self.output.truncate(5);
            serde_json::to_writer(
                &mut self.output,
                &Reply {
                    generation,
                    op: ReplyOp::Error {
                        message: "reply exceeds the Unix socket message limit",
                    },
                },
            )?;
        }
        let length = (self.output.len() - 4) as u32;
        self.output[..4].copy_from_slice(&length.to_be_bytes());
        self.peer.write_all(&self.output)
    }

    fn send_page(
        &mut self,
        viewer: &mut Viewer,
        page: &mut Page,
        generation: u64,
    ) -> io::Result<bool> {
        let size = page.size();
        self.send(
            generation,
            ReplyOp::Page {
                width: size.width,
                height: size.height,
                scale: page.layout.scale(),
            },
        )?;

        let ticket = generation.to_string();
        for y in page.strip_origins() {
            let image = match viewer.raster_strip(page, y) {
                Ok(image) => image,
                Err(message) => {
                    self.send(generation, ReplyOp::Error { message: &message })?;
                    return Ok(false);
                }
            };
            image.send_raw(&self.peer, &ticket, &y.to_string())?;
        }
        self.send(generation, ReplyOp::Ready)?;
        Ok(true)
    }
}

fn read_frame<'buf>(
    peer: &mut UnixStream,
    request: &'buf mut [u8; MAX_REQUEST_BYTES + 1],
) -> io::Result<Option<&'buf [u8]>> {
    let mut header = [0; 4];
    match peer.read_exact(&mut header[..1]) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    peer.read_exact(&mut header[1..])?;
    let length = u32::from_be_bytes(header) as usize;
    if !(1..=request.len()).contains(&length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a frame kind and at most 4096 bytes of request data",
        ));
    }
    peer.read_exact(&mut request[..length])?;
    Ok(Some(&request[..length]))
}

fn serve(peer: UnixStream, mut viewer: Viewer) -> io::Result<()> {
    let mut connection = Connection {
        peer,
        output: Vec::new(),
    };
    let mut frame = [0; MAX_REQUEST_BYTES + 1];
    let mut current: Option<(u64, Page)> = None;

    while let Some(frame) = read_frame(&mut connection.peer, &mut frame)? {
        let [TEXT_KIND, payload @ ..] = frame else {
            connection.send(
                0,
                ReplyOp::Error {
                    message: "expected a JSON text frame",
                },
            )?;
            continue;
        };
        match serde_json::from_slice(payload) {
            Ok(Request::Layout {
                generation,
                width,
                scale,
            }) => match viewer.prepare(width, scale) {
                Ok(mut page) => {
                    if connection.send_page(&mut viewer, &mut page, generation)? {
                        current = Some((generation, page));
                    }
                }
                Err(message) => {
                    connection.send(generation, ReplyOp::Error { message: &message })?
                }
            },
            Ok(Request::Select {
                generation,
                seq,
                anchor,
                focus,
            }) => {
                let Some((ready, page)) = &current else {
                    connection.send(
                        generation,
                        ReplyOp::Error {
                            message: "no page is ready",
                        },
                    )?;
                    continue;
                };
                if generation != *ready {
                    connection.send(
                        generation,
                        ReplyOp::Error {
                            message: "page generation is not current",
                        },
                    )?;
                    continue;
                }
                let anchor = anchor.into();
                let range = match focus {
                    Some(focus) => page.layout.select_text("page", anchor, focus.into()),
                    None => page.layout.select_paragraph("page", anchor),
                };
                match range {
                    Ok(selection) => {
                        let (text, rectangles) = selection
                            .map(|range| (range.text(), range.rectangles()))
                            .unwrap_or_default();
                        connection.send(
                            generation,
                            ReplyOp::Selection {
                                seq,
                                text,
                                rectangles,
                            },
                        )?;
                    }
                    Err(error) => connection.send(
                        generation,
                        ReplyOp::Error {
                            message: &error.message,
                        },
                    )?,
                }
            }
            Err(error) => {
                let generation = serde_json::from_slice::<RequestIdentity>(payload)
                    .map_or(0, |identity| identity.generation);
                connection.send(
                    generation,
                    ReplyOp::Error {
                        message: &error.to_string(),
                    },
                )?;
            }
        }
    }
    Ok(())
}

fn run() -> Result<(), String> {
    const USAGE: &str = "usage: md_preview SOCKET [file.md]";
    let mut args = env::args_os().skip(1);
    let socket = PathBuf::from(args.next().ok_or(USAGE)?);
    let path = args.next().map(PathBuf::from);
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let source = match path {
        Some(path) => Cow::Owned(
            fs::read_to_string(&path)
                .map_err(|error| format!("reading {}: {error}", path.display()))?,
        ),
        None => Cow::Borrowed(include_str!("sample.md")),
    };
    let viewer = Viewer::new(&source).map_err(|error| format!("opening document: {error}"))?;
    drop(source);

    let listener = UnixListener::bind(&socket)
        .map_err(|error| format!("binding {}: {error}", socket.display()))?;
    println!("READY");
    io::stdout()
        .flush()
        .map_err(|error| format!("signaling readiness: {error}"))?;
    let (peer, _) = listener
        .accept()
        .map_err(|error| format!("accepting shell connection: {error}"))?;
    drop(listener);
    match serve(peer, viewer) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!("serving preview: {error}")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Markdown Preview: {error}");
            ExitCode::FAILURE
        }
    }
}
