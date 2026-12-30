//! What dispatch takes of a request's params before its handler runs: the
//! Trace context their `_meta` holds and the Run ID and Session ID the
//! request's span records (ADRs 0077 and 0132), and the page a page call
//! names, which its guard reads. The read into the handler's type notes
//! them in its own pass ([`Params::read`](super::Params::read)); a request
//! whose params no read went through whole, as one its handler refuses,
//! has them read here, where they are.

use std::fmt;

use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::{META, ProtocolFailure, RequestMeta, TraceContext};
use serde::Deserialize as _;
use serde::de::value::BorrowedStrDeserializer;
use serde::de::{
    self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Unexpected, Visitor,
};
use serde_json::value::RawValue;

use crate::call_error::CallError;
use crate::trace;
use crate::wire::{Key, KeySeed, skip_json_ws, string_stop_mask_exact};

/// The members a request's `_meta` may carry, matching [`RequestMeta`].
const META_FIELDS: &[&str] = &[
    "traceparent",
    "tracestate",
    "raw",
    "form",
    "acting_for_model",
];

/// What dispatch takes of a request's params.
#[derive(Debug, Default)]
pub(crate) struct Preamble<'a> {
    /// The Trace context of their `_meta`.
    pub(crate) meta: Option<TraceContext>,
    /// Whether their `_meta` marks the call raw (ADR 0099): made through
    /// its SDK's raw `call`, which the Run trace records.
    pub(crate) raw: bool,
    /// Optional per-call naming form override from `_meta.form` (ADR 0099).
    pub(crate) form: Option<Form>,
    /// Whether `_meta.acting_for_model` restricts this call to model
    /// permissions on a shared SDK Connection (ADR 0092).
    pub(crate) acting_for_model: bool,
    /// Their Run ID and Session ID.
    pub(crate) ids: trace::Ids<'a>,
}

/// How `Strict` reads a top-level `_meta` member during a params pass.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MetaMode {
    /// Single-pass [`MetaSeed`] (hot path).
    #[default]
    Direct,
    /// [`MetaSeed`] returned a `serde_json::Error`; retry with [`Self::Raw`].
    NeedsRawFallback,
    /// Cold baseline `&RawValue`-buffering pass.
    Raw,
}

/// Kind of secondary handle ID captured during a single-pass params decode
/// when an operation names no `run_id`, `session_id`, or `page_id` directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallTargetKind {
    Route,
    Dialog,
    CdpSession,
    CdpEndpoint,
    FileChooser,
    Download,
}

impl CallTargetKind {
    /// Borrows this target kind paired with `id` as a [`crate::composition::CallTarget`].
    pub(crate) const fn with_id(self, id: &str) -> crate::composition::CallTarget<'_> {
        match self {
            Self::Route => crate::composition::CallTarget::Route(id),
            Self::Dialog => crate::composition::CallTarget::Dialog(id),
            Self::CdpSession => crate::composition::CallTarget::CdpSession(id),
            Self::CdpEndpoint => crate::composition::CallTarget::CdpEndpoint(id),
            Self::FileChooser => crate::composition::CallTarget::FileChooser(id),
            Self::Download => crate::composition::CallTarget::Download(id),
        }
    }
}

/// What a pass through a request's params notes where it is, each the
/// last of its name: what dispatch takes of them and the page they name.
#[derive(Default)]
pub(super) struct Noted<'a> {
    /// What dispatch takes of them.
    pub(super) found: Found<'a>,
    /// The page they name themselves, their `page_id`, not read yet.
    pub(super) page: Option<&'a RawValue>,
    /// The page their locator names, its `page_id`, not read yet.
    pub(super) located: Option<&'a RawValue>,
    /// Secondary target handle ID (`route_id`, `dialog_id`, `cdp_session_id`,
    /// `cdp_endpoint_id`, `file_chooser_id`, `download_id`), not read yet.
    pub(super) target: Option<(CallTargetKind, &'a RawValue)>,
    /// How `_meta` is read in this pass and whether a cold raw retry is needed.
    pub(super) meta_mode: MetaMode,
}

