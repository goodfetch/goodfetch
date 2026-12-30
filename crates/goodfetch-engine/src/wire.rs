//! The bytes of the messages a Connection carries, which the composition's
//! handlers, the Client, the log and the protocol server share: each line
//! the engine sends, encoded once from its values where they are, and each
//! value a Client sent, read from the line it came on (ADR 0140's E1).
//! It imports no module of the engine's, so each of them may import it.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use goodfetch_protocol::jsonrpc::{ErrorObject, ErrorResponse, RequestId, Version};
use serde::de::{self, DeserializeOwned, DeserializeSeed, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// How a [`Line`] was produced and whether the Connection's writer should count
/// it as an encode and pass it through `Masks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineKind {
    /// Encoded for this message; count encode and apply `Masks`.
    Encoded,
    /// Copies bytes encoded earlier (e.g. `$/events`); apply `Masks`, no encode count.
    Copying,
    /// Already masked or binary frame payload (relayed Live view channel);
    /// write as-is without double-scanning JPEG frames.
    PreMasked,
}

/// One line a Connection sends, and whether its bytes are its message's
/// one encode, which its writer counts (ADR 0140's E1): a `$/events` batch
/// only copies the events it carries, each encoded once as it was
/// published and counted there.
#[derive(Debug)]
pub(crate) struct Line {
    pub(crate) bytes: Vec<u8>,
    kind: LineKind,
}

impl Line {
    /// A line whose bytes copy values encoded and counted before.
    pub(crate) fn copying(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            kind: LineKind::Copying,
        }
    }

    /// A line already masked at its producer (such as a relayed Live view
    /// channel's message or JPEG frame).
    pub(crate) fn pre_masked(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            kind: LineKind::PreMasked,
        }
    }

    /// Whether its bytes are its message's encode.
    pub(crate) fn encoded(&self) -> bool {
        self.kind == LineKind::Encoded
    }

    /// Whether the Connection's writer should pass its bytes through `Masks`.
    pub(crate) fn needs_masking(&self) -> bool {
        self.kind != LineKind::PreMasked
    }
}

impl From<Vec<u8>> for Line {
    /// A line encoded for its message.
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            kind: LineKind::Encoded,
        }
    }
}

/// The line of the notification `method` with `params`, encoded once.
pub fn notification_line(method: &str, params: &impl Serialize) -> Vec<u8> {
    line(&Outgoing {
        jsonrpc: Version,
        method,
        params,
    })
}

/// The line of the notification `method` with `params`, encoded once into a
/// buffer that starts with room for `capacity` bytes, or the error of params
/// that do not encode.
pub(crate) fn try_notification_line(
    method: &str,
    params: &impl Serialize,
    capacity: usize,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = Vec::with_capacity(capacity);
    serde_json::to_writer(
        &mut line,
        &Outgoing {
            jsonrpc: Version,
            method,
            params,
        },
    )?;
    line.push(b'\n');
    Ok(line)
}

/// A notification the engine sends, its params encoded where they are.
#[derive(Serialize)]
struct Outgoing<'a, P> {
    jsonrpc: Version,
    method: &'a str,
    params: &'a P,
}

/// Writes `value` in base 10 directly into `out` without `fmt::Display`
/// overhead.
#[inline]
fn write_i64(out: &mut Vec<u8>, value: i64) {
    let mut digits = [0_u8; 20];
    let mut cursor = digits.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (magnitude % 10).to_le_bytes()[0];
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&digits[cursor..]);
}

/// Writes a JSON-RPC [`RequestId`] directly into `out`, matching `serde_json`.
#[inline]
fn write_request_id(out: &mut Vec<u8>, id: &RequestId) -> Result<(), serde_json::Error> {
    match id {
        RequestId::Number(number) => {
            write_i64(out, *number);
            Ok(())
        }
        RequestId::Text(text) => serde_json::to_writer(out, text),
    }
}

