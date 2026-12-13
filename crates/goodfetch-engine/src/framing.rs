//! Newline-delimited JSON-RPC framing, without I/O: bytes in, lines out, and
//! each line decoded into a request, a notification or the reply to a handler
//! request the engine sent. A line longer than
//! [`MAX_MESSAGE_BYTES`] or nested deeper than [`MAX_DEPTH`] ends in its
//! typed limit error (ADR 0067), and the framer keeps no more than the limit
//! in memory while it skips the rest of that line.
//!
//! A line is decoded in one pass, which reads its envelope and only finds
//! where its params, result or error are (`serde_json`'s `RawValue`): the
//! message keeps its line, and its handler reads the params straight into
//! their type from where they are, as a reply's reader reads its result,
//! never through a `Value` or a copy (ADR 0140's E1).

use std::borrow::Cow;
use std::ops::Range;

use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ProtocolFailure, RequestId};
use serde::de;
use serde_json::Map;

pub use crate::wire::Received;

/// The longest message the engine reads, in bytes, its newline excluded.
/// Page bodies and files travel as handles, never inline.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// The deepest nesting of arrays and objects the engine reads.
pub const MAX_DEPTH: usize = 64;

/// One line the framer cut.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// A whole line, its newline removed.
    Line(Vec<u8>),
    /// A line longer than the framer's limit, skipped.
    TooLarge,
}

/// Cuts a byte stream into lines.
#[derive(Debug)]
pub struct Framer {
    line: Vec<u8>,
    has_non_whitespace: bool,
    oversized: bool,
    limit: usize,
    /// The first line's own limit, until that line ends.
    first: Option<usize>,
}

impl Framer {
    /// A framer that refuses lines longer than `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            line: Vec::new(),
            has_non_whitespace: false,
            oversized: false,
            limit,
            first: None,
        }
    }

    /// A framer that refuses a first line longer than `first` bytes, and
    /// each later line longer than `limit`: a connection's opening message
    /// has its own, smaller bound (#2324).
    pub fn opening(first: usize, limit: usize) -> Self {
        Self {
            first: Some(first),
            ..Self::new(limit)
        }
    }

    /// Whether the line being read has passed its limit, so its rest is
    /// skipped and it will end in [`Frame::TooLarge`].
    pub fn skipping(&self) -> bool {
        self.oversized
    }

    /// Takes the next bytes of the stream and appends each line they end to
    /// `frames`. A line holding only whitespace is no frame.
    pub fn feed(&mut self, mut bytes: &[u8], frames: &mut Vec<Frame>) {
        while let Some(end) = memchr::memchr(b'\n', bytes) {
            let part = &bytes[..end];
            if self.line.is_empty() && !self.oversized {
                let limit = self.first.unwrap_or(self.limit);
                if part.len() > limit {
                    self.first = None;
                    frames.push(Frame::TooLarge);
                } else if part.iter().any(|byte| !byte.is_ascii_whitespace()) {
                    self.first = None;
                    frames.push(Frame::Line(part.to_vec()));
                }
            } else {
                self.take(part);
                frames.extend(self.end_line());
            }
            bytes = &bytes[end + 1..];
        }
        self.take(bytes);
    }

    /// The stream ended: the last line, if it had no newline.
    pub fn finish(&mut self) -> Option<Frame> {
        self.end_line()
    }

    fn take(&mut self, part: &[u8]) {
        if self.oversized || part.is_empty() {
            return;
        }
        if self.line.len() + part.len() > self.first.unwrap_or(self.limit) {
            self.oversized = true;
            self.has_non_whitespace = false;
            self.line = Vec::new();
        } else {
            if !self.has_non_whitespace {
                self.has_non_whitespace = part.iter().any(|byte| !byte.is_ascii_whitespace());
            }
            self.line.extend_from_slice(part);
        }
    }

    fn end_line(&mut self) -> Option<Frame> {
        if std::mem::take(&mut self.oversized) {
            self.has_non_whitespace = false;
            self.first = None;
            return Some(Frame::TooLarge);
        }
        let has_non_whitespace = std::mem::take(&mut self.has_non_whitespace);
        let line = std::mem::take(&mut self.line);
        let frame = has_non_whitespace.then_some(Frame::Line(line));
        if frame.is_some() {
            self.first = None;
        }
        frame
    }
}