impl<'a> Noted<'a> {
    /// A pass configured for the cold baseline `&RawValue`-buffering fallback.
    pub(super) fn raw_meta() -> Self {
        Self {
            meta_mode: MetaMode::Raw,
            ..Self::default()
        }
    }

    /// The page they name: their own `page_id` when it is a string, else
    /// their locator's.
    pub(super) fn page(&self) -> Option<&'a RawValue> {
        self.page
            .filter(|page| page.get().starts_with('"'))
            .or(self.located)
    }
}

/// What a pass through a request's params captured for its `_meta` member.
pub(super) enum FoundMeta<'a> {
    /// Parsed directly in the single params pass.
    Parsed(RequestMeta),
    /// Semantic `_meta` refusal produced in the single params pass.
    Refused(CallError),
    /// Buffered raw JSON slice from the cold baseline fallback pass.
    Raw(&'a RawValue),
}

impl FoundMeta<'_> {
    pub(super) fn from_parsed(result: Result<RequestMeta, CallError>) -> Self {
        match result {
            Ok(meta) => Self::Parsed(meta),
            Err(error) => Self::Refused(error),
        }
    }
}

/// The members of a request's params dispatch takes, where they are.
#[derive(Default)]
pub(super) struct Found<'a> {
    /// Their `_meta`, parsed once in the params pass or buffered raw on fallback.
    pub(super) meta: Option<FoundMeta<'a>>,
    /// Their Run ID and Session ID.
    pub(super) ids: trace::Ids<'a>,
    /// Whether the pass that found them went through every member of the
    /// params to their end: a read that skips them finds nothing.
    pub(super) whole: bool,
}

impl<'a> Found<'a> {
    /// What dispatch takes of them: no Trace context when they hold no
    /// `_meta`.
    ///
    /// # Errors
    ///
    /// `invalid_params` when their `_meta` holds a key other than
    /// `traceparent`, `tracestate`, `raw`, `form` and `acting_for_model`, or a
    /// value of another type.
    pub(super) fn checked(self) -> Result<Preamble<'a>, CallError> {
        let meta = match self.meta {
            Some(FoundMeta::Parsed(meta)) => Some(meta),
            Some(FoundMeta::Refused(error)) => return Err(error),
            Some(FoundMeta::Raw(raw)) => Some(request_meta(raw)?),
            None => None,
        };
        let (meta, raw, form, acting_for_model) = match meta {
            Some(meta) => {
                let raw = meta.raw;
                let form = meta.form;
                let acting_for_model = meta.acting_for_model;
                (Some(meta.trace_context()), raw, form, acting_for_model)
            }
            None => (None, false, None, false),
        };
        Ok(Preamble {
            meta,
            raw,
            form,
            acting_for_model,
            ids: self.ids,
        })
    }
}

/// Cold baseline `_meta` parser used only when the single-pass [`MetaSeed`]
/// hits a `serde_json::Error` (such as a lone UTF-16 surrogate, an
/// out-of-range float, or a non-string/externally-tagged `form` value).
#[cold]
#[inline(never)]
fn request_meta(meta: &RawValue) -> Result<RequestMeta, CallError> {
    // serde would read a struct from an array too, which the schema refuses.
    if !meta.get().starts_with('{') {
        return Err(refused("it is no object"));
    }
    serde_json::from_str(meta.get()).map_err(|error| refused(&without_position(&error)))
}

