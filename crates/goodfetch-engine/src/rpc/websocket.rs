//! The protocol over WebSocket (ADR 0049), the carriage of edge and
//! serverless Clients on an Exposed Daemon's address, beside newline-
//! delimited JSON-RPC on the same address: a Connection whose first byte
//! opens an HTTP request line is a WebSocket handshake, any other is lines.
//! The handshake is refused with `403` when its `Host` is not one of the
//! names the Daemon is reached at, or its `Origin` is missing or not one of
//! them over `http` (ADRs 0017 and 0067), so a page of another origin, or
//! one that rebinds a name to the Daemon's address, never opens it; behind
//! TLS terminated upstream, a trusted proxy's `X-Forwarded-Proto: https`
//! and `X-Forwarded-Host` add the name it served. A
//! handshake that offers the subprotocol `goodfetch.v<major>` of the
//! protocol version is answered with it (spec #606's Transports). Each
//! text or binary message then carries one JSON-RPC message, and each
//! message the engine sends is one text message; the `hello` with its token
//! still comes first. A message longer than
//! [`MAX_MESSAGE_BYTES`](crate::framing::MAX_MESSAGE_BYTES) ends in its
//! typed limit error, and the Connection then closes, since a WebSocket
//! cannot skip it. A handshake at
//! [`CHANNEL_PATH`](goodfetch_protocol::live_view::CHANNEL_PATH) opens a
//! Live view channel instead (ADR 0031), under the same `Host` and
//! `Origin` rules, where `live_view.enabled` is on; a path a listener does
//! not serve is answered `404`.

use std::borrow::Cow;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode, header};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::endpoint::{self, Authorities, Hosts, Origins, Refusal};
use crate::framing::{Frame, MAX_MESSAGE_BYTES};
use crate::live_view::Grants;
use crate::transport::{ConnectionReader, ConnectionWriter};

/// Why no WebSocket opened.
#[derive(Debug)]
pub(super) enum NotOpened {
    /// The handshake for that path broke a rule; it was answered `403`.
    Refused(Refusal, Path),
    /// The request was no WebSocket handshake, was for a path not served,
    /// or the Connection failed.
    Failed(Error),
}

/// What a Connection receives, the bytes already read from it first.
pub(super) struct Prefixed {
    read: Vec<u8>,
    at: usize,
    reader: ConnectionReader,
}

impl Prefixed {
    pub(super) fn new(read: Vec<u8>, reader: ConnectionReader) -> Self {
        Self {
            read,
            at: 0,
            reader,
        }
    }

    /// Whether the bytes already read open an HTTP request line, whose
    /// method is a token of capital letters, rather than a JSON-RPC line,
    /// which opens with `{` or whitespace.
    pub(super) fn opens_a_request(&self) -> bool {
        self.read.first().is_some_and(u8::is_ascii_uppercase)
    }

    /// Whether the bytes already read open a TLS handshake record.
    pub(super) fn opens_a_tls_handshake(&self) -> bool {
        self.read.first() == Some(&TLS_HANDSHAKE_RECORD)
    }

    /// Whether the Connection closed before sending a byte.
    pub(super) fn is_closed(&self) -> bool {
        self.read.is_empty()
    }
}

/// The content type of a TLS handshake record, which a `ClientHello` opens
/// with (RFC 8446, section 5.1).
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

impl AsyncRead for Prefixed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.at < this.read.len() {
            let left = &this.read[this.at..];
            let taken = left.len().min(buffer.remaining());
            buffer.put_slice(&left[..taken]);
            this.at += taken;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.reader).poll_read(context, buffer)
    }
}

/// A Connection's two directions joined again, as a WebSocket takes it.
pub(super) struct Rejoined {
    reader: Prefixed,
    writer: ConnectionWriter,
}

impl Rejoined {
    pub(super) fn new(reader: Prefixed, writer: ConnectionWriter) -> Self {
        Self { reader, writer }
    }
}