/// A message a Client sends.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    /// A call.
    Request {
        /// Its id.
        id: RequestId,
        /// Its method and params.
        call: Call,
    },
    /// A message that expects no reply.
    Notification(Call),
    /// The reply to a handler request the engine sent.
    Reply {
        /// The request's id.
        id: RequestId,
        /// Its result, where it is in its line, or its failure.
        answer: Result<Received, ErrorObject>,
    },
}

/// A request's or a notification's method and params, in the line they
/// came on.
#[derive(Debug, PartialEq)]
pub struct Call {
    line: String,
    method: Text,
    /// Where the params are; none when the message has none, or `null`.
    params: Option<Range<usize>>,
}

impl Call {
    /// Its method.
    pub fn method(&self) -> &str {
        match &self.method {
            Text::At(range) => &self.line[range.clone()],
            Text::Unescaped(method) => method,
        }
    }

    /// Its params' JSON text, where they are in the line: none when the
    /// message has none, or `null`.
    pub fn params(&self) -> Option<&str> {
        self.params.clone().map(|range| &self.line[range])
    }

    /// Its params, keeping the line they are in: `null` when it has none.
    pub fn into_params(self) -> Received {
        match self.params {
            Some(range) => Received::new(self.line, range),
            None => Received::new("null".to_owned(), 0..4),
        }
    }
}

/// A string member of the envelope: where it is in the line, or, when it
/// holds an escape, its text.
#[derive(Debug, PartialEq)]
enum Text {
    At(Range<usize>),
    Unescaped(String),
}

/// A line that is no message the engine reads.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{failure:?}: {detail}")]
pub struct DecodeError {
    /// The protocol failure it answers with.
    pub failure: ProtocolFailure,
    /// The id of the request, when the line holds a readable one.
    pub id: Option<RequestId>,
    /// What is wrong, for people.
    pub detail: String,
}

impl DecodeError {
    fn new(failure: ProtocolFailure, id: Option<RequestId>, detail: impl Into<String>) -> Self {
        Self {
            failure,
            id,
            detail: detail.into(),
        }
    }

    /// The error of a line the framer skipped as too large.
    pub fn too_large() -> Self {
        Self::new(
            ProtocolFailure::MessageTooLarge,
            None,
            format!("a message is longer than {MAX_MESSAGE_BYTES} bytes"),
        )
    }
}

/// The members a request may carry.
const REQUEST_FIELDS: &[&str] = &["jsonrpc", "id", "method", "params"];

/// The members a notification may carry.
const NOTIFICATION_FIELDS: &[&str] = &["jsonrpc", "method", "params"];