/// Fast-path parser for plain, unescaped `_meta`-only params objects such as
/// `{"_meta":{"traceparent":"...","tracestate":"..."}}`. Returns `None` on
/// escapes, `form`, unknown/duplicate keys, extra top-level members, or any
/// malformed syntax so the caller falls back to `Strict` + [`MetaSeed`] with
/// 100% identical error reporting and last-member-wins semantics.
pub(super) fn parse_simple_meta_only(json: &str) -> Option<RequestMeta> {
    let bytes = json.as_bytes();
    if bytes.len() > 1024 {
        return None;
    }
    let mut i = skip_json_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_json_ws(bytes, i + 1);
    if !bytes.get(i..)?.starts_with(b"\"_meta\"") {
        return None;
    }
    i = skip_json_ws(bytes, i + 7);
    if bytes.get(i) != Some(&b':') {
        return None;
    }
    i = skip_json_ws(bytes, i + 1);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_json_ws(bytes, i + 1);

    let mut traceparent: Option<Option<&str>> = None;
    let mut tracestate: Option<Option<&str>> = None;
    let mut raw: Option<bool> = None;
    let mut acting_for_model: Option<bool> = None;

    if bytes.get(i) == Some(&b'}') {
        i += 1;
    } else {
        loop {
            let (ks, ke) = scan_plain_str(bytes, i)?;
            let key = &bytes[ks..ke];
            i = skip_json_ws(bytes, ke + 1);
            if bytes.get(i) != Some(&b':') {
                return None;
            }
            i = skip_json_ws(bytes, i + 1);
            match key {
                b"traceparent" => {
                    if traceparent.is_some() {
                        return None;
                    }
                    let (value, next) = parse_opt_plain_str(json, bytes, i)?;
                    traceparent = Some(value);
                    i = next;
                }
                b"tracestate" => {
                    if tracestate.is_some() {
                        return None;
                    }
                    let (value, next) = parse_opt_plain_str(json, bytes, i)?;
                    tracestate = Some(value);
                    i = next;
                }
                b"raw" => {
                    if raw.is_some() {
                        return None;
                    }
                    let (value, next) = parse_json_bool(bytes, i)?;
                    raw = Some(value);
                    i = next;
                }
                b"acting_for_model" => {
                    if acting_for_model.is_some() {
                        return None;
                    }
                    let (value, next) = parse_json_bool(bytes, i)?;
                    acting_for_model = Some(value);
                    i = next;
                }
                _ => return None,
            }
            i = skip_json_ws(bytes, i);
            match bytes.get(i) {
                Some(b',') => i = skip_json_ws(bytes, i + 1),
                Some(b'}') => {
                    i += 1;
                    break;
                }
                _ => return None,
            }
        }
    }

    i = skip_json_ws(bytes, i);
    if bytes.get(i) != Some(&b'}') {
        return None;
    }
    if skip_json_ws(bytes, i + 1) != bytes.len() {
        return None;
    }

    Some(RequestMeta {
        traceparent: traceparent.flatten().map(str::to_owned),
        tracestate: tracestate.flatten().map(str::to_owned),
        raw: raw.unwrap_or(false),
        form: None,
        acting_for_model: acting_for_model.unwrap_or(false),
    })
}

/// Scans an unescaped JSON string starting at `bytes[pos] == b'"'`, returning
/// `(inner_start, closing_quote_pos)`. Returns `None` on escapes, control
/// bytes, or EOF.
#[inline]
fn scan_plain_str(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    let (&b'"', mut rest) = bytes.get(pos..).and_then(<[u8]>::split_first)? else {
        return None;
    };
    let start = pos + 1;
    let total = bytes.len();
    while let Some((&chunk, next)) = rest.split_first_chunk::<8>() {
        let mask = string_stop_mask_exact(u64::from_le_bytes(chunk));
        if mask != 0 {
            let offset = ((mask.trailing_zeros() >> 3) as usize) & 7;
            if chunk[offset] == b'"' {
                return Some((start, total - rest.len() + offset));
            }
            return None;
        }
        rest = next;
    }
    let mut i = total - rest.len();
    while let Some(&b) = bytes.get(i) {
        if b == b'"' {
            return Some((start, i));
        }
        if b < 0x20 || b == b'\\' {
            return None;
        }
        i += 1;
    }
    None
}

#[inline]
fn parse_opt_plain_str<'a>(
    json: &'a str,
    bytes: &[u8],
    pos: usize,
) -> Option<(Option<&'a str>, usize)> {
    match bytes.get(pos) {
        Some(b'"') => {
            let (start, end) = scan_plain_str(bytes, pos)?;
            Some((Some(&json[start..end]), end + 1))
        }
        Some(b'n') if bytes.get(pos..)?.starts_with(b"null") => Some((None, pos + 4)),
        _ => None,
    }
}

