//! Shared bounded I/O, expansion budgets, archive path sanitization, XML DTD
//! preflight, and offline encoding decoding for `#4755-p2` document parsers
//! (`word`, `spreadsheet`, `archive`, `mail`, `ebook`, `source`, `feeds`).
//!
//! Pure over caller-supplied bytes and in-memory readers: zero network I/O,
//! zero filesystem I/O, zero external entity resolution, and zero encoding
//! guessing (ADR 0119).

pub(crate) mod cfb;
pub(crate) mod zip_xml;

use std::io::Read;
use std::ops::{Deref, DerefMut};

use encoding_rs::Encoding;
use goodfetch_encoding::{EncodingOrigin, Kind, ResolvedEncoding, decode_with, resolve_encoding};
use goodfetch_protocol::convert::{ConvertEncodingSource, ConvertInvalidReason};

use crate::convert_error::ConvertError;

/// Default aggregate decompressed/expanded byte cap across one document (64 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Default single-member/stream byte cap (16 MiB).
pub const DEFAULT_MAX_MEMBER_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum archive entries, container parts, or members inspected.
pub const DEFAULT_MAX_ENTRIES: usize = 4_096;
/// Default maximum expansion ratio (`expanded_bytes / input_bytes`).
pub const DEFAULT_MAX_RATIO: usize = 100;
/// Default maximum container/archive/MIME nesting depth.
pub const DEFAULT_MAX_DEPTH: usize = 8;
/// Default cap on preallocated `Vec::with_capacity` from untrusted headers (1 MiB).
pub const DEFAULT_MAX_PREALLOC_BYTES: usize = 1024 * 1024;
/// Initial buffer preallocation ceiling inside [`read_bounded`].
const INITIAL_READ_BUFFER_CAP: usize = 8 * 1024;

/// Bounded expansion and nesting limits for offline document parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpansionLimits {
    /// Aggregate expanded byte ceiling across the entire document.
    pub max_total_bytes: usize,
    /// Per-member or per-stream expanded byte ceiling.
    pub max_member_bytes: usize,
    /// Maximum number of archive entries, parts, or container items.
    pub max_entries: usize,
    /// Maximum expansion ratio relative to compressed input size (`0` disables).
    pub max_ratio: usize,
    /// Maximum container nesting depth.
    pub max_depth: usize,
    /// Ceiling applied to untrusted header counts before `Vec::with_capacity`.
    pub max_prealloc_bytes: usize,
}

impl Default for ExpansionLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_member_bytes: DEFAULT_MAX_MEMBER_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_ratio: DEFAULT_MAX_RATIO,
            max_depth: DEFAULT_MAX_DEPTH,
            max_prealloc_bytes: DEFAULT_MAX_PREALLOC_BYTES,
        }
    }
}

/// Mutable tracker enforcing [`ExpansionLimits`] across entries, bytes,
/// expansion ratio, and container nesting depth.
#[derive(Clone, Debug)]
pub struct ExpansionBudget {
    limits: ExpansionLimits,
    input_bytes: usize,
    bytes_used: usize,
    entries_used: usize,
    depth: usize,
}

impl ExpansionBudget {
    /// Creates a new budget for a document whose raw input size is `input_bytes`.
    pub const fn new(limits: ExpansionLimits, input_bytes: usize) -> Self {
        Self {
            limits,
            input_bytes,
            bytes_used: 0,
            entries_used: 0,
            depth: 0,
        }
    }

    /// Returns the configured [`ExpansionLimits`].
    pub const fn limits(&self) -> ExpansionLimits {
        self.limits
    }
    /// Returns total expanded bytes charged so far.
    pub const fn bytes_used(&self) -> usize {
        self.bytes_used
    }
    /// Returns total entries reserved so far.
    pub const fn entries_used(&self) -> usize {
        self.entries_used
    }
    /// Returns current nesting depth.
    pub const fn depth(&self) -> usize {
        self.depth
    }
    /// Effective aggregate byte cap after applying both `max_total_bytes` and `max_ratio`.
    pub const fn effective_total_limit(&self) -> usize {
        if self.limits.max_ratio == 0 {
            return self.limits.max_total_bytes;
        }
        checked_capacity(
            self.input_bytes.saturating_mul(self.limits.max_ratio),
            self.limits.max_total_bytes,
        )
    }
    /// Remaining aggregate bytes available before hitting total or ratio caps.
    pub const fn remaining_bytes(&self) -> usize {
        self.effective_total_limit().saturating_sub(self.bytes_used)
    }