/// Decodes one line into a request, a notification or a reply, which keeps the
/// line: one pass validates JSON syntax, enforces [`MAX_DEPTH`], and reads its
/// envelope, and its params, result or error are read later from where they
/// are. A function of its own, never inlined in the build `xtask counts` reads
/// under Callgrind (`--cfg goodfetch_callgrind_names`), so that the run can
/// name it in `E1.handled_page_wire_share` (ADR 0140).
#[cfg_attr(goodfetch_callgrind_names, inline(never))]
pub fn decode(line: Vec<u8>) -> Result<Incoming, DecodeError> {
    let parse_error = |detail: String| DecodeError::new(ProtocolFailure::ParseError, None, detail);
    let too_deep = || {
        DecodeError::new(
            ProtocolFailure::MessageTooDeep,
            None,
            format!("a message nests arrays and objects deeper than {MAX_DEPTH}"),
        )
    };
    let line = match String::from_utf8(line) {
        Ok(line) => line,
        Err(error) => {
            if nesting_exceeds(error.as_bytes(), MAX_DEPTH) {
                return Err(too_deep());
            }
            return Err(parse_error(error.to_string()));
        }
    };
    let envelope = match parse_shape(&line, MAX_DEPTH) {
        Ok(Shape::Object(envelope)) => envelope,
        Ok(Shape::Batch) => {
            return Err(DecodeError::new(
                ProtocolFailure::InvalidRequest,
                None,
                "a batch, which the protocol does not take",
            ));
        }
        Ok(Shape::Scalar) => {
            return Err(DecodeError::new(
                ProtocolFailure::InvalidRequest,
                None,
                "a message is a JSON object",
            ));
        }
        Err(ScanError::TooDeep) => return Err(too_deep()),
        Err(ScanError::Syntax(detail)) => {
            if nesting_exceeds(line.as_bytes(), MAX_DEPTH) {
                return Err(too_deep());
            }
            return Err(parse_error(detail.to_owned()));
        }
    };
    let parsed = envelope.parse(&line)?;
    drop(envelope);
    match parsed {
        Parsed::Reply { id, answer } => Ok(Incoming::Reply {
            id,
            answer: answer.map(|range| Received::new(line, range)),
        }),
        Parsed::Call { id, method, params } => {
            let call = Call {
                line,
                method,
                params,
            };
            match id {
                Some(id) => Ok(Incoming::Request { id, call }),
                None => Ok(Incoming::Notification(call)),
            }
        }
    }
}

/// The parsed envelope fields before ownership of the raw line moves into [`Incoming`].
enum Parsed {
    Reply {
        id: RequestId,
        answer: Result<Range<usize>, ErrorObject>,
    },
    Call {
        id: Option<RequestId>,
        method: Text,
        params: Option<Range<usize>>,
    },
}

/// The envelope's members, the last of each name, as JSON reads them, plus the
/// lexicographically smallest unknown key for request/notification validation.
#[derive(Default)]
struct Envelope<'a> {
    jsonrpc: Option<&'a str>,
    id: Option<&'a str>,
    method: Option<&'a str>,
    params: Option<&'a str>,
    result: Option<&'a str>,
    error: Option<&'a str>,
    min_extra: Option<Cow<'a, str>>,
}

impl<'a> Envelope<'a> {
    fn record(&mut self, key: Cow<'a, str>, value: &'a str) {
        match key.as_ref() {
            "jsonrpc" => self.jsonrpc = Some(value),
            "id" => self.id = Some(value),
            "method" => self.method = Some(value),
            "params" => self.params = Some(value),
            "result" => {
                self.result = Some(value);
                self.note_extra(key);
            }
            "error" => {
                self.error = Some(value);
                self.note_extra(key);
            }
            _ => self.note_extra(key),
        }
    }

    fn note_extra(&mut self, key: Cow<'a, str>) {
        match &self.min_extra {
            Some(current) if current.as_ref() <= key.as_ref() => {}
            _ => self.min_extra = Some(key),
        }
    }

    fn parse(&self, line: &str) -> Result<Parsed, DecodeError> {
        let id = self.id.and_then(request_id);
        if self.method.is_none()
            && let Some(id) = id.clone()
            && let Some(answer) = self.answer(line)
        {
            return Ok(Parsed::Reply { id, answer });
        }
        let Some(method) = self.method else {
            return Err(DecodeError::new(
                ProtocolFailure::InvalidRequest,
                id,
                "a message to the engine has a `method`",
            ));
        };
        let has_id = self.id.is_some();
        let invalid =
            |detail: String| DecodeError::new(ProtocolFailure::InvalidRequest, id.clone(), detail);
        let fields = if has_id {
            REQUEST_FIELDS
        } else {
            NOTIFICATION_FIELDS
        };
        if let Some(unknown) = self.min_extra.as_deref() {
            let error: serde_json::Error = de::Error::unknown_field(unknown, fields);
            return Err(invalid(error.to_string()));
        }
        let Some(jsonrpc) = self.jsonrpc else {
            let error: serde_json::Error = de::Error::missing_field("jsonrpc");
            return Err(invalid(error.to_string()));
        };
        if json_string(jsonrpc).as_deref() != Some("2.0") {
            return Err(invalid("`jsonrpc` is not \"2.0\"".to_owned()));
        }
        let method = match json_string(method) {
            Some(Cow::Borrowed(method)) => Text::At(range_in(line, method)),
            Some(Cow::Owned(method)) => Text::Unescaped(method),
            None => return Err(invalid("`method` is a string".to_owned())),
        };
        let params = self
            .params
            .filter(|params| *params != "null")
            .map(|params| range_in(line, params));
        match (has_id, id) {
            (false, _) => Ok(Parsed::Call {
                id: None,
                method,
                params,
            }),
            (true, Some(id)) => Ok(Parsed::Call {
                id: Some(id),
                method,
                params,
            }),
            (true, None) => Err(DecodeError::new(
                ProtocolFailure::InvalidRequest,
                None,
                "a request's `id` is a whole number or a string",
            )),
        }
    }