#[inline]
fn parse_json_bool(bytes: &[u8], pos: usize) -> Option<(bool, usize)> {
    let rest = bytes.get(pos..)?;
    if rest.starts_with(b"true") {
        Some((true, pos + 4))
    } else if rest.starts_with(b"false") {
        Some((false, pos + 5))
    } else {
        None
    }
}

/// Parses a request's `_meta` directly in one pass without buffering through
/// `&RawValue`, returning `Ok(Err(CallError))` for semantic `_meta` refusals
/// while draining any malformed nested containers so the outer params
/// deserializer stays synchronized and refusal order stays unchanged.
pub(super) struct MetaSeed;

impl<'de> DeserializeSeed<'de> for MetaSeed {
    type Value = Result<RequestMeta, CallError>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(MetaVisitor)
    }
}

struct MetaVisitor;

impl<'de> Visitor<'de> for MetaVisitor {
    type Value = Result<RequestMeta, CallError>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a `_meta` object")
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_u64<E: de::Error>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_i128<E: de::Error>(self, _value: i128) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_u128<E: de::Error>(self, _value: u128) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Err(refused("it is no object")))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq)?;
        Ok(Err(refused("it is no object")))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut traceparent: Option<Option<String>> = None;
        let mut tracestate: Option<Option<String>> = None;
        let mut raw: Option<bool> = None;
        let mut form: Option<Option<Form>> = None;
        let mut acting_for_model: Option<bool> = None;
        let mut first_error: Option<CallError> = None;

        while let Some(Key(key)) = map.next_key_seed(KeySeed)? {
            if first_error.is_some() {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            match key.as_ref() {
                "traceparent" => {
                    read_meta_field(
                        &mut map,
                        &mut traceparent,
                        "traceparent",
                        OptStringSeed,
                        &mut first_error,
                    )?;
                }
                "tracestate" => {
                    read_meta_field(
                        &mut map,
                        &mut tracestate,
                        "tracestate",
                        OptStringSeed,
                        &mut first_error,
                    )?;
                }
                "raw" => {
                    read_meta_field(&mut map, &mut raw, "raw", BoolSeed, &mut first_error)?;
                }
                "form" => {
                    read_meta_field(&mut map, &mut form, "form", OptFormSeed, &mut first_error)?;
                }
                "acting_for_model" => {
                    read_meta_field(
                        &mut map,
                        &mut acting_for_model,
                        "acting_for_model",
                        BoolSeed,
                        &mut first_error,
                    )?;
                }
                unknown => {
                    map.next_value::<IgnoredAny>()?;
                    first_error = Some(refused_unknown(unknown));
                }
            }
        }

        if let Some(error) = first_error {
            return Ok(Err(error));
        }

        Ok(Ok(RequestMeta {
            traceparent: traceparent.flatten(),
            tracestate: tracestate.flatten(),
            raw: raw.unwrap_or(false),
            form: form.flatten(),
            acting_for_model: acting_for_model.unwrap_or(false),
        }))
    }
}

#[inline]
fn read_meta_field<'de, A, S, T>(
    map: &mut A,
    slot: &mut Option<T>,
    field: &'static str,
    seed: S,
    first_error: &mut Option<CallError>,
) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
    S: DeserializeSeed<'de, Value = Result<T, String>>,
{
    if slot.is_some() {
        map.next_value::<IgnoredAny>()?;
        *first_error = Some(refused_duplicate(field));
        return Ok(());
    }
    match map.next_value_seed(seed)? {
        Ok(value) => *slot = Some(value),
        Err(error) => *first_error = Some(refused(&error)),
    }
    Ok(())
}