impl AsyncRead for Rejoined {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(context, buffer)
    }
}

impl AsyncWrite for Rejoined {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(context)
    }
}

/// Which WebSocket a handshake asks for, by its path: a Live view channel
/// at [`CHANNEL_PATH`] (ADR 0031), the protocol at any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Path {
    Protocol,
    LiveView,
}

impl Path {
    fn of(request: &Request) -> Self {
        if request.uri().path() == CHANNEL_PATH {
            Self::LiveView
        } else {
            Self::Protocol
        }
    }
}

/// What a handshake opened.
pub(super) enum Opened {
    /// The protocol's WebSocket, its two directions.
    Protocol(MessageReader, MessageWriter),
    /// A Live view channel, boxed: its stream is several times the
    /// protocol's two halves, together with the handshake's `Origin` and
    /// whether it matched the Daemon's own authorities (ADR 0149).
    LiveView {
        socket: Box<LiveViewSocket>,
        origin: Option<String>,
        origin_matches_daemon: bool,
    },
}

/// A Live view channel's WebSocket.
pub(super) type LiveViewSocket = WebSocketStream<Carried>;

/// Whether a handshake's `X-Forwarded-Host` and `X-Forwarded-Proto` are
/// read: only from a proxy an Exposed Daemon behind TLS terminated upstream
/// trusts (`daemon.trusted_proxies`, ADR 0049).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Forwarded {
    Read,
    Ignored,
}

/// The handshake on `stream`, its `Host` and `Origin` held to
/// `authorities`, and to the name a trusted proxy forwarded when
/// `forwarded` reads it, for one of the `paths` it serves: what it
/// opened, or why it did not open. A handshake for a path it does not
/// serve is answered `404`, a closed door rather than a refusal.
///
/// # Cancel safety
///
/// Dropping the future drops the Connection.
pub(super) async fn accept(
    stream: Rejoined,
    authorities: &Authorities,
    forwarded: Forwarded,
    paths: &[Path],
    live_view_grants: Option<&Grants>,
) -> Result<Opened, NotOpened> {
    let mut asked = None;
    let mut refused = None;
    let mut handshake_origin: Option<String> = None;
    let mut origin_matches_daemon = false;
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback answers its own `ErrorResponse`"
    )]
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let path = Path::of(request);
        asked = Some(path);
        let mut answer = ErrorResponse::new(None);
        if !paths.contains(&path) {
            *answer.status_mut() = StatusCode::NOT_FOUND;
            return Err(answer);
        }
        let raw_origin = request.headers().get(header::ORIGIN);
        let origin_header_valid = raw_origin.is_none_or(|value| value.to_str().is_ok());
        let origin = raw_origin
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        match refusal(request, authorities, forwarded) {
            None if path == Path::Protocol => Ok(with_subprotocol(request, response)),
            None => {
                handshake_origin = origin;
                origin_matches_daemon = true;
                Ok(response)
            }
            Some(Refusal::OriginForeign | Refusal::OriginMissing)
                if path == Path::LiveView
                    && origin_header_valid
                    && live_view_grants.is_some_and(|grants| {
                        grants.admits_handshake_origin(origin.as_deref())
                    }) =>
            {
                handshake_origin = origin;
                origin_matches_daemon = false;
                Ok(response)
            }
            Some(refusal) => {
                refused = Some(refusal);
                *answer.status_mut() = StatusCode::FORBIDDEN;
                Err(answer)
            }
        }
    };
    let config = config();
    let stream: Carried = Box::new(stream);
    let opened = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config)).await;
    match (opened, refused, asked) {
        (Ok(socket), _, Some(Path::LiveView)) => Ok(Opened::LiveView {
            socket: Box::new(socket),
            origin: handshake_origin,
            origin_matches_daemon,
        }),
        (Ok(socket), _, _) => {
            let (sink, stream) = socket.split();
            Ok(Opened::Protocol(MessageReader(stream), MessageWriter(sink)))
        }
        (Err(_), Some(refusal), path) => {
            Err(NotOpened::Refused(refusal, path.unwrap_or(Path::Protocol)))
        }
        (Err(error), None, _) => Err(NotOpened::Failed(error)),
    }
}

