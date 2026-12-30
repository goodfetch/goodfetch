//! A call's params, read straight from where they are in the line they came
//! on into the type the handler takes (ADR 0140's E1), as the schema bundle
//! gives them (ADR 0038): every struct and map, the params' own and each one
//! inside them, reads only from a JSON object. Serde's derived structs also
//! read from an array, by position, which the schema's `type: object`
//! refuses; read through [`Params::read`], that is `invalid_params`. The
//! params' `_meta`, the Trace context the RPC layer takes (ADR 0132), is no
//! member of any params type, and the read skips it. The same pass notes
//! what dispatch takes of them and the page a page call names, for the
//! call's guard. Each read is a decode of the request's params and counts
//! as one (`E1.decodes`).

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::{META, ProtocolFailure};
use serde::de::value::BorrowedStrDeserializer;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, IgnoredAny,
    IntoDeserializer, MapAccess, SeqAccess, VariantAccess, Visitor,
};

use serde_json::value::RawValue;

use crate::call_error::CallError;
use crate::trace::ID_FIELDS;
use crate::wire::{Key, KeySeed, json_string};

mod preamble;

pub(crate) use preamble::{CallTargetKind, Preamble, without_position};
use preamble::{Found, FoundMeta, MetaMode, MetaSeed, Noted, parse_simple_meta_only};

/// Per-call metadata fields applied to [`CallContext`](super::CallContext)
/// before guards and handlers run, read without any second decode (E1).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CallMeta {
    /// Whether `_meta.acting_for_model` restricts this call to model
    /// permissions on a shared SDK Connection (ADR 0092).
    pub(crate) acting_for_model: bool,
    /// Optional per-call naming form override from `_meta.form` (ADR 0099).
    pub(crate) form: Option<Form>,
}

/// A request's params as they arrived, held by dispatch while the call
/// starts: their JSON text, where it is in the line that carried them, `{}`
/// for a request that sent none, the Counted work each decode of them
/// counts on, and what the read into their handler's type found of what
/// dispatch takes of them and of the page they name.
pub(crate) struct Arrived<'a> {
    json: &'a str,
    work: &'a CountedWork,
    /// What a whole read of them found, until dispatch checks it.
    found: Cell<Option<Found<'a>>>,
    /// What dispatch takes of them, once checked.
    preamble: Cell<Option<Preamble<'a>>>,
    /// Per-call metadata extracted once in `check()` for `CallContext`.
    call_meta: Cell<CallMeta>,
    /// The page they name, as it is written in them, once checked.
    page: Cell<Option<&'a RawValue>>,
    /// Secondary target handle ID captured during the single params pass.
    target: Cell<Option<(CallTargetKind, &'a RawValue)>>,
}

impl<'a> Arrived<'a> {
    /// The params whose JSON text is `json`, or those of a request that
    /// sent none, their decodes counted on `work`.
    pub(crate) fn new(json: Option<&'a str>, work: &'a CountedWork) -> Self {
        Self {
            json: json.unwrap_or("{}"),
            work,
            // No params hold nothing for dispatch, whoever reads them.
            found: Cell::new(json.is_none().then(Found::default)),
            preamble: Cell::new(None),
            call_meta: Cell::new(CallMeta::default()),
            page: Cell::new(None),
            target: Cell::new(None),
        }
    }

    /// They, as a guard and a handler read them.
    pub(crate) fn params(&'a self) -> Params<'a> {
        Params(self)
    }

    /// What dispatch takes of them: what the read into their handler's
    /// type found in its pass, or, when no read went through them, as when
    /// their handler refused them, a read of its own, which counts one
    /// decode.
    ///
    /// # Errors
    ///
    /// `invalid_params` when their `_meta` holds a key other than
    /// `traceparent`, `tracestate` and `raw`, or a value of another type.
    pub(crate) fn preamble(&self) -> Result<Preamble<'a>, CallError> {
        self.check()?;
        Ok(self.preamble.take().unwrap_or_default())
    }