    /// The answer a reply carries: where its `result` is, or its `error`,
    /// read as the handler's own `handler_failed` when it names no Error
    /// code.
    fn answer(&self, line: &str) -> Option<Result<Range<usize>, ErrorObject>> {
        if let Some(result) = self.result {
            return Some(Ok(range_in(line, result)));
        }
        let error = self.error?;
        if let Ok(error) = serde_json::from_str::<ErrorObject>(error) {
            return Some(Err(error));
        }
        let (mut message_raw, mut code_raw) = (None, None);
        let _ = parse_object_fields(error, MAX_DEPTH, |key, value| match key.as_ref() {
            "message" => message_raw = Some(value),
            "code" => code_raw = Some(value),
            _ => {}
        });
        let message = message_raw
            .and_then(json_string)
            .map_or_else(|| "the handler failed".to_owned(), Cow::into_owned);
        let code = code_raw
            .and_then(|code| serde_json::from_str::<i64>(code).ok())
            .and_then(|code| i32::try_from(code).ok())
            .unwrap_or(-32000);
        Some(Err(ErrorObject {
            code,
            message,
            data: ErrorData {
                code: "handler_failed".to_owned(),
                retryable: false,
                details: Map::new(),
            },
        }))
    }
}

/// The string a JSON value slice holds: borrowed when it holds no escape.
fn json_string(json: &str) -> Option<Cow<'_, str>> {
    match json
        .strip_prefix('"')
        .and_then(|json| json.strip_suffix('"'))
    {
        Some(inner) if !inner.contains('\\') => Some(Cow::Borrowed(inner)),
        Some(_) => serde_json::from_str::<String>(json).ok().map(Cow::Owned),
        None => None,
    }
}

/// A request's id, when it reads as one: a whole number or a string. A
/// string is read first, as reading one as a number fails only once serde
/// has worded why (issue 3324).
fn request_id(id: &str) -> Option<RequestId> {
    if let Some(text) = json_string(id) {
        return Some(RequestId::Text(text.into_owned()));
    }
    serde_json::from_str::<i64>(id).ok().map(RequestId::Number)
}

/// Where `part`, a slice of `line`, is in it.
fn range_in(line: &str, part: &str) -> Range<usize> {
    let start = (part.as_ptr() as usize) - (line.as_ptr() as usize);
    start..start + part.len()
}

/// What a line's JSON is, its envelope found when it is an object.
enum Shape<'a> {
    /// An object's envelope.
    Object(Envelope<'a>),
    /// An array, which the protocol does not take.
    Batch,
    /// Any other value.
    Scalar,
}

/// Why single-pass envelope scanning rejected a line.
enum ScanError {
    TooDeep,
    Syntax(&'static str),
}

#[derive(Clone, Copy)]
enum Container {
    Array,
    Object,
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while let Some(&b) = bytes.get(*pos) {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            *pos += 1;
        } else {
            break;
        }
    }
}

