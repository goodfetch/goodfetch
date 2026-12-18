//! Bounded offline archive extraction (`.zip`, `.tar`, `.tar.gz`, `.tar.zst`;
//! spec #4755, #4858; ADR 0119).
//!
//! Pure over caller-supplied bytes: zero filesystem extraction, zero network
//! requests, zero callbacks outside the caller's dispatch hook, zero model
//! downloads, and zero inactive reader initialization. Enforces one shared
//! [`ExpansionBudget`] across nested containers while preserving member order,
//! parent identity, 1-based position, origin metadata, and explicit per-member
//! extraction or refusal outcomes.

mod tar_reader;
mod zip_reader;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertResult, DocumentOmission, DocumentOmissionReason, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};

use crate::bounded_io::ExpansionBudget;
use crate::convert_error::ConvertError;
use crate::doc_formats::{
    DispatchedContainer, FamilyFormatPolicy, any_nested_text, append_nested_omissions,
    collect_nested_tables, project_dispatched_convert, project_dispatched_page,
    validate_family_convert_formats, validate_family_page_formats,
};
pub(crate) use crate::doc_formats::{DispatchedContent, NestedDispatchOutcome};

/// Canonical MIME essence for ZIP archives.
pub(crate) const ZIP_CONTENT_TYPE: &str = "application/zip";
/// Canonical MIME essence for POSIX TAR archives.
pub(crate) const TAR_CONTENT_TYPE: &str = "application/x-tar";
/// Canonical MIME essence for gzip-compressed TAR archives.
pub(crate) const TAR_GZ_CONTENT_TYPE: &str = "application/gzip";
/// Canonical MIME essence for zstd-compressed TAR archives.
pub(crate) const TAR_ZST_CONTENT_TYPE: &str = "application/zstd";

/// Supported archive container formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ArchiveFormat {
    /// PKZIP container (`.zip`).
    Zip,
    /// Uncompressed POSIX/GNU TAR container (`.tar`).
    Tar,
    /// Gzip-compressed TAR container (`.tar.gz`, `.tgz`).
    TarGz,
    /// Zstandard-compressed TAR container (`.tar.zst`, `.tzst`).
    TarZst,
}

impl ArchiveFormat {
    /// Maps a MIME type essence (ASCII case-insensitive) to a supported
    /// [`ArchiveFormat`].
    pub(crate) fn from_content_type(essence: &str) -> Option<Self> {
        let normalized = essence.split(';').next().unwrap_or("").trim();
        if normalized.eq_ignore_ascii_case("application/zip")
            || normalized.eq_ignore_ascii_case("application/x-zip-compressed")
        {
            return Some(Self::Zip);
        }
        if normalized.eq_ignore_ascii_case("application/x-tar")
            || normalized.eq_ignore_ascii_case("application/tar")
        {
            return Some(Self::Tar);
        }
        if normalized.eq_ignore_ascii_case("application/tar+gzip")
            || normalized.eq_ignore_ascii_case("application/x-gtar")
            || normalized.eq_ignore_ascii_case("application/gzip")
            || normalized.eq_ignore_ascii_case("application/x-gzip")
        {
            return Some(Self::TarGz);
        }
        if normalized.eq_ignore_ascii_case("application/zstd")
            || normalized.eq_ignore_ascii_case("application/x-zstd")
        {
            return Some(Self::TarZst);
        }
        None
    }

    /// Canonical MIME type essence for this archive format.
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Zip => ZIP_CONTENT_TYPE,
            Self::Tar => TAR_CONTENT_TYPE,
            Self::TarGz => TAR_GZ_CONTENT_TYPE,
            Self::TarZst => TAR_ZST_CONTENT_TYPE,
        }
    }

    /// Short display label used in diagnostics and rendered summaries.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
        }
    }
}

/// Detects an archive format from declared MIME essence, filename extension,
/// and leading magic bytes without allocating or reading beyond header probes.
#[cfg(test)]
pub(crate) fn detect_archive_format(
    content_type: Option<&str>,
    filename: Option<&str>,
    bytes: &[u8],
) -> Option<ArchiveFormat> {
    if let Some(format) = content_type.and_then(ArchiveFormat::from_content_type) {
        return Some(format);
    }

    if let Some(name) = filename {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".tar.gz")
            || std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
        {
            return Some(ArchiveFormat::TarGz);
        }
        if lower.ends_with(".tar.zst")
            || std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tzst"))
        {
            return Some(ArchiveFormat::TarZst);
        }
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tar"))
        {
            return Some(ArchiveFormat::Tar);
        }
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Some(ArchiveFormat::Zip);
        }
    }

    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some(ArchiveFormat::Zip);
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some(ArchiveFormat::TarGz);
    }
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(ArchiveFormat::TarZst);
    }
    if bytes.len() >= 263 && &bytes[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    None
}

