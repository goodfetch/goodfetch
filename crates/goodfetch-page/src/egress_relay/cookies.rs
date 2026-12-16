//! HTTP/1.1 framing inspection for TLS-terminated connections on the egress
//! relay (ADRs 0042, 0067 and 0118):
//!
//! - **Upstream (`browser -> site`):** reads each request head whole before it
//!   goes up, records whether it is `HEAD` on a backpressured channel so the
//!   downstream parser stays in lockstep, and when `forbid_cookies` is set
//!   (hosts reached through an invalid-certificate exception; ADR 0042, deep
//!   review finding 564-1) ends the connection at the first request carrying a
//!   `Cookie` header before any byte reaches the host. Malformed or oversized
//!   HTTP/1.1 request heads fail closed rather than falling back to uninspected
//!   raw copy. After an upgrade request (such as a WebSocket handshake), bytes
//!   following its head pass unchanged.
//! - **Downstream (`site -> browser`):** delegates every HTTP/1.x response head
//!   and body to the relay's shared [`super::message::Incoming`] and
//!   [`super::head::answered`] parser (shared `HEAD_LIMIT`, `FIELD_LIMIT`,
//!   strict ASCII-digit `Content-Length`, bare-CR / NUL / missing-colon
//!   refusal, and validated chunked trailers), failing closed as
//!   [`Answers::InvalidResponse`] before any byte of a malformed or non-HTTP
//!   response reaches the browser.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use super::head::{Body, FIELD_LIMIT, HEAD_LIMIT, Unread};
use super::message::{Incoming, widened};

/// The protocol a guarded host's connection is held to, as ALPN names it.
pub(crate) const HTTP_1_1: &[u8] = b"http/1.1";

/// The most bytes read at once into the upstream request buffer.
const CHUNK: usize = 16 * 1024;

/// How a guarded connection's requests went up.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Guarded {
    /// The browser's side ended, every request having gone up: these many
    /// bytes.
    Ended(u64),
    /// A request carried a `Cookie` header, or a head the relay cannot
    /// read, and the connection ends before any byte of it went up.
    Withheld,
}

/// How a request's body is framed, and what follows it.
enum Framing {
    /// None: the next request's head follows.
    Empty,
    /// This many bytes.
    Length(u64),
    /// Chunked (RFC 9112, section 7.1).
    Chunked,
    /// An upgrade, a WebSocket's: what follows is no HTTP.
    Upgraded,
}

/// The browser's bytes read but not yet sent up.
struct Pending<'a, R> {
    from: &'a mut R,
    read: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Pending<'_, R> {
    /// Reads more of the browser's bytes, reusing the internal buffer: false
    /// once its side ended.
    async fn fill(&mut self) -> io::Result<bool> {
        self.read.reserve(CHUNK);
        let count = self.from.read_buf(&mut self.read).await?;
        Ok(count > 0)
    }

    /// Sends the first `count` bytes read up to `to`.
    async fn send(&mut self, count: usize, to: &mut (impl AsyncWrite + Unpin)) -> io::Result<u64> {
        to.write_all(&self.read[..count]).await?;
        self.read.drain(..count);
        Ok(widened(count))
    }
}

/// Copies the browser's requests from `from` to `to` while recording whether
/// each HTTP/1.1 request is `HEAD` on `heads` (with backpressure) so
/// downstream response-head validation stays in lockstep (ADRs 0042, 0067,
/// 0118). When `forbid_cookies` is true, any request with a `Cookie` header or
/// unreadable head ends the connection as [`Guarded::Withheld`]; when false,
/// malformed or oversized HTTP/1.1 request heads fail closed and end the
/// connection without falling back to uninspected raw copy.
pub(crate) async fn requests_with_tracking<R, W>(
    from: &mut R,
    to: &mut W,
    forbid_cookies: bool,
    heads: Option<tokio::sync::mpsc::Sender<bool>>,
) -> Guarded
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut pending = Pending {
        from,
        read: Vec::new(),
    };
    let guarded = match guard(&mut pending, to, forbid_cookies, heads.as_ref()).await {
        Ok(guarded) => guarded,
        Err(_) => Guarded::Ended(0),
    };
    // Close the HEAD-tracking channel immediately so downstream `responses`
    // finishes once every already-sent request's response has been relayed.
    drop(heads);
    if matches!(guarded, Guarded::Ended(_)) {
        let _ = to.shutdown().await;
    }
    guarded
}