    /// Returns the page ID captured during the single-pass params/preamble read
    /// without triggering a second decode (`E1.decodes == 1`). Must be called
    /// after [`Self::preamble`].
    pub(crate) fn cached_page(&self) -> Option<Cow<'a, str>> {
        let page = self.page.get()?;
        json_string(page.get())
    }

    /// Returns any secondary target handle ID (`route_id`, `dialog_id`,
    /// `cdp_session_id`, `cdp_endpoint_id`, or `file_chooser_id`) captured
    /// during the single-pass params/preamble read (`E1.decodes == 1`). Must
    /// be called after [`Self::preamble`].
    pub(crate) fn cached_target(&self) -> Option<(CallTargetKind, Cow<'a, str>)> {
        let (kind, raw) = self.target.get()?;
        Some((kind, json_string(raw.get())?))
    }

    /// Checks what dispatch takes of them, once, and keeps the page they
    /// name: their own `page_id`, else their locator's.
    fn check(&self) -> Result<(), CallError> {
        let checked = self.preamble.take();
        if checked.is_none() {
            let found = self.found.take().unwrap_or_else(|| {
                self.work.count(Row::MessageDecodes);
                let noted = scan_noted(self.json);
                self.page.set(noted.page());
                self.target.set(noted.target);
                noted.found
            });
            let preamble = found.checked()?;
            self.call_meta.set(CallMeta {
                acting_for_model: preamble.acting_for_model,
                form: preamble.form,
            });
            self.preamble.set(Some(preamble));
        } else {
            self.preamble.set(checked);
        }
        Ok(())
    }
}

/// A call's params as they arrived, as its guard and its handler read
/// them.
#[derive(Clone, Copy)]
pub struct Params<'a>(&'a Arrived<'a>);

impl fmt::Debug for Params<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Params").field(&self.0.json).finish()
    }
}

impl<'a> Params<'a> {
    /// Their JSON text.
    pub fn json(&self) -> &'a str {
        self.0.json
    }

    /// They, read as `P` in one pass, each struct and map only from an object,
    /// without their `_meta`. Counts one decode. A read that goes through every
    /// member of the params also finds, in the same pass, what dispatch takes
    /// of them and the page they name. A function of its own, never inlined in
    /// the build `xtask counts` reads under Callgrind
    /// (`--cfg goodfetch_callgrind_names`), so that the run can name it in
    /// `E1.handled_page_wire_share` (ADR 0140).
    ///
    /// # Errors
    ///
    /// `invalid_params` when they are no `P`.
    #[cfg_attr(goodfetch_callgrind_names, inline(never))]
    pub fn read<P: DeserializeOwned>(&self) -> Result<P, CallError> {
        self.0.work.count(Row::MessageDecodes);
        let mut noted = Noted::default();
        let json_str = if let Some(meta) = parse_simple_meta_only(self.0.json) {
            noted.found.meta = Some(FoundMeta::Parsed(meta));
            "{}"
        } else {
            self.0.json
        };
        let mut json = serde_json::Deserializer::from_str(json_str);
        let params = match P::deserialize(Strict::new(&mut json, Outer::params(&mut noted)))
            .and_then(|params| json.end().map(|()| params))
        {
            Ok(params) => params,
            Err(_) if noted.meta_mode == MetaMode::NeedsRawFallback => {
                return self.read_raw_meta();
            }
            Err(error) => {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    without_position(&error),
                ));
            }
        };
        // Only a pass through the params' own members found what dispatch
        // takes; after any other, as into a type that ignores them,
        // dispatch reads them itself.
        if noted.found.whole {
            self.0.page.set(noted.page());
            self.0.target.set(noted.target);
            self.0.found.set(Some(noted.found));
        }
        Ok(params)
    }

    /// Cold fallback for [`Self::read`] when single-pass `MetaSeed` hits a
    /// `serde_json::Error` (such as a lone UTF-16 surrogate, an out-of-range
    /// float, or a non-string/externally-tagged `form` value inside `_meta`).
    /// Buffers `_meta` via `&RawValue` so refusal order, error wording, and
    /// duplicate `_meta` last-member-wins semantics match the baseline
    /// verbatim without double-counting `E1.decodes`.
    #[cold]
    #[inline(never)]
    fn read_raw_meta<P: DeserializeOwned>(self) -> Result<P, CallError> {
        let mut noted = Noted::raw_meta();
        let mut json = serde_json::Deserializer::from_str(self.0.json);
        let params = P::deserialize(Strict::new(&mut json, Outer::params(&mut noted)))
            .and_then(|params| json.end().map(|()| params))
            .map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, without_position(&error))
            })?;
        if noted.found.whole {
            self.0.page.set(noted.page());
            self.0.target.set(noted.target);
            self.0.found.set(Some(noted.found));
        }
        Ok(params)
    }

    /// Whether dispatch takes them: `invalid_params` for a `_meta` it
    /// refuses, before the call's guard is asked and its handler called;
    /// returns the per-call metadata flags without decoding again (E1).
    pub(super) fn check_meta(self) -> Result<CallMeta, CallError> {
        self.0.check()?;
        Ok(self.0.call_meta.get())
    }

    /// Per-call metadata captured by a prior [`Self::check_meta`] call.
    pub(super) fn call_meta(self) -> CallMeta {
        self.0.call_meta.get()
    }

    /// The page they name, as a page call names it (`page_id`) or a
    /// locator does (`locator.page_id`), the call's own first; `None` when
    /// neither is a string. The read into the handler's type found it in
    /// its pass, which a guard comes after; params no read went through
    /// whole have it found by dispatch's own read, as for what dispatch
    /// takes of them, and `None` when dispatch refuses them.
    pub fn page(&self) -> Option<Cow<'a, str>> {
        self.0.check().ok()?;
        let page = self.0.page.get()?;
        json_string(page.get())
    }
}

