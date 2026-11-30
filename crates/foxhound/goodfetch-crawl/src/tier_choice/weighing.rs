//! The sample comparison's weighing (spec #579's `comparison`; ADRs 0020,
//! 0103, 0118 and 0119): whether a sample's cheaper run and its browser
//! run, the reference, staged the same results.
//!
//! Two runs match when the Records they staged are equal as multisets,
//! each compared as canonical JSON (RFC 8785) after its strings are put in
//! Unicode NFC and their whitespace normalized (each run of whitespace one
//! space, none at either end), the fields ADR 0047's removal took out of
//! the cheaper run's content left out of both; and when the requests they
//! staged are equal as sets of Frontier identities (method, URL key and
//! body hash, ADR 0120). A browser run that ended on another URL than the
//! cheaper run's document, or read its document in another
//! `document.characterSet`, never matches. Any difference keeps the
//! browser.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;

use goodfetch_protocol::foxhound::crawl::PushedRecord;
use icu_normalizer::ComposingNormalizerBorrowed;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// What one run of a sample staged, as the weighing reads it without
/// cloning its Records (issue 1637).
#[derive(Clone, Copy, Debug)]
pub(crate) struct StagedRun<'a> {
    /// The Records it pushed while its handler ran.
    pub(crate) pushed: &'a [PushedRecord],
    /// The Records its handler's answer held.
    pub(crate) answered: &'a [PushedRecord],
    /// The Frontier identities of the requests it staged.
    pub(crate) enqueues: &'a BTreeSet<String>,
    /// The URL of the document it ended on, when it names one.
    pub(crate) ended_at: Option<&'a str>,
    /// The encoding it read its document in, when it names one.
    pub(crate) encoding: Option<&'a str>,
}

/// Whether the sample's `cheaper` run matched its `browser` run, the
/// fields in `removed`, those ADR 0047's removal took out of the cheaper
/// run's content, left out of every Record.
pub(crate) fn weigh(
    cheaper: &StagedRun<'_>,
    browser: &StagedRun<'_>,
    removed: &BTreeSet<String>,
) -> bool {
    same_url(cheaper.ended_at, browser.ended_at)
        && same_encoding(cheaper.encoding, browser.encoding)
        && cheaper.enqueues == browser.enqueues
        && canonical(cheaper.pushed, cheaper.answered, removed)
            == canonical(browser.pushed, browser.answered, removed)
}

/// Whether two runs read their documents alike (ADR 0119): names compare
/// without regard to ASCII case, and a run that names none leaves the rest
/// to decide.
fn same_encoding(cheaper: Option<&str>, browser: Option<&str>) -> bool {
    match (cheaper, browser) {
        (Some(cheaper), Some(browser)) => cheaper.eq_ignore_ascii_case(browser),
        _ => true,
    }
}

/// Whether two runs ended on one URL, compared by its Frontier key (ADR
/// 0118): a run that names none leaves the rest to decide.
fn same_url(cheaper: Option<&str>, browser: Option<&str>) -> bool {
    let key = |url: &str| {
        goodfetch_frontier::Url::parse(url)
            .map_or_else(|_| url.to_owned(), |url| goodfetch_frontier::url_key(&url))
    };
    match (cheaper, browser) {
        (Some(cheaper), Some(browser)) => key(cheaper) == key(browser),
        _ => true,
    }
}

/// `pushed` and `answered` as a multiset of canonical RFC 8785 byte texts,
/// sorted, reading each Record's raw JSON in place without parsing into
/// `serde_json::Value` or cloning Records (issue 2384).
fn canonical(
    pushed: &[PushedRecord],
    answered: &[PushedRecord],
    removed: &BTreeSet<String>,
) -> Vec<Vec<u8>> {
    let mut texts: Vec<Vec<u8>> = pushed
        .iter()
        .chain(answered.iter())
        .map(|record| canonical_record(record, removed))
        .collect();
    texts.sort_unstable();
    texts
}

/// Canonical RFC 8785 JSON of `{"data":<normalized>,"dataset":<dataset>}`,
/// streamed straight from `record.data.json()` without building any
/// intermediate `serde_json::Value` tree or cloning `record` (issue 2384).
fn canonical_record(record: &PushedRecord, removed: &BTreeSet<String>) -> Vec<u8> {
    let mut out = Vec::with_capacity(record.data.json().len() + record.dataset.len() + 24);
    out.extend_from_slice(b"{\"data\":");
    let mut deserializer = serde_json::Deserializer::from_str(record.data.json());
    // Its depth is bounded where it was made, past `serde_json`'s own limit
    // (issue 2394).
    deserializer.disable_recursion_limit();
    Canonical {
        out: &mut out,
        removed: Some(removed),
    }
    .deserialize(&mut deserializer)
    .expect("invariant: a raw JSON value canonicalizes");
    out.extend_from_slice(b",\"dataset\":");
    write_canonical(&record.dataset, &mut out);
    out.push(b'}');
    out
}

/// Writes `value` in RFC 8785 canonical JSON form into `out`.
fn write_canonical<T: serde::Serialize>(value: &T, out: &mut Vec<u8>) {
    serde_json_canonicalizer::to_writer(value, out)
        .expect("invariant: a JSON primitive canonicalizes");
}