/// Scans a JSON string starting at `bytes[*pos] == b'"'`, rejecting unescaped
/// control characters and malformed escapes. Returns whether any backslash
/// escape appeared inside the string.
fn scan_string(bytes: &[u8], pos: &mut usize) -> Result<bool, ScanError> {
    if bytes.get(*pos) != Some(&b'"') {
        return Err(ScanError::Syntax("expected a JSON string"));
    }
    *pos += 1;
    let mut escaped = false;
    loop {
        while *pos + 16 <= bytes.len() {
            let chunk = &bytes[*pos..*pos + 16];
            if !chunk.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
                break;
            }
            *pos += 16;
        }
        let &b = bytes
            .get(*pos)
            .ok_or(ScanError::Syntax("EOF while parsing a string"))?;
        if b == b'"' {
            *pos += 1;
            return Ok(escaped);
        }
        if b == b'\\' {
            escaped = true;
            *pos += 1;
            let &esc = bytes
                .get(*pos)
                .ok_or(ScanError::Syntax("EOF while parsing a string escape"))?;
            match esc {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => *pos += 1,
                b'u' => {
                    *pos += 1;
                    let hex = bytes
                        .get(*pos..*pos + 4)
                        .ok_or(ScanError::Syntax("EOF while parsing unicode escape"))?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return Err(ScanError::Syntax("invalid unicode escape"));
                    }
                    *pos += 4;
                }
                _ => return Err(ScanError::Syntax("invalid escape character")),
            }
        } else if b < 0x20 {
            return Err(ScanError::Syntax("control character found in string"));
        } else {
            *pos += 1;
        }
    }
}

/// Scans an RFC 8259 JSON number starting at `*pos`, verifying overflow on
/// long or exponentiated numbers against `serde_json`.
fn scan_number(bytes: &[u8], pos: &mut usize) -> Result<(), ScanError> {
    let start = *pos;
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    match bytes.get(*pos) {
        Some(b'0') => *pos += 1,
        Some(b'1'..=b'9') => {
            *pos += 1;
            while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                *pos += 1;
            }
        }
        _ => return Err(ScanError::Syntax("invalid JSON number")),
    }
    if bytes.get(*pos) == Some(&b'.') {
        *pos += 1;
        if !bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            return Err(ScanError::Syntax("invalid JSON number fraction"));
        }
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
    }
    let mut has_exp = false;
    if matches!(bytes.get(*pos), Some(b'e' | b'E')) {
        has_exp = true;
        *pos += 1;
        if matches!(bytes.get(*pos), Some(b'+' | b'-')) {
            *pos += 1;
        }
        if !bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            return Err(ScanError::Syntax("invalid JSON number exponent"));
        }
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
    }
    if has_exp || (*pos - start) > 20 {
        serde_json::from_slice::<serde::de::IgnoredAny>(&bytes[start..*pos])
            .map_err(|_| ScanError::Syntax("number out of range"))?;
    }
    Ok(())
}

/// Iteratively validates one JSON value starting at `*pos` and nesting depth
/// `start_depth`, rejecting any container nested deeper than `max_depth`.
fn scan_value(
    bytes: &[u8],
    pos: &mut usize,
    start_depth: usize,
    max_depth: usize,
) -> Result<(), ScanError> {
    let mut containers = [Container::Array; MAX_DEPTH];
    let mut depth = start_depth;
    'value: loop {
        skip_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(b'{') => {
                if depth >= max_depth {
                    return Err(ScanError::TooDeep);
                }
                containers[depth] = Container::Object;
                depth += 1;
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b'}') {
                    *pos += 1;
                    depth -= 1;
                } else {
                    scan_string(bytes, pos)?;
                    skip_ws(bytes, pos);
                    if bytes.get(*pos) != Some(&b':') {
                        return Err(ScanError::Syntax("expected `:` after object key"));
                    }
                    *pos += 1;
                    continue 'value;
                }
            }
            Some(b'[') => {
                if depth >= max_depth {
                    return Err(ScanError::TooDeep);
                }
                containers[depth] = Container::Array;
                depth += 1;
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b']') {
                    *pos += 1;
                    depth -= 1;
                } else {
                    continue 'value;
                }
            }
            Some(b'"') => {
                scan_string(bytes, pos)?;
            }
            Some(b't') if bytes.get(*pos..*pos + 4) == Some(b"true") => {
                *pos += 4;
            }
            Some(b'f') if bytes.get(*pos..*pos + 5) == Some(b"false") => {
                *pos += 5;
            }
            Some(b'n') if bytes.get(*pos..*pos + 4) == Some(b"null") => {
                *pos += 4;
            }
            Some(b'-' | b'0'..=b'9') => {
                scan_number(bytes, pos)?;
            }
            _ => return Err(ScanError::Syntax("expected a JSON value")),
        }

        while depth > start_depth {
            skip_ws(bytes, pos);
            match containers[depth - 1] {
                Container::Array => match bytes.get(*pos) {
                    Some(b',') => {
                        *pos += 1;
                        continue 'value;
                    }
                    Some(b']') => {
                        *pos += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `]`")),
                },
                Container::Object => match bytes.get(*pos) {
                    Some(b',') => {
                        *pos += 1;
                        skip_ws(bytes, pos);
                        scan_string(bytes, pos)?;
                        skip_ws(bytes, pos);
                        if bytes.get(*pos) != Some(&b':') {
                            return Err(ScanError::Syntax("expected `:` after object key"));
                        }
                        *pos += 1;
                        continue 'value;
                    }
                    Some(b'}') => {
                        *pos += 1;
                        depth -= 1;
                    }
                    _ => return Err(ScanError::Syntax("expected `,` or `}`")),
                },
            }
        }
        return Ok(());
    }
}