    /// Reserves one archive/container entry against `max_entries`.
    pub fn reserve_entry(&mut self) -> Result<(), ConvertError> {
        let next = self.entries_used.saturating_add(1);
        if self.entries_used == usize::MAX || next > self.limits.max_entries {
            return Err(limit_exceeded_error(format!(
                "container entry count ({next}) exceeded limit ({})",
                self.limits.max_entries
            )));
        }
        self.entries_used = next;
        Ok(())
    }

    /// Reserves `bytes` against both `max_total_bytes` and `max_ratio`.
    pub fn reserve_bytes(&mut self, bytes: usize) -> Result<(), ConvertError> {
        let next = self.bytes_used.checked_add(bytes).ok_or_else(|| {
            limit_exceeded_error(format!(
                "expanded size overflowed total expansion limit ({} bytes)",
                self.limits.max_total_bytes
            ))
        })?;
        if next > self.limits.max_total_bytes {
            return Err(limit_exceeded_error(format!(
                "expanded size ({next} bytes) exceeded total expansion limit ({} bytes)",
                self.limits.max_total_bytes
            )));
        }
        if self.limits.max_ratio > 0 {
            let ratio_cap = self.input_bytes.saturating_mul(self.limits.max_ratio);
            if next > ratio_cap {
                return Err(limit_exceeded_error(format!(
                    "expanded size ({next} bytes) exceeded {}x expansion ratio limit ({ratio_cap} bytes for {} input bytes)",
                    self.limits.max_ratio, self.input_bytes
                )));
            }
        }
        self.bytes_used = next;
        Ok(())
    }

    /// Enters one level of container nesting, returning an RAII [`DepthGuard`]
    /// that decrements depth automatically on drop while exposing `&mut ExpansionBudget`.
    pub fn enter_depth(&mut self) -> Result<DepthGuard<'_>, ConvertError> {
        let next = self.depth.saturating_add(1);
        if self.depth == usize::MAX || next > self.limits.max_depth {
            return Err(limit_exceeded_error(format!(
                "container nesting depth ({next}) exceeded limit ({})",
                self.limits.max_depth
            )));
        }
        self.depth = next;
        Ok(DepthGuard { budget: self })
    }
}

/// RAII nesting-depth guard returned by [`ExpansionBudget::enter_depth`].
#[derive(Debug)]
pub struct DepthGuard<'a> {
    budget: &'a mut ExpansionBudget,
}

impl Deref for DepthGuard<'_> {
    type Target = ExpansionBudget;
    fn deref(&self) -> &Self::Target {
        self.budget
    }
}
impl DerefMut for DepthGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.budget
    }
}
impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.budget.depth = self.budget.depth.saturating_sub(1);
    }
}

/// Bounds an untrusted header count or length before passing it to `Vec::with_capacity`.
pub const fn checked_capacity(declared: usize, max_cap: usize) -> usize {
    if declared < max_cap {
        declared
    } else {
        max_cap
    }
}

/// Reads from `reader` with a hard byte ceiling enforced via
/// `Read::take((rem + 1) as u64)` so compression bombs fail closed immediately
/// without unbounded allocation.
pub fn read_bounded<R: Read>(
    reader: R,
    max_bytes: usize,
    budget: &mut ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    let member_cap = max_bytes.min(budget.limits.max_member_bytes);
    let rem = member_cap.min(budget.remaining_bytes());
    let take_limit = u64::try_from(rem).unwrap_or(u64::MAX).saturating_add(1);
    let prealloc_cap = budget
        .limits
        .max_prealloc_bytes
        .min(INITIAL_READ_BUFFER_CAP);
    let mut buf = Vec::with_capacity(checked_capacity(rem, prealloc_cap));
    let mut limited = reader.take(take_limit);

    if let Err(err) = limited.read_to_end(&mut buf) {
        budget.reserve_bytes(buf.len())?;
        return Err(unreadable_document_error(format!(
            "failed to read bounded document stream: {err}"
        )));
    }
    if buf.len() > member_cap {
        return Err(limit_exceeded_error(format!(
            "member size (>{member_cap} bytes) exceeded per-member limit ({member_cap} bytes)"
        )));
    }

    budget.reserve_bytes(buf.len())?;
    Ok(buf)
}