/// Notes dispatch's preamble and page fields in `params` in a pass that skips
/// every other member. Params that are no object hold none, and their handler
/// refuses them.
fn scan_noted(params: &str) -> Noted<'_> {
    if let Some(meta) = parse_simple_meta_only(params) {
        return Noted {
            found: Found {
                meta: Some(FoundMeta::Parsed(meta)),
                ids: Default::default(),
                whole: true,
            },
            page: None,
            located: None,
            target: None,
            meta_mode: MetaMode::Direct,
        };
    }
    let mut noted = Noted::default();
    let mut json = serde_json::Deserializer::from_str(params);
    let scanned = Strict::new(&mut json, Outer::params(&mut noted)).deserialize_any(IgnoredAny);
    if scanned.is_ok() {
        noted
    } else if noted.meta_mode == MetaMode::NeedsRawFallback {
        scan_noted_raw_meta(params)
    } else {
        Noted::default()
    }
}

/// Cold fallback for [`scan_noted`] when single-pass `MetaSeed` hits a
/// `serde_json::Error` inside `_meta`, buffering `_meta` via `&RawValue` to
/// match the baseline verbatim.
#[cold]
#[inline(never)]
fn scan_noted_raw_meta(params: &str) -> Noted<'_> {
    let mut noted = Noted::raw_meta();
    let mut json = serde_json::Deserializer::from_str(params);
    let scanned = Strict::new(&mut json, Outer::params(&mut noted)).deserialize_any(IgnoredAny);
    if scanned.is_ok() {
        noted
    } else {
        Noted::default()
    }
}

/// The key of the member through which a page call names its page, and
/// a locator its own.
const PAGE_ID: &str = "page_id";

/// The key of a call's locator.
const LOCATOR: &str = "locator";

/// Maps a secondary handle-ID parameter key to its [`CallTargetKind`].
fn target_kind(key: &str) -> Option<CallTargetKind> {
    match key {
        "route_id" => Some(CallTargetKind::Route),
        "dialog_id" => Some(CallTargetKind::Dialog),
        "cdp_session_id" => Some(CallTargetKind::CdpSession),
        "cdp_endpoint_id" => Some(CallTargetKind::CdpEndpoint),
        "file_chooser_id" => Some(CallTargetKind::FileChooser),
        "download_id" => Some(CallTargetKind::Download),
        _ => None,
    }
}

/// A member noted where it is taken.
#[derive(Clone, Copy)]
enum Note {
    /// One of the IDs, by its place in [`ID_FIELDS`].
    Id(usize),
    /// The page the params name themselves.
    Page,
    /// Their locator.
    Locator,
    /// The page their locator names.
    Located,
    /// A secondary handle ID (`route_id`, `dialog_id`, `cdp_session_id`,
    /// `cdp_endpoint_id`, `file_chooser_id`, `download_id`).
    Target(CallTargetKind),
}