async fn guard<R, W>(
    pending: &mut Pending<'_, R>,
    to: &mut W,
    forbid_cookies: bool,
    heads: Option<&tokio::sync::mpsc::Sender<bool>>,
) -> io::Result<Guarded>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0_u64;
    loop {
        let (length, framing, is_head) = loop {
            match head(&pending.read, forbid_cookies) {
                Read::Whole {
                    length,
                    framing,
                    is_head,
                } => break (length, framing, is_head),
                Read::Refused if forbid_cookies => return Ok(Guarded::Withheld),
                Read::Refused => return Ok(Guarded::Ended(sent)),
                Read::Partial if pending.read.len() > HEAD_LIMIT => {
                    return Ok(if forbid_cookies {
                        Guarded::Withheld
                    } else {
                        Guarded::Ended(sent)
                    });
                }
                Read::Partial => {
                    if !pending.fill().await? {
                        return Ok(Guarded::Ended(sent));
                    }
                }
            }
        };
        if let Some(heads) = heads
            && heads.send(is_head).await.is_err()
        {
            return Ok(Guarded::Ended(sent));
        }
        sent += pending.send(length, to).await?;
        match framing {
            Framing::Empty => {}
            Framing::Length(length) => sent += body(pending, to, length).await?,
            Framing::Chunked => sent += chunks(pending, to).await?,
            Framing::Upgraded => {
                let left = pending.read.len();
                sent += pending.send(left, to).await?;
                sent += tokio::io::copy(pending.from, to).await?;
                return Ok(Guarded::Ended(sent));
            }
        }
    }
}

/// What the bytes read hold of a request head.
enum Read {
    /// A whole head of `length` bytes, its body framed as `framing`.
    Whole {
        length: usize,
        framing: Framing,
        is_head: bool,
    },
    /// Not all of it yet.
    Partial,
    /// One that carries a `Cookie` header, or no HTTP/1.1 head.
    Refused,
}

/// Reads the request head `bytes` start with.
fn head(bytes: &[u8], forbid_cookies: bool) -> Read {
    let mut fields = [httparse::EMPTY_HEADER; FIELD_LIMIT];
    let mut request = httparse::Request::new(&mut fields);
    let length = match request.parse(bytes) {
        Ok(httparse::Status::Complete(length)) if length <= HEAD_LIMIT => length,
        Ok(httparse::Status::Complete(_)) | Err(_) => return Read::Refused,
        Ok(httparse::Status::Partial) => return Read::Partial,
    };
    let is_head = request.method == Some("HEAD");
    let named = |name: &'static str| {
        request
            .headers
            .iter()
            .filter(move |field| field.name.eq_ignore_ascii_case(name))
            .map(|field| String::from_utf8_lossy(field.value).into_owned())
    };
    if forbid_cookies && named("cookie").next().is_some() {
        return Read::Refused;
    }
    let chunked = named("transfer-encoding").any(|coding| {
        coding
            .rsplit(',')
            .next()
            .is_some_and(|last| last.trim().eq_ignore_ascii_case("chunked"))
    });
    let framing = if named("upgrade").next().is_some() || request.method == Some("CONNECT") {
        Framing::Upgraded
    } else if chunked {
        Framing::Chunked
    } else if let Some(declared) = named("content-length").next() {
        let trimmed = declared.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Read::Refused;
        }
        match trimmed.parse::<u64>() {
            Ok(0) => Framing::Empty,
            Ok(length) => Framing::Length(length),
            Err(_) => return Read::Refused,
        }
    } else {
        Framing::Empty
    };
    Read::Whole {
        length,
        framing,
        is_head,
    }
}