/// Scans a top-level JSON object and invokes `on_field` with each decoded key
/// and raw value slice in one pass.
fn parse_object_fields<'a>(
    line: &'a str,
    max_depth: usize,
    mut on_field: impl FnMut(Cow<'a, str>, &'a str),
) -> Result<(), ScanError> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return Err(ScanError::Syntax("expected a JSON object"));
    }
    if max_depth == 0 {
        return Err(ScanError::TooDeep);
    }
    pos += 1;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
    } else {
        loop {
            let key_start = pos;
            let escaped = scan_string(bytes, &mut pos)?;
            let key_end = pos;
            let key = if escaped {
                let unescaped = serde_json::from_str::<String>(&line[key_start..key_end])
                    .map_err(|_| ScanError::Syntax("invalid escaped object key"))?;
                Cow::Owned(unescaped)
            } else {
                Cow::Borrowed(&line[key_start + 1..key_end - 1])
            };
            skip_ws(bytes, &mut pos);
            if bytes.get(pos) != Some(&b':') {
                return Err(ScanError::Syntax("expected `:` after object key"));
            }
            pos += 1;
            skip_ws(bytes, &mut pos);
            let value_start = pos;
            scan_value(bytes, &mut pos, 1, max_depth)?;
            let value_end = pos;
            on_field(key, &line[value_start..value_end]);
            skip_ws(bytes, &mut pos);
            match bytes.get(pos) {
                Some(b',') => {
                    pos += 1;
                    skip_ws(bytes, &mut pos);
                }
                Some(b'}') => {
                    pos += 1;
                    break;
                }
                _ => return Err(ScanError::Syntax("expected `,` or `}`")),
            }
        }
    }
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err(ScanError::Syntax("trailing characters"));
    }
    Ok(())
}

/// Validates a JSON line in a single pass while enforcing `max_depth` and
/// extracting the top-level JSON-RPC envelope when the value is an object.
fn parse_shape(line: &str, max_depth: usize) -> Result<Shape<'_>, ScanError> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    skip_ws(bytes, &mut pos);
    match bytes.get(pos) {
        Some(b'{') => {
            let mut envelope = Envelope::default();
            parse_object_fields(line, max_depth, |key, value| {
                envelope.record(key, value);
            })?;
            Ok(Shape::Object(envelope))
        }
        Some(b'[') => {
            scan_value(bytes, &mut pos, 0, max_depth)?;
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(Shape::Batch)
        }
        Some(b'"') => {
            let start = pos;
            let escaped = scan_string(bytes, &mut pos)?;
            if escaped {
                serde_json::from_str::<String>(&line[start..pos])
                    .map_err(|_| ScanError::Syntax("invalid escaped scalar string"))?;
            }
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(Shape::Scalar)
        }
        Some(_) => {
            scan_value(bytes, &mut pos, 0, max_depth)?;
            skip_ws(bytes, &mut pos);
            if pos != bytes.len() {
                return Err(ScanError::Syntax("trailing characters"));
            }
            Ok(Shape::Scalar)
        }
        None => Err(ScanError::Syntax("EOF while parsing a value")),
    }
}