/// Where a read notes what is taken of the params before their handler.
enum Outer<'t, 'de> {
    /// A value inside them, which holds nothing taken.
    Inside,
    /// The params themselves: their `_meta`, their IDs and the page they
    /// name, with the pending note for the member whose key was just read.
    Params {
        noted: &'t mut Noted<'de>,
        note: Option<Note>,
    },
    /// Their locator: the page it names, with its pending member note.
    Locator {
        noted: &'t mut Noted<'de>,
        note: Option<Note>,
    },
}

impl<'t, 'de> Outer<'t, 'de> {
    fn params(noted: &'t mut Noted<'de>) -> Self {
        Self::Params { noted, note: None }
    }

    fn locator(noted: &'t mut Noted<'de>) -> Self {
        Self::Locator { noted, note: None }
    }
}

/// A strict serde adapter whose structs and maps, at every depth, read only
/// from objects; `outer` tracks the params themselves (noting `_meta`, IDs and
/// page, skipping `_meta`) and their locator. When `OBJECT_ONLY` is true, its
/// `Visitor` refuses every value other than a JSON object.
struct Strict<'t, 'de, T, const OBJECT_ONLY: bool = false> {
    inner: T,
    outer: Outer<'t, 'de>,
}

impl<'t, 'de, T> Strict<'t, 'de, T, false> {
    fn new(inner: T, outer: Outer<'t, 'de>) -> Self {
        Self { inner, outer }
    }

    fn inside(inner: T) -> Self {
        Self {
            inner,
            outer: Outer::Inside,
        }
    }
}

impl<'t, 'de, T> Strict<'t, 'de, T, true> {
    fn object(inner: T, outer: Outer<'t, 'de>) -> Self {
        Self { inner, outer }
    }

    fn object_inside(inner: T) -> Self {
        Self {
            inner,
            outer: Outer::Inside,
        }
    }
}