/// Deserializes a JSON string, borrowing straight from the raw JSON text
/// whenever it contains no escape sequences.
struct RawStr<'de>(Cow<'de, str>);

impl<'de> serde::Deserialize<'de> for RawStr<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;

        impl<'de> Visitor<'de> for StrVisitor {
            type Value = RawStr<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON string")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(RawStr(Cow::Borrowed(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawStr(Cow::Owned(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(RawStr(Cow::Owned(value)))
            }
        }

        deserializer.deserialize_str(StrVisitor)
    }
}

/// Streaming `DeserializeSeed` that writes RFC 8785 canonical JSON directly
/// into `out`, normalizing every string (keys included) to Unicode NFC with
/// collapsed whitespace, and skipping top-level keys named in `removed`.
struct Canonical<'a> {
    out: &'a mut Vec<u8>,
    removed: Option<&'a BTreeSet<String>>,
}

impl<'de> DeserializeSeed<'de> for Canonical<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Canonical<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<(), E> {
        self.out
            .extend_from_slice(if value { b"true" } else { b"false" });
        Ok(())
    }

    fn visit_i64<E>(self, value: i64) -> Result<(), E> {
        write_canonical(&value, self.out);
        Ok(())
    }

    fn visit_u64<E>(self, value: u64) -> Result<(), E> {
        write_canonical(&value, self.out);
        Ok(())
    }

    fn visit_f64<E>(self, value: f64) -> Result<(), E> {
        write_canonical(&value, self.out);
        Ok(())
    }

    fn visit_str<E>(self, value: &str) -> Result<(), E> {
        let norm = normalized(value);
        write_canonical(&norm.as_ref(), self.out);
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        self.out.extend_from_slice(b"null");
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.out.push(b'[');
        let mut first = true;
        while seq
            .next_element_seed(CommaElement {
                out: self.out,
                first: &mut first,
            })?
            .is_some()
        {}
        self.out.push(b']');
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut entries: Vec<(Cow<'de, str>, Range<usize>)> = Vec::new();
        let mut values: Vec<u8> = Vec::new();
        while let Some(RawStr(raw_key)) = map.next_key::<RawStr<'de>>()? {
            if self
                .removed
                .is_some_and(|removed| removed.contains(raw_key.as_ref()))
            {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }
            let key = normalize_cow(raw_key);
            let start = values.len();
            map.next_value_seed(Canonical {
                out: &mut values,
                removed: None,
            })?;
            let end = values.len();
            entries.push((key, start..end));
        }
        entries.sort_by(|left, right| cmp_utf16(&left.0, &right.0));
        self.out.push(b'{');
        let mut first = true;
        for index in 0..entries.len() {
            if entries
                .get(index + 1)
                .is_some_and(|next| next.0 == entries[index].0)
            {
                continue;
            }
            if !first {
                self.out.push(b',');
            }
            first = false;
            let (key, range) = &entries[index];
            write_canonical(&key.as_ref(), self.out);
            self.out.push(b':');
            self.out.extend_from_slice(&values[range.clone()]);
        }
        self.out.push(b'}');
        Ok(())
    }
}

/// Streams one array element into `out`, emitting a leading `,` after the
/// first element.
struct CommaElement<'a> {
    out: &'a mut Vec<u8>,
    first: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for CommaElement<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if !*self.first {
            self.out.push(b',');
        }
        *self.first = false;
        Canonical {
            out: self.out,
            removed: None,
        }
        .deserialize(deserializer)
    }
}

/// RFC 8785 (JCS) key order: lexicographic order over UTF-16 code units.
fn cmp_utf16(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        left.as_bytes().cmp(right.as_bytes())
    } else {
        left.encode_utf16().cmp(right.encode_utf16())
    }
}

/// Normalizes a borrowed or owned string while preserving borrowing when
/// already normalized.
fn normalize_cow(raw: Cow<'_, str>) -> Cow<'_, str> {
    match raw {
        Cow::Borrowed(text) => normalized(text),
        Cow::Owned(text) => match normalized(&text) {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(changed) => Cow::Owned(changed),
        },
    }
}

/// Whether `text` is pure ASCII with no leading/trailing whitespace, no
/// non-space whitespace, and no repeated spaces — in which case NFC and
/// whitespace normalization are a no-op.
fn is_ascii_normalized(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    let mut prev_space = true;
    for &byte in bytes {
        if !byte.is_ascii() {
            return false;
        }
        if byte == b' ' {
            if prev_space {
                return false;
            }
            prev_space = true;
        } else if (byte as char).is_whitespace() {
            return false;
        } else {
            prev_space = false;
        }
    }
    !prev_space
}

/// `text` in NFC, each run of whitespace one space, none at either end.
fn normalized(text: &str) -> Cow<'_, str> {
    if is_ascii_normalized(text) {
        return Cow::Borrowed(text);
    }
    let composed = ComposingNormalizerBorrowed::new_nfc().normalize(text);
    let mut out = String::with_capacity(composed.len());
    for (index, word) in composed.split_whitespace().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests;