/// Typed reason an individual archive member was refused while preserving its
/// position and sibling members.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MemberRefusalReason {
    /// Entry path contained `..`, an absolute prefix, Windows drive, or NUL.
    PathTraversal,
    /// Entry is a symbolic link.
    Symlink,
    /// Entry is a hard link.
    HardLink,
    /// Entry is a special filesystem node (FIFO, device, socket, sparse).
    SpecialFile,
    /// Normalized path duplicates an earlier member in the same container.
    DuplicateName,
    /// Entry is encrypted and cannot be decrypted offline without a key.
    EncryptedMember,
    /// Entry uses an unsupported compression codec.
    UnsupportedCompression,
    /// Entry header, stream, CRC, or UTF-8 path metadata is corrupt/truncated.
    MalformedMember,
}

impl MemberRefusalReason {
    /// Stable `snake_case` identifier for diagnostics and rendered output.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::PathTraversal => "path_traversal",
            Self::Symlink => "symlink",
            Self::HardLink => "hard_link",
            Self::SpecialFile => "special_file",
            Self::DuplicateName => "duplicate_name",
            Self::EncryptedMember => "encrypted_member",
            Self::UnsupportedCompression => "unsupported_compression",
            Self::MalformedMember => "malformed_member",
        }
    }
}

/// Outcome recorded for one member inside a [`ParsedArchive`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemberOutcome {
    /// Member bytes were safely extracted in memory within budget.
    Extracted {
        /// Decompressed member bytes.
        bytes: Vec<u8>,
    },
    /// Member was refused for a typed safety or integrity reason.
    Refused {
        /// Typed refusal classification.
        reason: MemberRefusalReason,
        /// Human-readable diagnostic explanation.
        detail: String,
    },
}

/// One member observed inside an archive, preserving original container order,
/// parent identity, 1-based position, origin string, and explicit outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveMember {
    /// Identity of the parent archive container.
    pub(crate) parent: String,
    /// 1-based member position in archive order (never shifted by refusals).
    pub(crate) position: usize,
    /// Unique provenance string identifying `(parent, position, name)`.
    pub(crate) origin: String,
    /// Raw entry path as recorded in the archive header (bounded for display).
    pub(crate) raw_name: String,
    /// Sanitized POSIX relative path when path validation succeeded.
    pub(crate) normalized_path: Option<String>,
    /// Declared uncompressed byte length from the archive header, when known.
    pub(crate) declared_size: Option<u64>,
    /// Declared compressed byte length from the archive header, when known.
    pub(crate) compressed_size: Option<u64>,
    /// Sniffed MIME type essence when extracted.
    pub(crate) content_type: Option<String>,
    /// Explicit extraction or refusal outcome for this member.
    pub(crate) outcome: MemberOutcome,
}

impl ArchiveMember {
    /// Returns the extracted bytes if this member was admitted and extracted.
    pub(crate) fn extracted_bytes(&self) -> Option<&[u8]> {
        match &self.outcome {
            MemberOutcome::Extracted { bytes } => Some(bytes.as_slice()),
            MemberOutcome::Refused { .. } => None,
        }
    }

    /// Returns whether this member was extracted cleanly.
    #[cfg(test)]
    pub(crate) const fn is_extracted(&self) -> bool {
        matches!(self.outcome, MemberOutcome::Extracted { .. })
    }

    /// Returns the refusal reason if this member was refused.
    #[cfg(test)]
    pub(crate) const fn refusal_reason(&self) -> Option<MemberRefusalReason> {
        match self.outcome {
            MemberOutcome::Extracted { .. } => None,
            MemberOutcome::Refused { reason, .. } => Some(reason),
        }
    }
}

/// Parsed single-level archive container with ordered members and outcomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedArchive {
    /// Container format parsed.
    pub(crate) format: ArchiveFormat,
    /// Caller-supplied container identity/origin.
    pub(crate) origin: String,
    /// Ordered members (both extracted and refused) preserving 1..=N positions.
    pub(crate) members: Vec<ArchiveMember>,
}

impl ParsedArchive {
    /// Projects every refused member into a protocol [`DocumentOmission`]
    /// preserving original 1-based position and explicit refusal detail.
    pub(crate) fn omissions(&self) -> Vec<DocumentOmission> {
        self.members
            .iter()
            .filter_map(|member| match &member.outcome {
                MemberOutcome::Extracted { .. } => None,
                MemberOutcome::Refused { reason, detail } => Some(DocumentOmission {
                    page: Some(u32::try_from(member.position).unwrap_or(u32::MAX)),
                    reason: DocumentOmissionReason::UnreadablePage,
                    detail: Some(format!("{} ({}): {detail}", member.origin, reason.code())),
                }),
            })
            .collect()
    }