macro_rules! forward_strictly {
    ($($method:ident)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
                self.inner.$method(Strict::inside(visitor))
            }
        )*
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Strict<'_, 'de, D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.inner.deserialize_any(Strict::new(visitor, self.outer))
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_option(Strict::new(visitor, self.outer))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_newtype_struct(name, Strict::new(visitor, self.outer))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.deserialize_map(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_any(Strict::object(visitor, self.outer))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_unit_struct(name, Strict::inside(visitor))
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_tuple(length, Strict::inside(visitor))
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_tuple_struct(name, length, Strict::inside(visitor))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .deserialize_enum(name, variants, Strict::inside(visitor))
    }

    forward_strictly! {
        deserialize_bool deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
        deserialize_i128 deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64
        deserialize_u128 deserialize_f32 deserialize_f64 deserialize_char deserialize_str
        deserialize_string deserialize_bytes deserialize_byte_buf deserialize_unit
        deserialize_seq deserialize_identifier
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        match self.outer {
            // A locator the handler's type skips still names the page.
            Outer::Locator { .. } => self.inner.deserialize_any(Strict::new(visitor, self.outer)),
            Outer::Inside | Outer::Params { .. } => {
                self.inner.deserialize_ignored_any(Strict::inside(visitor))
            }
        }
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

macro_rules! forward_visits {
    ($($method:ident: $type:ty)*) => {
        $(
            fn $method<E: de::Error>(self, value: $type) -> Result<V::Value, E> {
                self.inner.$method(value)
            }
        )*
    };
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Strict<'_, 'de, V, false> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    forward_visits! {
        visit_bool: bool visit_i8: i8 visit_i16: i16 visit_i32: i32 visit_i64: i64
        visit_i128: i128 visit_u8: u8 visit_u16: u16 visit_u32: u32 visit_u64: u64
        visit_u128: u128 visit_f32: f32 visit_f64: f64 visit_char: char
        visit_str: &str visit_borrowed_str: &'de str visit_string: String
        visit_bytes: &[u8] visit_borrowed_bytes: &'de [u8] visit_byte_buf: Vec<u8>
    }

    fn visit_none<E: de::Error>(self) -> Result<V::Value, E> {
        self.inner.visit_none()
    }

    fn visit_unit<E: de::Error>(self) -> Result<V::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, inner: D) -> Result<V::Value, D::Error> {
        self.inner.visit_some(Strict::new(inner, self.outer))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, inner: D) -> Result<V::Value, D::Error> {
        self.inner
            .visit_newtype_struct(Strict::new(inner, self.outer))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, items: A) -> Result<V::Value, A::Error> {
        self.inner.visit_seq(Strict::inside(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, members: A) -> Result<V::Value, A::Error> {
        self.inner.visit_map(Strict::new(members, self.outer))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        self.inner.visit_enum(Strict::inside(data))
    }
}

/// Every value but an object is refused, as serde words what it did not
/// expect.
impl<'de, V: Visitor<'de>> Visitor<'de> for Strict<'_, 'de, V, true> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_map<A: MapAccess<'de>>(self, members: A) -> Result<V::Value, A::Error> {
        self.inner.visit_map(Strict::new(members, self.outer))
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Strict<'_, 'de, S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, inner: D) -> Result<S::Value, D::Error> {
        self.inner.deserialize(Strict::new(inner, self.outer))
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Strict<'_, 'de, A> {
    type Error = A::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, A::Error> {
        self.inner.next_element_seed(Strict::inside(seed))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Strict<'_, 'de, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        let (noted, note, params) = match &mut self.outer {
            Outer::Inside => return self.inner.next_key_seed(seed),
            Outer::Params { noted, note } => (noted, note, true),
            Outer::Locator { noted, note } => (noted, note, false),
        };
        loop {
            let Some(Key(key)) = self.inner.next_key_seed(KeySeed)? else {
                noted.found.whole |= params;
                return Ok(None);
            };
            if params && key == META {
                if noted.meta_mode == MetaMode::Raw {
                    noted.found.meta = Some(FoundMeta::Raw(self.inner.next_value()?));
                    continue;
                }
                match self.inner.next_value_seed(MetaSeed) {
                    Ok(meta) => {
                        noted.found.meta = Some(FoundMeta::from_parsed(meta));
                        continue;
                    }
                    Err(error) => {
                        noted.meta_mode = MetaMode::NeedsRawFallback;
                        return Err(error);
                    }
                }
            }
            *note = match (params, key.as_ref()) {
                (true, PAGE_ID) => Some(Note::Page),
                (true, LOCATOR) => Some(Note::Locator),
                (true, key) => ID_FIELDS
                    .iter()
                    .position(|field| *field == key)
                    .map(Note::Id)
                    .or_else(|| target_kind(key).map(Note::Target)),
                (false, PAGE_ID) => Some(Note::Located),
                (false, _) => None,
            };
            return match key {
                Cow::Borrowed(key) => seed.deserialize(BorrowedStrDeserializer::new(key)),
                Cow::Owned(key) => seed.deserialize(key.into_deserializer()),
            }
            .map(Some);
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        let (noted, note) = match &mut self.outer {
            Outer::Inside => return self.inner.next_value_seed(Strict::inside(seed)),
            Outer::Params { noted, note } | Outer::Locator { noted, note } => (noted, note.take()),
        };
        let Some(note) = note else {
            return self.inner.next_value_seed(Strict::inside(seed));
        };
        if let Note::Locator = note {
            return self
                .inner
                .next_value_seed(Strict::new(seed, Outer::locator(noted)));
        }
        // A noted value is taken where it is and read on into the
        // handler's type from there, as serde_json reads any value: the
        // pass goes through the params once, and through its own text once
        // more.
        let value: &'de RawValue = self.inner.next_value()?;
        match note {
            Note::Id(at) => noted.found.ids[at] = json_string(value.get()),
            Note::Page => noted.page = Some(value),
            Note::Located => noted.located = Some(value),
            Note::Target(kind) => noted.target = Some((kind, value)),
            Note::Locator => {}
        }
        let mut json = serde_json::Deserializer::from_str(value.get());
        seed.deserialize(Strict::inside(&mut json))
            .map_err(|error| de::Error::custom(without_position(&error)))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'t, 'de, A: EnumAccess<'de>> EnumAccess<'de> for Strict<'t, 'de, A> {
    type Error = A::Error;
    type Variant = Strict<'t, 'de, A::Variant>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), A::Error> {
        self.inner
            .variant_seed(seed)
            .map(|(variant, content)| (variant, Strict::inside(content)))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Strict<'_, 'de, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, A::Error> {
        self.inner.newtype_variant_seed(Strict::inside(seed))
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.inner.tuple_variant(length, Strict::inside(visitor))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.inner
            .struct_variant(fields, Strict::object_inside(visitor))
    }
}

#[cfg(test)]
mod tests;
