//! No Session cookie to a host reached through an invalid-certificate
//! exception (ADR 0042; deep review finding 564-1): the interception
//! withholds them only from the requests the Fetch domain pauses, and a
//! WebSocket handshake, among others, is never paused. The terminating
//! relay sees every decrypted byte of such a host's connection, which it
//! holds to HTTP/1.1, so it reads each request head whole before it goes
//! up, and ends the connection at the first that carries a `Cookie`
//! header, before any byte of it reaches the host. A request's body passes
//! as its framing says, `Content-Length` or chunked, and once a request
//! asks for an upgrade, a WebSocket's, the bytes after its head are no HTTP
//! and pass as they are.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// The protocol a guarded host's connection is held to, as ALPN names it.
pub(crate) const HTTP_1_1: &[u8] = b"http/1.1";

/// The longest request head the relay reads before it ends the connection.
const HEAD_LIMIT: usize = 256 * 1024;

/// The most header fields a request head carries.
const FIELDS: usize = 256;

/// The most bytes read at once.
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
    /// Reads more of the browser's bytes: false once its side ended.
    async fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = vec![0; CHUNK];
        let count = self.from.read(&mut chunk).await?;
        self.read.extend_from_slice(&chunk[..count]);
        Ok(count > 0)
    }

    /// Sends the first `count` bytes read up to `to`.
    async fn send(&mut self, count: usize, to: &mut (impl AsyncWrite + Unpin)) -> io::Result<u64> {
        to.write_all(&self.read[..count]).await?;
        self.read.drain(..count);
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }
}