macro_rules! reject_non_matching_json {
    ($expected:expr) => {
        fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(Err(invalid_type(Unexpected::Signed(value), $expected)))
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(Err(invalid_type(Unexpected::Unsigned(value), $expected)))
        }

        fn visit_i128<E: de::Error>(self, _value: i128) -> Result<Self::Value, E> {
            Ok(Err(invalid_type(Unexpected::Other("integer"), $expected)))
        }

        fn visit_u128<E: de::Error>(self, _value: u128) -> Result<Self::Value, E> {
            Ok(Err(invalid_type(Unexpected::Other("integer"), $expected)))
        }

        fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
            Ok(Err(invalid_type(Unexpected::Float(value), $expected)))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            drain_seq(seq)?;
            Ok(Err(invalid_type(Unexpected::Seq, $expected)))
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            drain_map(map)?;
            Ok(Err(invalid_type(Unexpected::Map, $expected)))
        }
    };
}

struct OptStringSeed;

impl<'de> DeserializeSeed<'de> for OptStringSeed {
    type Value = Result<Option<String>, String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(OptStringVisitor)
    }
}

struct OptStringVisitor;

impl<'de> Visitor<'de> for OptStringVisitor {
    type Value = Result<Option<String>, String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string or null")
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Ok(Some(value.to_owned())))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Ok(Some(value.to_owned())))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Ok(Some(value)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Ok(None))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Ok(None))
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Err(invalid_type(Unexpected::Bool(value), "a string")))
    }

    reject_non_matching_json!("a string");
}

struct BoolSeed;

impl<'de> DeserializeSeed<'de> for BoolSeed {
    type Value = Result<bool, String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(BoolVisitor)
    }
}

struct BoolVisitor;

impl<'de> Visitor<'de> for BoolVisitor {
    type Value = Result<bool, String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a boolean")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Ok(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Err(invalid_type(Unexpected::Str(value), "a boolean")))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Err(invalid_type(Unexpected::Other("null"), "a boolean")))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Err(invalid_type(Unexpected::Other("null"), "a boolean")))
    }

    reject_non_matching_json!("a boolean");
}

struct OptFormSeed;

impl<'de> DeserializeSeed<'de> for OptFormSeed {
    type Value = Result<Option<Form>, String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(OptFormVisitor)
    }
}

/// Fast-path visitor for `_meta.form`: handles strings and `null` directly in
/// one pass, and delegates every other JSON token (numbers, booleans, arrays,
/// or externally-tagged objects like `{"tool": null}`) via default `Visitor`
/// error return so `Strict` falls back to the cold baseline `request_meta`
/// (`serde_json::from_str::<RequestMeta>`) for 100% verbatim acceptance and
/// error wording.
struct OptFormVisitor;

impl Visitor<'_> for OptFormVisitor {
    type Value = Result<Option<Form>, String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a naming form string or null")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        match Form::deserialize(BorrowedStrDeserializer::<serde_json::Error>::new(value)) {
            Ok(form) => Ok(Ok(Some(form))),
            Err(error) => Ok(Err(without_position(&error))),
        }
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Ok(None))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Ok(None))
    }
}

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

fn refused(error: &str) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "`{META}` is an object of `traceparent` and `tracestate`, each a string, and `raw`, a boolean: {error}"
        ),
    )
}

fn invalid_type(unexpected: Unexpected<'_>, expected: &str) -> String {
    let error: serde_json::Error = de::Error::invalid_type(unexpected, &expected);
    error.to_string()
}

fn refused_unknown(field: &str) -> CallError {
    let error: serde_json::Error = de::Error::unknown_field(field, META_FIELDS);
    refused(&error.to_string())
}

fn refused_duplicate(field: &'static str) -> CallError {
    let error: serde_json::Error = de::Error::duplicate_field(field);
    refused(&error.to_string())
}

/// What `error` says, without where in the params it is: the params are
/// read as one value, as the wire's error has always told it.
pub(crate) fn without_position(error: &serde_json::Error) -> String {
    let text = error.to_string();
    let position = format!(" at line {} column {}", error.line(), error.column());
    match text.strip_suffix(&position) {
        Some(text) if error.line() > 0 => text.to_owned(),
        _ => text,
    }
}