/// A WebSocket's limits: one JSON-RPC message per message, at most
/// [`MAX_MESSAGE_BYTES`] long.
fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES))
}

/// The bytes a WebSocket runs over: a Connection rejoined, or the
/// connection an HTTP server upgraded.
pub(crate) trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

pub(super) type Carried = Box<dyn Duplex>;

/// `response` naming the subprotocol of the protocol's major,
/// `goodfetch.v<major>`, when `request` offers it among its
/// `Sec-WebSocket-Protocol`s. A handshake that offers none, or only others,
/// is answered without one: the Client's WebSocket then fails one it
/// offered (RFC 6455, section 4.1), and one that offered none opens.
fn with_subprotocol(request: &Request, mut response: Response) -> Response {
    let ours = PROTOCOL_VERSION.websocket_subprotocol();
    let offered = request
        .headers()
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|offered| offered.trim() == ours);
    if offered && let Ok(value) = HeaderValue::from_str(&ours) {
        response
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, value);
    }
    response
}

/// The rule `request` breaks, if any: its `Host` first, then its `Origin`,
/// each held to `authorities` and, when `forwarded` reads them, the
/// `X-Forwarded-Host` and `X-Forwarded-Proto` a trusted proxy sent.
/// `Forwarded` (RFC 7239) and `X-Forwarded-For` are never read.
fn refusal(request: &Request, authorities: &Authorities, forwarded: Forwarded) -> Option<Refusal> {
    let value = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    let authorities = match forwarded {
        Forwarded::Ignored => Cow::Borrowed(authorities),
        Forwarded::Read => {
            Cow::Owned(authorities.forwarded(value(X_FORWARDED_HOST), value(X_FORWARDED_PROTO)))
        }
    };
    endpoint::refusal(
        value(header::HOST.as_str()),
        value(header::ORIGIN.as_str()),
        Hosts::Named(&authorities),
        Origins::Required(&[&authorities]),
    )
}

const X_FORWARDED_HOST: &str = "x-forwarded-host";
const X_FORWARDED_PROTO: &str = "x-forwarded-proto";

/// The messages a WebSocket's Client sends.
pub(super) struct MessageReader(SplitStream<WebSocketStream<Carried>>);

impl MessageReader {
    /// Reads the next message and appends its JSON-RPC message to
    /// `frames`; `false` once the WebSocket has ended, after appending a
    /// message too large to read, if that ended it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no message.
    pub(super) async fn read(&mut self, frames: &mut Vec<Frame>) -> bool {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Text(text))) => {
                    frames.push(Frame::Line(text.as_bytes().to_vec()));
                    return true;
                }
                Some(Ok(Message::Binary(bytes))) => {
                    frames.push(Frame::Line(bytes.to_vec()));
                    return true;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Err(Error::Capacity(_))) => {
                    frames.push(Frame::TooLarge);
                    return false;
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return false,
            }
        }
    }
}

/// What the engine sends a WebSocket's Client.
pub(super) struct MessageWriter(SplitSink<WebSocketStream<Carried>, Message>);

impl MessageWriter {
    /// Queues `line`, one JSON-RPC message and its newline, as one text
    /// message; `false` once the WebSocket is gone.
    pub(super) async fn feed(&mut self, mut line: Vec<u8>) -> bool {
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        let text = String::from_utf8(line).expect("invariant: the engine's messages are JSON");
        self.0.feed(Message::text(text)).await.is_ok()
    }

    /// Sends what is queued; `false` once the WebSocket is gone.
    pub(super) async fn flush(&mut self) -> bool {
        self.0.flush().await.is_ok()
    }

    /// Closes the WebSocket.
    pub(super) async fn close(mut self) {
        let _ = self.0.close().await;
    }
}