    /// Renders a deterministic plain-text manifest of archive members and outcomes.
    pub(crate) fn render_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Archive ({}): {}", self.format.label(), self.origin);
        for member in &self.members {
            let display = member
                .normalized_path
                .as_deref()
                .unwrap_or(&member.raw_name);
            match &member.outcome {
                MemberOutcome::Extracted { bytes } => {
                    let mime = member
                        .content_type
                        .as_deref()
                        .unwrap_or("application/octet-stream");
                    let _ = writeln!(
                        out,
                        "  [{}] {} ({}, {} bytes) — extracted",
                        member.position,
                        display,
                        mime,
                        bytes.len()
                    );
                }
                MemberOutcome::Refused { reason, detail } => {
                    let _ = writeln!(
                        out,
                        "  [{}] {} — refused ({}): {}",
                        member.position,
                        display,
                        reason.code(),
                        detail
                    );
                }
            }
        }
        out.trim_end().to_owned()
    }

    /// Renders a deterministic Markdown manifest of archive members and outcomes.
    pub(crate) fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Archive ({}): `{}`\n",
            self.format.label(),
            self.origin
        );
        for member in &self.members {
            let display = member
                .normalized_path
                .as_deref()
                .unwrap_or(&member.raw_name);
            match &member.outcome {
                MemberOutcome::Extracted { bytes } => {
                    let mime = member
                        .content_type
                        .as_deref()
                        .unwrap_or("application/octet-stream");
                    let _ = writeln!(
                        out,
                        "- `{}` (position {}, `{}`, {} bytes): extracted",
                        display,
                        member.position,
                        mime,
                        bytes.len()
                    );
                }
                MemberOutcome::Refused { reason, detail } => {
                    let _ = writeln!(
                        out,
                        "- `{}` (position {}): refused (`{}` — {})",
                        display,
                        member.position,
                        reason.code(),
                        detail
                    );
                }
            }
        }
        out.trim_end().to_owned()
    }
}

/// Output of [`parse_archive_with_dispatch`], pairing each member with the
/// caller's dispatch result while keeping the single shared [`ExpansionBudget`]
/// and nesting depth active across nested dispatches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchedArchive<T> {
    /// Parsed archive container and ordered member metadata/outcomes.
    pub(crate) archive: ParsedArchive,
    /// Per-member dispatch results in exact `1..=N` member order.
    pub(crate) dispatched: Vec<T>,
}

/// Parses one archive container offline within `budget`, counting exactly one
/// [`Row::PageDocumentParses`] and guarding nesting depth via
/// [`ExpansionBudget::enter_depth`].
///
/// # Errors
///
/// Returns [`ConvertError::Invalid`] with [`ConvertInvalidReason::LimitExceeded`]
/// when aggregate decompressed bytes, per-member size, expansion ratio, entry
/// count, or container nesting depth exceeds `budget`, or
/// [`ConvertInvalidReason::UnreadableDocument`] when the container framing
/// itself is corrupt, truncated, or contains overlapping/duplicate raw ZIP
/// central-directory entries.
#[cfg(test)]
pub(crate) fn parse_archive(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedArchive, ConvertError> {
    let mut depth_guard = budget.enter_depth()?;
    parse_archive_within_depth(bytes, format, origin, &mut depth_guard, work)
}

/// Parses one archive container and invokes `on_member` for every member in
/// order **while holding the container's [`DepthGuard`] active**, so nested
/// containers dispatched by the caller share the same nesting depth, entry
/// count, byte count, and expansion ratio budget without circular module
/// dependencies.
///
/// # Errors
///
/// Propagates any container-level [`ConvertError`] from parsing or any error
/// returned by `on_member` (such as [`ConvertInvalidReason::LimitExceeded`] on
/// a nested over-limit archive).
pub(crate) fn parse_archive_with_dispatch<T, F>(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
    mut on_member: F,
) -> Result<DispatchedArchive<T>, ConvertError>
where
    F: FnMut(&ArchiveMember, &mut ExpansionBudget) -> Result<T, ConvertError>,
{
    let mut depth_guard = budget.enter_depth()?;
    let archive = parse_archive_within_depth(bytes, format, origin, &mut depth_guard, work)?;
    let mut dispatched = Vec::with_capacity(archive.members.len());
    for member in &archive.members {
        let value = on_member(member, &mut depth_guard)?;
        dispatched.push(value);
    }
    Ok(DispatchedArchive {
        archive,
        dispatched,
    })
}

fn parse_archive_within_depth(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedArchive, ConvertError> {
    work.count(Row::PageDocumentParses);
    let members = match format {
        ArchiveFormat::Zip => zip_reader::parse_zip_members(bytes, origin, budget)?,
        ArchiveFormat::Tar => tar_reader::parse_tar_members(bytes, origin, budget)?,
        ArchiveFormat::TarGz => tar_reader::parse_tar_gz_members(bytes, origin, budget)?,
        ArchiveFormat::TarZst => tar_reader::parse_tar_zst_members(bytes, origin, budget)?,
    };
    Ok(ParsedArchive {
        format,
        origin: origin.to_owned(),
        members,
    })
}

pub(super) fn format_member_origin(parent: &str, position: usize, display_name: &str) -> String {
    format!("{parent}#{position}:{display_name}")
}

/// Caps raw untrusted archive entry names stored for diagnostics to prevent
/// metadata bloat while preserving traversal visibility.
pub(super) fn bound_raw_name(raw: &str) -> String {
    const MAX_DISPLAY_BYTES: usize = 512;
    if raw.len() <= MAX_DISPLAY_BYTES {
        return raw.to_owned();
    }
    let mut end = MAX_DISPLAY_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &raw[..end])
}

const ARCHIVE_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Archive",
    tables: true,
    per_page_markdown: false,
    supported_list: "`markdown`, `text`, `tables`, and `metadata`",
};