/// Validates and normalizes an untrusted archive member path into a clean
/// relative POSIX path, rejecting NUL bytes, leading `/` or `\`, Windows drive
/// prefixes (`C:`), and parent-directory traversal (`..`).
pub fn sanitize_archive_path(raw: &str) -> Result<String, ConvertError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(unreadable_document_error(
            "archive entry path is empty or contains a NUL byte".to_owned(),
        ));
    }
    if raw.starts_with(['/', '\\']) {
        return Err(unreadable_document_error(format!(
            "archive entry path `{raw}` must be relative"
        )));
    }
    if let [drive, b':', ..] = raw.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return Err(unreadable_document_error(format!(
            "archive entry path `{raw}` contains a Windows drive prefix"
        )));
    }
    let mut segments = Vec::new();
    for segment in raw.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(unreadable_document_error(format!(
                    "archive entry path `{raw}` contains parent-directory traversal (`..`)"
                )));
            }
            part => segments.push(part),
        }
    }
    if segments.is_empty() {
        return Err(unreadable_document_error(format!(
            "archive entry path `{raw}` resolves to an empty path"
        )));
    }
    Ok(segments.join("/"))
}

/// Fast `O(N)` preflight rejecting XML `<!DOCTYPE` and `<!ENTITY` declarations
/// (including external/parameter entities) in UTF-8/ASCII as well as UTF-16LE
/// and UTF-16BE byte streams.
pub fn reject_xml_dtd_or_entity(bytes: &[u8]) -> Result<(), ConvertError> {
    if let Some(kind) = scan_xml_slice_for_dtd(bytes) {
        return Err(unreadable_document_error(format!(
            "XML document contains a disallowed `{kind}` declaration"
        )));
    }
    if let Some(is_le) = detect_utf16_lane(bytes) {
        let start =
            usize::from(bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])) * 2;
        let lane: Vec<u8> = bytes[start..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[a, b]| {
                let (lo, hi) = if is_le { (a, b) } else { (b, a) };
                if hi == 0 { lo } else { 0xFF }
            })
            .collect();
        if let Some(kind) = scan_xml_slice_for_dtd(&lane) {
            return Err(unreadable_document_error(format!(
                "UTF-16 XML document contains a disallowed `{kind}` declaration"
            )));
        }
    }
    Ok(())
}

fn detect_utf16_lane(bytes: &[u8]) -> Option<bool> {
    match bytes {
        [0xFF, 0xFE, ..] | [b'<', 0, _, _, ..] => Some(true),
        [0xFE, 0xFF, ..] | [0, b'<', _, _, ..] => Some(false),
        _ => None,
    }
}

fn scan_xml_slice_for_dtd(bytes: &[u8]) -> Option<&'static str> {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &bytes[i..];
        if rest.starts_with(b"<!--") {
            let skip = find_subslice(&rest[4..], b"-->").map_or(4, |end| 4 + end + 3);
            i += skip;
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            let skip = find_subslice(&rest[9..], b"]]>").map_or(9, |end| 9 + end + 3);
            i += skip;
            continue;
        }
        if rest.starts_with(b"<!") {
            let after_bang = trim_ascii_start(&rest[2..]);
            if starts_with_keyword_ci(after_bang, b"DOCTYPE") {
                return Some("<!DOCTYPE");
            }
            if starts_with_keyword_ci(after_bang, b"ENTITY") {
                return Some("<!ENTITY");
            }
        }
        i += 1;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let offset = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[offset..]
}

