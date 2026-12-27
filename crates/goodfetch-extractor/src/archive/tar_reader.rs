//! Bounded offline TAR, TAR.GZ, and TAR.ZST archive readers (`tar`, `flate2`,
//! `zstd`; spec #4755, #4858).

use std::io::{Cursor, Read};

use flate2::read::MultiGzDecoder;
use tar::{Archive, EntryType};
use zstd::stream::read::Decoder as ZstdDecoder;

use super::{EntryKind, MemberOutcome, MemberRefusalReason, Members};
use crate::bounded_io::{
    ExpansionBudget, checked_capacity, limit_exceeded_error, read_bounded,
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
    members: &mut Members<'_>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    parse_tar_slice(bytes, members, budget, false)
}

/// Parses a gzip-compressed `.tar.gz` / `.tgz` container offline within `budget`.
pub(super) fn parse_tar_gz_members(
    bytes: &[u8],
    members: &mut Members<'_>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    if !bytes.starts_with(&[0x1F, 0x8B]) {
        return Err(unreadable_document_error(
            "invalid gzip header for .tar.gz archive".to_owned(),
        ));
    }
    let decoder = MultiGzDecoder::new(Cursor::new(bytes));
    let tar_bytes = decompress_outer_stream(decoder, budget, "tar.gz")?;
    parse_tar_slice(&tar_bytes, members, budget, true)
}

/// Parses a zstd-compressed `.tar.zst` / `.tzst` container offline within `budget`.
pub(super) fn parse_tar_zst_members(
    bytes: &[u8],
    members: &mut Members<'_>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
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
    parse_tar_slice(&tar_bytes, members, budget, true)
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
    members: &mut Members<'_>,
    budget: &mut ExpansionBudget,
    outer_already_charged: bool,
) -> Result<(), ConvertError> {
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

    for entry_result in entries {
        budget.reserve_entry()?;
        let entry = entry_result.map_err(|err| {
            unreadable_document_error(format!("malformed TAR entry header: {err}"))
        })?;
        let entry_type = entry.header().entry_type();
        if entry_type == EntryType::XGlobalHeader {
            continue;
        }
        let name = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| "TAR member path is not valid UTF-8".to_owned());
        let declared_size = entry.size();
        let kind = tar_entry_kind(entry_type);
        members.push(name, kind, declared_size, None, |path| {
            check_tar_member_budget(path, declared_size, budget, outer_already_charged)?;
            let max_member = budget.limits().max_member_bytes;
            let bytes = if outer_already_charged {
                read_tar_member_precharged(entry, max_member, budget)?
            } else {
                read_bounded(entry, max_member, budget)?
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != declared_size {
                return Ok(MemberOutcome::Refused {
                    reason: MemberRefusalReason::MalformedMember,
                    detail: format!(
                        "TAR member truncated: declared {declared_size} bytes, got {}",
                        bytes.len()
                    ),
                });
            }
            Ok(MemberOutcome::Extracted { bytes })
        })?;
    }

    Ok(())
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

fn tar_entry_kind(entry_type: EntryType) -> EntryKind {
    match entry_type {
        EntryType::Directory => EntryKind::Directory("TAR"),
        EntryType::Regular | EntryType::Continuous => EntryKind::File,
        EntryType::Symlink => EntryKind::Special(
            MemberRefusalReason::Symlink,
            "TAR member is a symbolic link and cannot be extracted".to_owned(),
        ),
        EntryType::Link => EntryKind::Special(
            MemberRefusalReason::HardLink,
            "TAR member is a hard link and cannot be extracted".to_owned(),
        ),
        other => EntryKind::Special(
            MemberRefusalReason::SpecialFile,
            format!("TAR member has disallowed entry type `{other:?}`"),
        ),
    }
}