/// Copies the browser's requests from `from` to `to` while recording whether
/// each HTTP/1.1 request is `HEAD` on `heads` so downstream response-head
/// validation knows whether to expect a response body (ADRs 0042, 0067, 0118).
/// When `forbid_cookies` is true, any request with a `Cookie` header or
/// unreadable head ends the connection as [`Guarded::Withheld`]; when false,
/// non-HTTP streams fall back to raw pass-through.
pub(crate) async fn requests_with_tracking<R, W>(
    from: &mut R,
    to: &mut W,
    forbid_cookies: bool,
    heads: Option<&tokio::sync::mpsc::Sender<bool>>,
) -> Guarded
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut pending = Pending {
        from,
        read: Vec::new(),
    };
    let guarded = match guard(&mut pending, to, forbid_cookies, heads).await {
        Ok(guarded) => guarded,
        Err(_) => Guarded::Ended(0),
    };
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
                Read::Refused => {
                    let left = pending.read.len();
                    sent += pending.send(left, to).await?;
                    sent += tokio::io::copy(pending.from, to).await?;
                    return Ok(Guarded::Ended(sent));
                }
                Read::Partial if pending.read.len() > HEAD_LIMIT => {
                    if forbid_cookies {
                        return Ok(Guarded::Withheld);
                    }
                    let left = pending.read.len();
                    sent += pending.send(left, to).await?;
                    sent += tokio::io::copy(pending.from, to).await?;
                    return Ok(Guarded::Ended(sent));
                }
                Read::Partial => {
                    if !pending.fill().await? {
                        if !forbid_cookies && !pending.read.is_empty() {
                            let left = pending.read.len();
                            sent += pending.send(left, to).await?;
                        }
                        return Ok(Guarded::Ended(sent));
                    }
                }
            }
        };
        if let Some(heads) = heads {
            let _ = heads.try_send(is_head);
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
    let mut fields = [httparse::EMPTY_HEADER; FIELDS];
    let mut request = httparse::Request::new(&mut fields);
    let length = match request.parse(bytes) {
        Ok(httparse::Status::Complete(length)) => length,
        Ok(httparse::Status::Partial) => return Read::Partial,
        Err(_) => return Read::Refused,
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
        match declared.trim().parse() {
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

/// Sends `length` bytes of a body up.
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

/// Sends a chunked body up, to its last chunk and its trailer section.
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

/// How the downstream (`site -> browser`) direction of a terminated HTTP/1.1
/// connection ended.
pub(crate) enum Answers {
    /// Relayed `u64` bytes cleanly until close or EOF.
    Ended(u64),
    /// A malformed HTTP/1.x response head was rejected before any byte of it
    /// reached the browser (ADRs 0067 and 0118).
    InvalidResponse,
}

/// Copies the site's bytes to the browser on a terminated HTTP/1.1 connection,
/// validating every HTTP/1.x response head before writing any byte of that head
/// to `to` (ADRs 0067 and 0118). Non-HTTP streams (whose initial bytes do not
/// start with `HTTP/`) pass through unchanged.
pub(crate) async fn responses<R, W>(
    from: &mut R,
    to: &mut W,
    heads: &mut tokio::sync::mpsc::Receiver<bool>,
) -> Answers
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut pending = Pending {
        from,
        read: Vec::new(),
    };
    let mut down = 0_u64;
    loop {
        while pending.read.len() < 5 && b"HTTP/".starts_with(&pending.read) {
            if !matches!(pending.fill().await, Ok(true)) {
                let left = pending.read.len();
                if left > 0
                    && let Ok(sent) = pending.send(left, to).await
                {
                    let _ = to.flush().await;
                    down = down.saturating_add(sent);
                }
                let _ = to.shutdown().await;
                return Answers::Ended(down);
            }
        }
        if !pending.read.starts_with(b"HTTP/") {
            let left = pending.read.len();
            if let Ok(sent) = pending.send(left, to).await {
                let _ = to.flush().await;
                down = down.saturating_add(sent);
                if let Ok(copied) = tokio::io::copy(pending.from, to).await {
                    down = down.saturating_add(copied);
                }
            }
            let _ = to.shutdown().await;
            return Answers::Ended(down);
        }
        let to_head = heads.try_recv().unwrap_or(false);
        match forward_response(&mut pending, to, to_head).await {
            Ok((bytes, ResponseEnd::Kept)) => down = down.saturating_add(bytes),
            Ok((bytes, ResponseEnd::Done)) => {
                let _ = to.shutdown().await;
                return Answers::Ended(down.saturating_add(bytes));
            }
            Err(ResponseError::Malformed) => return Answers::InvalidResponse,
            Err(ResponseError::Io) => {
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

enum ResponseHead {
    Partial,
    Malformed,
    Whole {
        length: usize,
        status: u16,
        framing: ResponseFraming,
        closes: bool,
    },
}

enum ResponseFraming {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

fn parse_response_head(bytes: &[u8], to_head: bool) -> ResponseHead {
    let mut fields = [httparse::EMPTY_HEADER; FIELDS];
    let mut response = httparse::Response::new(&mut fields);
    let length = match httparse::ParserConfig::default()
        .allow_obsolete_multiline_headers_in_responses(true)
        .parse_response(&mut response, bytes)
    {
        Ok(httparse::Status::Complete(length)) if length <= HEAD_LIMIT => length,
        Ok(httparse::Status::Complete(_)) | Err(_) => return ResponseHead::Malformed,
        Ok(httparse::Status::Partial) if bytes.len() > HEAD_LIMIT => {
            return ResponseHead::Malformed;
        }
        Ok(httparse::Status::Partial) => return ResponseHead::Partial,
    };
    let Some(status) = response.code else {
        return ResponseHead::Malformed;
    };
    let mut content_length: Option<u64> = None;
    let mut last_coding: Option<Vec<u8>> = None;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    for field in response.headers.iter() {
        if field.name.eq_ignore_ascii_case("content-length") {
            let Ok(text) = std::str::from_utf8(field.value) else {
                return ResponseHead::Malformed;
            };
            for part in text.split(',') {
                let Ok(value) = part.trim().parse::<u64>() else {
                    return ResponseHead::Malformed;
                };
                if content_length.is_some_and(|prior| prior != value) {
                    return ResponseHead::Malformed;
                }
                content_length = Some(value);
            }
        } else if field.name.eq_ignore_ascii_case("transfer-encoding") {
            for part in field.value.split(|byte| *byte == b',') {
                let trimmed = part.trim_ascii();
                if !trimmed.is_empty() {
                    last_coding = Some(trimmed.to_vec());
                }
            }
        } else if field.name.eq_ignore_ascii_case("connection") {
            for part in field.value.split(|byte| *byte == b',') {
                let trimmed = part.trim_ascii();
                if trimmed.eq_ignore_ascii_case(b"close") {
                    conn_close = true;
                } else if trimmed.eq_ignore_ascii_case(b"keep-alive") {
                    conn_keep_alive = true;
                }
            }
        }
    }
    let mut closes = conn_close || (response.version == Some(0) && !conn_keep_alive);
    let framing = if to_head || (100..200).contains(&status) || status == 204 || status == 304 {
        ResponseFraming::Empty
    } else if let Some(last) = last_coding {
        closes |= content_length.is_some();
        if last.eq_ignore_ascii_case(b"chunked") {
            ResponseFraming::Chunked
        } else {
            ResponseFraming::UntilClose
        }
    } else {
        content_length.map_or(ResponseFraming::UntilClose, |length| {
            if length == 0 {
                ResponseFraming::Empty
            } else {
                ResponseFraming::Length(length)
            }
        })
    };
    closes |= matches!(framing, ResponseFraming::UntilClose);
    ResponseHead::Whole {
        length,
        status,
        framing,
        closes,
    }
}

async fn drain_remaining<R, W>(
    pending: &mut Pending<'_, R>,
    to: &mut W,
) -> Result<u64, ResponseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0_u64;
    let left = pending.read.len();
    if left > 0 {
        sent = sent.saturating_add(
            pending
                .send(left, to)
                .await
                .map_err(|_| ResponseError::Io)?,
        );
    }
    sent = sent.saturating_add(
        tokio::io::copy(pending.from, to)
            .await
            .map_err(|_| ResponseError::Io)?,
    );
    Ok(sent)
}

async fn forward_response<R, W>(
    pending: &mut Pending<'_, R>,
    to: &mut W,
    to_head: bool,
) -> Result<(u64, ResponseEnd), ResponseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut sent = 0_u64;
    loop {
        let (length, status, framing, closes) = loop {
            match parse_response_head(&pending.read, to_head) {
                ResponseHead::Whole {
                    length,
                    status,
                    framing,
                    closes,
                } => break (length, status, framing, closes),
                ResponseHead::Malformed => return Err(ResponseError::Malformed),
                ResponseHead::Partial => {
                    if !pending.fill().await.map_err(|_| ResponseError::Io)? {
                        return Err(ResponseError::Io);
                    }
                }
            }
        };
        sent = sent.saturating_add(
            pending
                .send(length, to)
                .await
                .map_err(|_| ResponseError::Io)?,
        );
        to.flush().await.map_err(|_| ResponseError::Io)?;
        if status == 101 {
            sent = sent.saturating_add(drain_remaining(pending, to).await?);
            return Ok((sent, ResponseEnd::Done));
        }
        if (100..200).contains(&status) {
            continue;
        }
        match framing {
            ResponseFraming::Empty => {}
            ResponseFraming::Length(length) => {
                sent = sent.saturating_add(
                    body(pending, to, length)
                        .await
                        .map_err(|_| ResponseError::Io)?,
                );
                to.flush().await.map_err(|_| ResponseError::Io)?;
            }
            ResponseFraming::Chunked => {
                sent =
                    sent.saturating_add(chunks(pending, to).await.map_err(|_| ResponseError::Io)?);
                to.flush().await.map_err(|_| ResponseError::Io)?;
            }
            ResponseFraming::UntilClose => {
                sent = sent.saturating_add(drain_remaining(pending, to).await?);
                return Ok((sent, ResponseEnd::Done));
            }
        }
        let end = if closes {
            ResponseEnd::Done
        } else {
            ResponseEnd::Kept
        };
        return Ok((sent, end));
    }
}

/// Sends a chunked body's trailer section up, to the empty line that ends
/// it.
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