fn starts_with_keyword_ci(bytes: &[u8], keyword: &[u8]) -> bool {
    if bytes.len() < keyword.len() || !bytes[..keyword.len()].eq_ignore_ascii_case(keyword) {
        return false;
    }
    bytes
        .get(keyword.len())
        .is_none_or(|&next| next.is_ascii_whitespace() || matches!(next, b'[' | b'>' | b'%'))
}

/// Decoded text and its ADR 0119 resolved encoding metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedText {
    /// Decoded UTF-8 text.
    pub text: String,
    /// Resolved WHATWG encoding and its origin.
    pub resolved: ResolvedEncoding,
}

impl DecodedText {
    /// Maps `self.resolved.origin` to protocol [`ConvertEncodingSource`].
    pub const fn encoding_source(&self) -> ConvertEncodingSource {
        match self.resolved.origin {
            EncodingOrigin::Bom => ConvertEncodingSource::Bom,
            EncodingOrigin::Forced => ConvertEncodingSource::Forced,
            EncodingOrigin::Header => ConvertEncodingSource::Header,
            EncodingOrigin::Meta => ConvertEncodingSource::Meta,
            EncodingOrigin::Utf8 => ConvertEncodingSource::Utf8,
        }
    }
}

/// Decodes raw text bytes strictly via [`goodfetch_encoding::resolve_encoding`]
/// (ADR 0119; never guesses).
pub fn decode_text_bytes(
    bytes: &[u8],
    forced: Option<&'static Encoding>,
    declared_charset: Option<&str>,
) -> Result<DecodedText, ConvertError> {
    decode_text_bytes_for(bytes, "text/plain", forced, declared_charset)
}

/// Decodes raw bytes for a specific MIME `content_type` strictly via
/// [`goodfetch_encoding::resolve_encoding`] so XML declarations and HTML
/// `<meta>` charsets are honored when appropriate.
pub fn decode_text_bytes_for(
    bytes: &[u8],
    content_type: &str,
    forced: Option<&'static Encoding>,
    declared_charset: Option<&str>,
) -> Result<DecodedText, ConvertError> {
    let resolved = resolve_encoding(bytes, Kind::of(content_type), declared_charset, forced)
        .ok_or_else(|| ConvertError::EncodingUnresolved {
            content_type: content_type.to_owned(),
        })?;
    let text = decode_with(bytes, resolved);
    Ok(DecodedText { text, resolved })
}

/// Returns the local name of a possibly namespace-prefixed XML element or
/// attribute name.
pub(crate) fn xml_local_name(full: &[u8]) -> &[u8] {
    match full.iter().rposition(|&b| b == b':') {
        Some(pos) => &full[pos + 1..],
        None => full,
    }
}

/// Read an XML part of an office or EPUB container.
pub(crate) fn decode_xml_bounded(bytes: &[u8]) -> Result<DecodedText, ConvertError> {
    decode_xml_bounded_for(bytes, "application/xml")
}

/// Check the original XML bytes for DTDs and entity declarations before
/// honoring the document type's encoding declaration (ADR 0119).
pub(crate) fn decode_xml_bounded_for(
    bytes: &[u8],
    content_type: &str,
) -> Result<DecodedText, ConvertError> {
    reject_xml_dtd_or_entity(bytes)?;
    decode_text_bytes_for(bytes, content_type, None, None)
}

/// Constructs a typed [`ConvertInvalidReason::LimitExceeded`] conversion error.
pub fn limit_exceeded_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::LimitExceeded,
        detail,
        fix: "Supply a smaller or less deeply nested/compressed document.".to_owned(),
    }
}

/// Constructs a typed [`ConvertInvalidReason::UnreadableDocument`] conversion error.
pub fn unreadable_document_error(detail: String) -> ConvertError {
    ConvertError::Invalid {
        reason: ConvertInvalidReason::UnreadableDocument,
        detail,
        fix: "Supply a valid, uncorrupted document without unsafe paths or XML DTD declarations."
            .to_owned(),
    }
}

#[cfg(test)]
mod tests;