/// Sends `length` bytes of a request body up.
async fn body<R, W>(pending: &mut Pending<'_, R>, to: &mut W, length: u64) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut left = length;
    while left > 0 {
        if pending.read.is_empty() && !pending.fill().await? {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let count = usize::try_from(left)
            .unwrap_or(usize::MAX)
            .min(pending.read.len());
        left -= pending.send(count, to).await?;
    }
    Ok(length)
}

/// Sends a chunked request body up, to its last chunk and its trailer section.
async fn chunks<R, W>(pending: &mut Pending<'_, R>, to: &mut W) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0;
    loop {
        let (line, size) = loop {
            match httparse::parse_chunk_size(&pending.read) {
                Ok(httparse::Status::Complete(read)) => break read,
                Ok(httparse::Status::Partial) if pending.read.len() <= HEAD_LIMIT => {
                    if !pending.fill().await? {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        };
        sent += pending.send(line, to).await?;
        if size == 0 {
            return Ok(sent + trailers(pending, to).await?);
        }
        sent += body(pending, to, size.saturating_add(2)).await?;
    }
}

/// Sends a chunked request body's trailer section up, to the empty line that
/// ends it.
async fn trailers<R, W>(pending: &mut Pending<'_, R>, to: &mut W) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0;
    loop {
        let Some(end) = pending.read.windows(2).position(|pair| pair == b"\r\n") else {
            if pending.read.len() > HEAD_LIMIT || !pending.fill().await? {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            continue;
        };
        sent += pending.send(end + 2, to).await?;
        if end == 0 {
            return Ok(sent);
        }
    }
}

/// How the downstream (`site -> browser`) direction of a terminated HTTP/1.1
/// connection ended.
pub(crate) enum Answers {
    /// Relayed `u64` bytes cleanly until close or EOF.
    Ended(u64),
    /// A malformed or non-HTTP response head (or invalid chunked trailer) was
    /// rejected before any byte of it reached the browser (ADRs 0067 and 0118).
    InvalidResponse,
}

/// Copies the site's responses to the browser on a terminated HTTP/1.1
/// connection, validating every HTTP/1.x response head through
/// [`Incoming::answer`] (`head::answered`) before writing any byte of that
/// response to `to` (ADRs 0067 and 0118). Never falls back to raw pass-through
/// on non-`HTTP/` prefixes.
pub(crate) async fn responses<R, W>(
    from: &mut R,
    to: &mut W,
    mut heads: tokio::sync::mpsc::Receiver<bool>,
) -> Answers
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut incoming = Incoming::new(from, Vec::new());
    let mut down = 0_u64;
    loop {
        let Some(to_head) = heads.recv().await else {
            heads.close();
            let _ = to.shutdown().await;
            return Answers::Ended(down);
        };
        match forward_response(&mut incoming, to, to_head).await {
            Ok((bytes, ResponseEnd::Kept)) => down = down.saturating_add(bytes),
            Ok((bytes, ResponseEnd::Done)) => {
                heads.close();
                let _ = to.shutdown().await;
                return Answers::Ended(down.saturating_add(bytes));
            }
            Err(ResponseError::Malformed) => {
                heads.close();
                return Answers::InvalidResponse;
            }
            Err(ResponseError::Io) => {
                heads.close();
                let _ = to.shutdown().await;
                return Answers::Ended(down);
            }
        }
    }
}

enum ResponseEnd {
    Kept,
    Done,
}

enum ResponseError {
    Malformed,
    Io,
}

async fn forward_response<R, W>(
    incoming: &mut Incoming<&mut R>,
    to: &mut W,
    to_head: bool,
) -> Result<(u64, ResponseEnd), ResponseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0_u64;
    loop {
        let (head_bytes, answered) = match incoming.answer(to_head).await {
            Ok(pair) => pair,
            Err(Unread::Malformed) => return Err(ResponseError::Malformed),
            Err(Unread::Closed) => return Err(ResponseError::Io),
        };
        to.write_all(&head_bytes)
            .await
            .map_err(|_| ResponseError::Io)?;
        to.flush().await.map_err(|_| ResponseError::Io)?;
        sent = sent.saturating_add(widened(head_bytes.len()));
        if answered.status == 101 {
            let rest = incoming
                .pass_body(Body::UntilClose, to)
                .await
                .map_err(|_| ResponseError::Io)?;
            return Ok((sent.saturating_add(rest), ResponseEnd::Done));
        }
        if (100..200).contains(&answered.status) {
            continue;
        }
        let body_bytes = incoming.pass_body(answered.body, to).await.map_err(|err| {
            if err.kind() == io::ErrorKind::InvalidData {
                ResponseError::Malformed
            } else {
                ResponseError::Io
            }
        })?;
        to.flush().await.map_err(|_| ResponseError::Io)?;
        sent = sent.saturating_add(body_bytes);
        let end = if answered.closes {
            ResponseEnd::Done
        } else {
            ResponseEnd::Kept
        };
        return Ok((sent, end));
    }
}