/// Whether `line` nests arrays and objects deeper than `limit`, outside its
/// strings. Used only on cold parse/UTF-8 error paths to preserve
/// `MessageTooDeep` error precedence on malformed input.
fn nesting_exceeds(line: &[u8], limit: usize) -> bool {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(&byte) = line.get(at) {
        at += 1;
        match byte {
            b'"' => match string_end(line, at) {
                Some(end) => at = end,
                None => return false,
            },
            b'[' | b'{' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Where the string whose text starts at `at` of `line` ends, just past
/// its closing quote, found a word at a time; none when it never ends.
fn string_end(line: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let found = memchr::memchr2(b'"', b'\\', line.get(at..)?)?;
        let byte = line.get(at + found).copied();
        at += found + 1;
        if byte == Some(b'"') {
            return Some(at);
        }
        // An escape: the byte after it is the string's own.
        at += 1;
    }
}

/// What a decoded message says, as the fuzz target compares it: its id,
/// method and the JSON text of its params, result or error, each under the
/// member that carries it.
#[derive(Debug, PartialEq)]
struct Said {
    id: Option<RequestId>,
    method: Option<String>,
    member: Option<(&'static str, String)>,
}

impl Said {
    fn of(message: &Incoming) -> Self {
        let params = |call: &Call| call.params().map(|json| ("params", json.to_owned()));
        match message {
            Incoming::Request { id, call } => Self {
                id: Some(id.clone()),
                method: Some(call.method().to_owned()),
                member: params(call),
            },
            Incoming::Notification(call) => Self {
                id: None,
                method: Some(call.method().to_owned()),
                member: params(call),
            },
            Incoming::Reply { id, answer } => Self {
                id: Some(id.clone()),
                method: None,
                member: Some(match answer {
                    Ok(result) => ("result", result.json().to_owned()),
                    Err(error) => (
                        "error",
                        serde_json::to_string(error).expect("invariant: an error object encodes"),
                    ),
                }),
            },
        }
    }

    /// The line that says it again.
    fn line(&self) -> Vec<u8> {
        let mut line = br#"{"jsonrpc":"2.0""#.to_vec();
        if let Some(id) = &self.id {
            line.extend_from_slice(b",\"id\":");
            serde_json::to_writer(&mut line, id).expect("invariant: an id encodes");
        }
        if let Some(method) = &self.method {
            line.extend_from_slice(b",\"method\":");
            serde_json::to_writer(&mut line, method).expect("invariant: a method encodes");
        }
        if let Some((name, json)) = &self.member {
            line.extend_from_slice(format!(",\"{name}\":").as_bytes());
            line.extend_from_slice(json.as_bytes());
        }
        line.push(b'}');
        line
    }
}

/// The fuzz target's body (ADR 0067): frames `data` in two chunks under a
/// small limit and decodes each line; a decoded message must encode and
/// decode back to what it says. It panics only on a bug.
pub fn fuzz_framing(data: &[u8]) {
    let mut framer = Framer::new(4096);
    let mut lines = Vec::new();
    let split = data
        .first()
        .map_or(0, |first| usize::from(*first) % (data.len() + 1));
    framer.feed(&data[..split], &mut lines);
    framer.feed(&data[split..], &mut lines);
    lines.extend(framer.finish());
    for frame in lines {
        let Frame::Line(line) = frame else {
            continue;
        };
        assert!(line.len() <= 4096, "a line longer than the framer's limit");
        let Ok(message) = decode(line) else {
            continue;
        };
        let said = Said::of(&message);
        let again = decode(said.line()).map(|message| Said::of(&message));
        assert_eq!(again, Ok(said), "a decoded message reads back as itself");
    }
}

#[cfg(test)]
mod tests;
