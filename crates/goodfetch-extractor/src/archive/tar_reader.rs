//! Bounded offline TAR, TAR.GZ, and TAR.ZST archive readers (`tar`, `flate2`,
//! `zstd`; spec #4755, #4858).

use std::collections::BTreeSet;
use std::io::{Cursor, Read};

use flate2::read::MultiGzDecoder;
use goodfetch_encoding::sniff;
use goodfetch_protocol::convert::ConvertInvalidReason;
use tar::{Archive, Entry, EntryType};
use zstd::stream::read::Decoder as ZstdDecoder;

use super::{
    ArchiveMember, MemberOutcome, MemberRefusalReason, bound_raw_name, format_member_origin,
};
use crate::bounded_io::{
    ExpansionBudget, checked_capacity, limit_exceeded_error, read_bounded, sanitize_archive_path,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Minimum byte length of a valid TAR header block.
const TAR_BLOCK_LEN: usize = 512;
/// Maximum zstd decoding window log (`2^24` = 16 MiB) to defeat window-allocation bombs.
const MAX_ZSTD_WINDOW_LOG: u32 = 24;
/// Initial preallocation ceiling for outer `.tar.gz` / `.tar.zst` buffers.
const OUTER_STREAM_PREALLOC_CAP: usize = 8 * 1024;

/// Parses an uncompressed `.tar` container offline within `budget`.
pub(super) fn parse_tar_members(
    bytes: &[u8],
    parent: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<ArchiveMember>, ConvertError> {
    parse_tar_slice(bytes, parent, budget, false)
}

/// Parses a gzip-compressed `.tar.gz` / `.tgz` container offline within `budget`.
pub(super) fn parse_tar_gz_members(
    bytes: &[u8],
    parent: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<ArchiveMember>, ConvertError> {
    if !bytes.starts_with(&[0x1F, 0x8B]) {
        return Err(unreadable_document_error(
            "invalid gzip header for .tar.gz archive".to_owned(),
        ));
    }
    let decoder = MultiGzDecoder::new(Cursor::new(bytes));
    let tar_bytes = decompress_outer_stream(decoder, budget, "tar.gz")?;
    parse_tar_slice(&tar_bytes, parent, budget, true)
}

/// Parses a zstd-compressed `.tar.zst` / `.tzst` container offline within `budget`.
pub(super) fn parse_tar_zst_members(
    bytes: &[u8],
    parent: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<ArchiveMember>, ConvertError> {
    if !bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Err(unreadable_document_error(
            "invalid zstd frame header for .tar.zst archive".to_owned(),
        ));
    }
    let mut decoder = ZstdDecoder::new(Cursor::new(bytes)).map_err(|err| {
        unreadable_document_error(format!("failed to initialize zstd decoder: {err}"))
    })?;
    decoder.window_log_max(MAX_ZSTD_WINDOW_LOG).map_err(|err| {
        unreadable_document_error(format!("failed to bound zstd decoder window: {err}"))
    })?;
    let tar_bytes = decompress_outer_stream(decoder, budget, "tar.zst")?;
    parse_tar_slice(&tar_bytes, parent, budget, true)
}

/// Decompresses an outer `.tar.gz` / `.tar.zst` stream with a hard ceiling of
/// `budget.remaining_bytes() + 1` so compression bombs fail closed immediately
/// before `tar` ever touches the stream.
fn decompress_outer_stream<R: Read>(
    reader: R,
    budget: &mut ExpansionBudget,
    label: &str,
) -> Result<Vec<u8>, ConvertError> {
    let remaining = budget.remaining_bytes();
    let take_limit = u64::try_from(remaining)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let prealloc_cap = budget
        .limits()
        .max_prealloc_bytes
        .min(OUTER_STREAM_PREALLOC_CAP);
    let mut out = Vec::with_capacity(checked_capacity(remaining, prealloc_cap));
    let mut limited = reader.take(take_limit);

    if let Err(err) = limited.read_to_end(&mut out) {
        budget.reserve_bytes(out.len())?;
        return Err(unreadable_document_error(format!(
            "failed to decompress {label} archive stream: {err}"
        )));
    }
    if out.len() > remaining {
        return Err(limit_exceeded_error(format!(
            "{label} decompressed stream (>{remaining} bytes) exceeded remaining expansion budget ({remaining} bytes)"
        )));
    }
    budget.reserve_bytes(out.len())?;
    Ok(out)
}

fn parse_tar_slice(
    tar_bytes: &[u8],
    parent: &str,
    budget: &mut ExpansionBudget,
    outer_already_charged: bool,
) -> Result<Vec<ArchiveMember>, ConvertError> {
    if tar_bytes.len() < TAR_BLOCK_LEN {
        return Err(unreadable_document_error(format!(
            "TAR archive is truncated ({} bytes; minimum block is {TAR_BLOCK_LEN} bytes)",
            tar_bytes.len()
        )));
    }

    let mut archive = Archive::new(Cursor::new(tar_bytes));
    let entries = archive
        .entries()
        .map_err(|err| unreadable_document_error(format!("invalid TAR archive: {err}")))?;

    let mut members = Vec::new();
    let mut seen_paths = BTreeSet::new();
    let mut position = 0usize;

    for entry_result in entries {
        budget.reserve_entry()?;
        let entry = entry_result.map_err(|err| {
            unreadable_document_error(format!("malformed TAR entry header: {err}"))
        })?;
        if let Some(member) = read_tar_entry(
            entry,
            parent,
            &mut position,
            &mut seen_paths,
            budget,
            outer_already_charged,
        )? {
            members.push(member);
        }
    }

    Ok(members)
}

fn read_tar_entry<R: Read>(
    entry: Entry<'_, R>,
    parent: &str,
    position: &mut usize,
    seen_paths: &mut BTreeSet<String>,
    budget: &mut ExpansionBudget,
    outer_already_charged: bool,
) -> Result<Option<ArchiveMember>, ConvertError> {
    let entry_type = entry.header().entry_type();
    if entry_type == EntryType::XGlobalHeader {
        return Ok(None);
    }
    let declared_size = entry.size();
    let raw_path_bytes = entry.path_bytes().into_owned();
    let Ok(raw_name) = String::from_utf8(raw_path_bytes) else {
        *position += 1;
        return Ok(Some(refused_tar_member(
            parent,
            *position,
            format!("<entry-{position}>"),
            None,
            declared_size,
            MemberRefusalReason::MalformedMember,
            "TAR member path is not valid UTF-8".to_owned(),
        )));
    };

    if entry_type.is_dir() {
        return Ok(validate_tar_directory_path(&raw_name).err().map(|err| {
            *position += 1;
            refused_tar_member(
                parent,
                *position,
                bound_raw_name(&raw_name),
                None,
                declared_size,
                MemberRefusalReason::PathTraversal,
                err.to_string(),
            )
        }));
    }

    *position += 1;
    let bounded = bound_raw_name(&raw_name);

    if let Some((reason, detail)) = classify_disallowed_tar_type(entry_type) {
        let normalized = sanitize_archive_path(&raw_name).ok();
        return Ok(Some(refused_tar_member(
            parent,
            *position,
            bounded,
            normalized,
            declared_size,
            reason,
            detail,
        )));
    }

    let normalized = match sanitize_archive_path(&raw_name) {
        Ok(path) => path,
        Err(err) => {
            return Ok(Some(refused_tar_member(
                parent,
                *position,
                bounded,
                None,
                declared_size,
                MemberRefusalReason::PathTraversal,
                err.to_string(),
            )));
        }
    };

    if !seen_paths.insert(normalized.clone()) {
        return Ok(Some(refused_tar_member(
            parent,
            *position,
            bounded,
            Some(normalized.clone()),
            declared_size,
            MemberRefusalReason::DuplicateName,
            format!("archive member `{normalized}` duplicates an earlier normalized path"),
        )));
    }

    check_tar_member_budget(&normalized, declared_size, budget, outer_already_charged)?;
    extract_tar_member_bytes(
        entry,
        parent,
        *position,
        bounded,
        normalized,
        declared_size,
        budget,
        outer_already_charged,
    )
    .map(Some)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal TAR member extraction keeps validated metadata fields explicit"
)]
fn extract_tar_member_bytes<R: Read>(
    entry: Entry<'_, R>,
    parent: &str,
    position: usize,
    raw_name: String,
    normalized: String,
    declared_size: u64,
    budget: &mut ExpansionBudget,
    outer_already_charged: bool,
) -> Result<ArchiveMember, ConvertError> {
    let read_result = if outer_already_charged {
        read_tar_member_precharged(entry, budget.limits().max_member_bytes, budget)
    } else {
        read_bounded(entry, budget.limits().max_member_bytes, budget)
    };

    match read_result {
        Ok(extracted) => {
            if u64::try_from(extracted.len()).unwrap_or(u64::MAX) != declared_size {
                return Ok(refused_tar_member(
                    parent,
                    position,
                    raw_name,
                    Some(normalized),
                    declared_size,
                    MemberRefusalReason::MalformedMember,
                    format!(
                        "TAR member truncated: declared {declared_size} bytes, got {}",
                        extracted.len()
                    ),
                ));
            }
            let mime = sniff(&extracted, &normalized).to_owned();
            let origin = format_member_origin(parent, position, &normalized);
            Ok(ArchiveMember {
                parent: parent.to_owned(),
                position,
                origin,
                raw_name,
                normalized_path: Some(normalized),
                declared_size: Some(declared_size),
                compressed_size: None,
                content_type: Some(mime),
                outcome: MemberOutcome::Extracted { bytes: extracted },
            })
        }
        Err(
            err @ ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            },
        ) => Err(err),
        Err(err) => Ok(refused_tar_member(
            parent,
            position,
            raw_name,
            Some(normalized),
            declared_size,
            MemberRefusalReason::MalformedMember,
            err.to_string(),
        )),
    }
}

fn check_tar_member_budget(
    normalized: &str,
    declared_size: u64,
    budget: &ExpansionBudget,
    outer_already_charged: bool,
) -> Result<(), ConvertError> {
    let max_member = u64::try_from(budget.limits().max_member_bytes).unwrap_or(u64::MAX);
    if declared_size > max_member {
        return Err(limit_exceeded_error(format!(
            "TAR member `{normalized}` size ({declared_size} bytes) exceeded per-member limit ({max_member} bytes)"
        )));
    }
    if !outer_already_charged {
        let remaining = u64::try_from(budget.remaining_bytes()).unwrap_or(u64::MAX);
        if declared_size > remaining {
            return Err(limit_exceeded_error(format!(
                "TAR member `{normalized}` size ({declared_size} bytes) exceeded remaining expansion budget ({remaining} bytes)"
            )));
        }
    }
    Ok(())
}

fn refused_tar_member(
    parent: &str,
    position: usize,
    raw_name: String,
    normalized_path: Option<String>,
    declared_size: u64,
    reason: MemberRefusalReason,
    detail: String,
) -> ArchiveMember {
    let display = normalized_path.as_deref().unwrap_or(&raw_name);
    let origin = format_member_origin(parent, position, display);
    ArchiveMember {
        parent: parent.to_owned(),
        position,
        origin,
        raw_name,
        normalized_path,
        declared_size: Some(declared_size),
        compressed_size: None,
        content_type: None,
        outcome: MemberOutcome::Refused { reason, detail },
    }
}

/// Reads a TAR member whose outer compressed tar stream was already charged to
/// `budget`, still strictly enforcing `max_member_bytes` and `max_prealloc_bytes`.
fn read_tar_member_precharged<R: Read>(
    reader: R,
    max_member_bytes: usize,
    budget: &ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    let take_limit = u64::try_from(max_member_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let prealloc_cap = budget
        .limits()
        .max_prealloc_bytes
        .min(OUTER_STREAM_PREALLOC_CAP);
    let mut buf = Vec::with_capacity(checked_capacity(max_member_bytes, prealloc_cap));
    let mut limited = reader.take(take_limit);
    limited.read_to_end(&mut buf).map_err(|err| {
        unreadable_document_error(format!("failed to read TAR member bytes: {err}"))
    })?;
    if buf.len() > max_member_bytes {
        return Err(limit_exceeded_error(format!(
            "TAR member size (>{max_member_bytes} bytes) exceeded per-member limit ({max_member_bytes} bytes)"
        )));
    }
    Ok(buf)
}

fn classify_disallowed_tar_type(entry_type: EntryType) -> Option<(MemberRefusalReason, String)> {
    match entry_type {
        EntryType::Regular | EntryType::Continuous => None,
        EntryType::Symlink => Some((
            MemberRefusalReason::Symlink,
            "TAR member is a symbolic link and cannot be extracted".to_owned(),
        )),
        EntryType::Link => Some((
            MemberRefusalReason::HardLink,
            "TAR member is a hard link and cannot be extracted".to_owned(),
        )),
        other => Some((
            MemberRefusalReason::SpecialFile,
            format!("TAR member has disallowed entry type `{other:?}`"),
        )),
    }
}

fn validate_tar_directory_path(raw: &str) -> Result<(), ConvertError> {
    if raw.starts_with(['/', '\\']) || raw.contains('\0') {
        return Err(unreadable_document_error(format!(
            "TAR directory path `{}` is absolute or contains a NUL byte",
            bound_raw_name(raw)
        )));
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "." {
        return Ok(());
    }
    sanitize_archive_path(trimmed).map(|_| ())
}