impl DispatchedContainer for DispatchedArchive<NestedDispatchOutcome> {
    fn content_type(&self) -> &'static str {
        self.archive.format.content_type()
    }

    fn policy(&self) -> &'static FamilyFormatPolicy {
        &ARCHIVE_FORMAT_POLICY
    }

    fn render_text(&self) -> String {
        let mut out = self.archive.render_text();
        for (member, outcome) in self.archive.members.iter().zip(&self.dispatched) {
            if let NestedDispatchOutcome::Parsed(content) = outcome
                && !content.text.trim().is_empty()
            {
                let display = member
                    .normalized_path
                    .as_deref()
                    .unwrap_or(&member.raw_name);
                let _ = write!(
                    out,
                    "\n\n--- [{}] {} ({}) ---\n{}",
                    member.position,
                    display,
                    content.content_type,
                    content.text.trim_end()
                );
            }
        }
        out
    }

    fn render_markdown(&self) -> String {
        let mut out = self.archive.render_markdown();
        for (member, outcome) in self.archive.members.iter().zip(&self.dispatched) {
            if let NestedDispatchOutcome::Parsed(content) = outcome
                && !content.markdown.trim().is_empty()
            {
                let display = member
                    .normalized_path
                    .as_deref()
                    .unwrap_or(&member.raw_name);
                let _ = write!(
                    out,
                    "\n\n## `{}` (position {}, `{}`)\n\n{}",
                    display,
                    member.position,
                    content.content_type,
                    content.markdown.trim_end()
                );
            }
        }
        out
    }

    fn tables(&self) -> Vec<Table> {
        collect_nested_tables(&self.dispatched)
    }

    fn omissions(&self) -> Vec<DocumentOmission> {
        let mut omissions = self.archive.omissions();
        append_nested_omissions(
            &mut omissions,
            self.archive
                .members
                .iter()
                .zip(&self.dispatched)
                .map(|(m, outcome)| (m.position, m.origin.as_str(), outcome)),
        );
        omissions
    }

    fn metadata(&self) -> Metadata {
        let mut meta = BTreeMap::new();
        meta.insert(
            "archive_format".to_owned(),
            self.archive.format.label().to_owned(),
        );
        meta.insert(
            "member_count".to_owned(),
            self.archive.members.len().to_string(),
        );
        Metadata {
            title: Some(self.archive.origin.clone()),
            description: None,
            canonical: None,
            lang: None,
            open_graph: Vec::new(),
            twitter: Vec::new(),
            json_ld: Vec::new(),
            microdata: Vec::new(),
            meta,
        }
    }

    fn text_status(&self) -> DocumentTextStatus {
        if any_nested_text(&self.dispatched) || !self.archive.members.is_empty() {
            DocumentTextStatus::Present
        } else {
            DocumentTextStatus::InsufficientText
        }
    }
}

/// Validates `document.convert` format compatibility for an archive BEFORE
/// parsing.
pub(crate) fn validate_archive_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    validate_family_convert_formats(content_type, formats, fields, &ARCHIVE_FORMAT_POLICY)
}

/// Projects a [`DispatchedArchive`] into a protocol [`ConvertResult`].
pub(crate) fn archive_convert_result(
    parsed: &DispatchedArchive<NestedDispatchOutcome>,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    project_dispatched_convert(parsed, formats, fields, base_url, raw_bytes_length)
}

/// Validates `page.formats` compatibility for an archive BEFORE parsing.
pub(crate) fn validate_archive_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    validate_family_page_formats(content_type, request, &ARCHIVE_FORMAT_POLICY)
}

/// Projects a [`DispatchedArchive`] into a protocol [`PageFormats`] answer.
pub(crate) fn archive_page_formats(
    parsed: &DispatchedArchive<NestedDispatchOutcome>,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    project_dispatched_page(parsed, request, url)
}

#[cfg(test)]
mod tests;