/// The line of the handler request `method` with `params`, sent under `id`: a
/// function of its own, never inlined in the build `xtask counts` reads under
/// Callgrind (`--cfg goodfetch_callgrind_names`), so that the run can name it
/// in `E1.handled_page_wire_share` (ADR 0140).
#[cfg_attr(goodfetch_callgrind_names, inline(never))]
pub fn request_line(
    id: &RequestId,
    method: &str,
    params: &impl Serialize,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = Vec::with_capacity(128);
    line.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    write_request_id(&mut line, id)?;
    line.extend_from_slice(br#","method":"#);
    serde_json::to_writer(&mut line, method)?;
    line.extend_from_slice(br#","params":"#);
    serde_json::to_writer(&mut line, params)?;
    line.extend_from_slice(b"}\n");
    Ok(line)
}

/// The line of the success of the request `id`, its `result` encoded straight
/// into it: a function of its own, never inlined in the build `xtask counts`
/// reads under Callgrind (`--cfg goodfetch_callgrind_names`), so that the run
/// can name it in `E1.handled_page_wire_share` (ADR 0140).
#[cfg_attr(goodfetch_callgrind_names, inline(never))]
pub fn success_line(id: &RequestId, result: &impl Serialize) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = Vec::with_capacity(128);
    line.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    write_request_id(&mut line, id)?;
    line.extend_from_slice(br#","result":"#);
    serde_json::to_writer(&mut line, result)?;
    line.extend_from_slice(b"}\n");
    Ok(line)
}

/// The line of a failure, `error` answering the request `id`, or a message
/// whose id could not be read.
pub(crate) fn failure_line(id: Option<RequestId>, error: ErrorObject) -> Vec<u8> {
    line(&ErrorResponse {
        jsonrpc: Version,
        id,
        error,
    })
}

/// The line of `message`, a message of JSON values.
pub fn line(message: &impl Serialize) -> Vec<u8> {
    let mut line =
        serde_json::to_vec(message).expect("invariant: a message of JSON values always encodes");
    line.push(b'\n');
    line
}

/// A JSON value a Client sent, kept in the line it came on and read from
/// there: an input notification's params, or a reply's result.
#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    line: String,
    range: Range<usize>,
}

impl Received {
    /// The value at `range` in `line`.
    pub(crate) fn new(line: String, range: Range<usize>) -> Self {
        Self { line, range }
    }

    /// The value whose JSON text is `json`: what an implementation called
    /// in process answers, which no line carried.
    #[must_use]
    pub fn of_json(json: String) -> Self {
        let range = 0..json.len();
        Self::new(json, range)
    }

    /// Its JSON text.
    pub fn json(&self) -> &str {
        &self.line[self.range.clone()]
    }

    /// It, read as `T`: a function of its own, never inlined in the build
    /// `xtask counts` reads under Callgrind
    /// (`--cfg goodfetch_callgrind_names`), so that the run can name it in
    /// `E1.handled_page_wire_share` (ADR 0140).
    ///
    /// # Errors
    ///
    /// When it is no `T`.
    #[cfg_attr(goodfetch_callgrind_names, inline(never))]
    pub fn read<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_str(self.json())
    }
}

/// Exact 8-byte SWAR stop mask setting bit 7 only on JSON string stop bytes:
/// unescaped control bytes (`< 0x20`), `"` (`0x22`), or `\` (`0x5C`). Shared
/// between framing and `_meta` fast-path string scanning so strings containing
/// spaces or `!` still advance 8 bytes at a time.
#[inline(always)]
pub(crate) const fn string_stop_mask_exact(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    const CTRL: u64 = 0x2020_2020_2020_2020;
    const QUOTE: u64 = 0x2222_2222_2222_2222;
    const SLASH: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    let ctrl = word.wrapping_sub(CTRL) & !word;
    let quote_xor = word ^ QUOTE;
    let quote = quote_xor.wrapping_sub(ONES) & !quote_xor;
    let slash_xor = word ^ SLASH;
    let slash = slash_xor.wrapping_sub(ONES) & !slash_xor;
    (ctrl | quote | slash) & HIGHS
}

/// Skip only the four JSON whitespace bytes. Other controls must reach the parser.
#[inline]
pub(crate) fn skip_json_ws(bytes: &[u8], mut i: usize) -> usize {
    if bytes.get(i).is_none_or(|&b| b > b' ') {
        return i;
    }
    while let Some(&b) = bytes.get(i) {
        if b > b' ' || !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            break;
        }
        i += 1;
    }
    i
}

/// Read a string from an already scanned JSON value, borrowing unescaped text.
pub(crate) fn json_string(json: &str) -> Option<Cow<'_, str>> {
    match json
        .strip_prefix('"')
        .and_then(|json| json.strip_suffix('"'))
    {
        Some(inner) if !inner.contains('\\') => Some(Cow::Borrowed(inner)),
        Some(_) => serde_json::from_str::<String>(json).ok().map(Cow::Owned),
        None => None,
    }
}

/// An object's key, where it is when it holds no escape.
pub(crate) struct Key<'a>(pub(crate) Cow<'a, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(KeySeed)
    }
}

/// Reads a key, borrowed from the line when it can be.
pub(crate) struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = Key<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeySeed {
    type Value = Key<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a key")
    }

    fn visit_borrowed_str<E: de::Error>(self, key: &'de str) -> Result<Self::Value, E> {
        Ok(Key(Cow::Borrowed(key)))
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        Ok(Key(Cow::Owned(key.to_owned())))
    }

    fn visit_string<E: de::Error>(self, key: String) -> Result<Self::Value, E> {
        Ok(Key(Cow::Owned(key)))
    }
}

#[cfg(test)]
mod tests;
