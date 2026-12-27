//! Bounded offline ZIP archive reader (`zip` with `deflate-flate2`;
//! spec #4755, #4858).

use std::collections::BTreeSet;
use std::io::Cursor;

use zip::ZipArchive;
use zip::result::ZipError;

use super::{EntryKind, MemberOutcome, MemberRefusalReason, Members, bound_raw_name};
use crate::bounded_io::{
    ExpansionBudget, limit_exceeded_error, read_bounded, unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// POSIX file-type bitmask (`S_IFMT`) inside ZIP Unix external attributes.
const UNIX_FILE_TYPE_MASK: u32 = 0o170_000;
/// POSIX regular file mode bits (`S_IFREG`).
const UNIX_FILE_TYPE_REG: u32 = 0o100_000;
/// POSIX directory mode bits (`S_IFDIR`).
const UNIX_FILE_TYPE_DIR: u32 = 0o040_000;
/// POSIX symbolic link mode bits (`S_IFLNK`).
const UNIX_FILE_TYPE_LNK: u32 = 0o120_000;

/// Fixed byte size of a PKZIP Central Directory File Header before variable fields.
const CDFH_FIXED_LEN: usize = 46;
/// PKZIP Central Directory File Header signature (`PK\x01\x02`).
const CDFH_SIGNATURE: &[u8; 4] = b"PK\x01\x02";

/// Parses a ZIP archive in memory, enforcing central-directory integrity,
/// overlapping-entry rejection, path sanitization, symlink/special-file
/// refusal, duplicate normalized member refusal, and [`ExpansionBudget`] caps.
pub(super) fn parse_zip_members(
    bytes: &[u8],
    members: &mut Members<'_>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| unreadable_document_error(format!("invalid ZIP archive: {err}")))?;

    let overlapping = archive.has_overlapping_entries().map_err(|err| {
        unreadable_document_error(format!("corrupt ZIP entry offset table: {err}"))
    })?;
    if overlapping {
        return Err(unreadable_document_error(
            "ZIP archive contains overlapping entry ranges (possible zip bomb)".to_owned(),
        ));
    }

    let cd_start = usize::try_from(archive.central_directory_start()).map_err(|_| {
        unreadable_document_error("ZIP central directory offset overflows platform usize".into())
    })?;
    verify_central_directory_no_raw_duplicates(bytes, cd_start, budget.limits().max_entries)?;

    let entry_count = archive.len();
    if entry_count > budget.limits().max_entries {
        return Err(limit_exceeded_error(format!(
            "ZIP archive entry count ({entry_count}) exceeded limit ({})",
            budget.limits().max_entries
        )));
    }

    for index in 0..entry_count {
        budget.reserve_entry()?;
        let meta = archive.by_index_data(index).map_err(|err| {
            unreadable_document_error(format!(
                "ZIP central directory entry {index} unreadable: {err}"
            ))
        })?;
        let name = meta
            .name()
            .map(std::borrow::Cow::into_owned)
            .map_err(|err| format!("invalid ZIP entry filename encoding: {err}"));
        let kind = zip_entry_kind(meta.unix_mode(), meta.is_dir());
        let declared_size = meta.size();
        let compressed_size = meta.compressed_size();
        let encrypted = meta.encrypted();
        members.push(name, kind, declared_size, Some(compressed_size), |_| {
            if encrypted {
                return Ok(MemberOutcome::Refused {
                    reason: MemberRefusalReason::EncryptedMember,
                    detail: "ZIP member is encrypted and cannot be decrypted offline".to_owned(),
                });
            }
            check_declared_size_against_budget(declared_size, budget)?;
            let file = match archive.by_index(index) {
                Ok(file) => file,
                Err(err) => {
                    let (reason, detail) = classify_zip_open_error(&err);
                    return Ok(MemberOutcome::Refused { reason, detail });
                }
            };
            let bytes = read_bounded(file, budget.limits().max_member_bytes, budget)?;
            Ok(MemberOutcome::Extracted { bytes })
        })?;
    }

    Ok(())
}

/// Strictly `O(N)` scan of the raw PKZIP central directory rejecting exact-byte
/// duplicate member names before `zip::ZipArchive`'s `IndexMap` can shadow an
/// earlier entry with a later payload.
fn verify_central_directory_no_raw_duplicates(
    bytes: &[u8],
    cd_start: usize,
    max_entries: usize,
) -> Result<(), ConvertError> {
    if cd_start > bytes.len() {
        return Err(unreadable_document_error(
            "ZIP central directory offset lies outside input bytes".to_owned(),
        ));
    }

    let mut cursor = cd_start;
    let mut seen_raw = BTreeSet::new();
    let mut count = 0usize;

    while let Some(header) = bytes.get(cursor..cursor.saturating_add(CDFH_FIXED_LEN)) {
        if &header[0..4] != CDFH_SIGNATURE {
            break;
        }
        count += 1;
        if count > max_entries {
            return Err(limit_exceeded_error(format!(
                "ZIP central directory entry count ({count}) exceeded limit ({max_entries})"
            )));
        }

        let name_len = usize::from(u16::from_le_bytes([header[28], header[29]]));
        let extra_len = usize::from(u16::from_le_bytes([header[30], header[31]]));
        let comment_len = usize::from(u16::from_le_bytes([header[32], header[33]]));

        let name_start = cursor + CDFH_FIXED_LEN;
        let name_end = name_start.checked_add(name_len).ok_or_else(|| {
            unreadable_document_error("ZIP central directory filename length overflow".to_owned())
        })?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|pos| pos.checked_add(comment_len))
            .ok_or_else(|| {
                unreadable_document_error("ZIP central directory entry length overflow".to_owned())
            })?;
        if next_cursor > bytes.len() {
            return Err(unreadable_document_error(
                "ZIP central directory entry truncated before end of archive".to_owned(),
            ));
        }

        let raw_name = &bytes[name_start..name_end];
        if !seen_raw.insert(raw_name) {
            let display = bound_raw_name(&String::from_utf8_lossy(raw_name));
            return Err(unreadable_document_error(format!(
                "ZIP central directory contains duplicate raw member name `{display}`"
            )));
        }

        // Guaranteed forward progress: `next_cursor >= cursor + CDFH_FIXED_LEN`.
        cursor = next_cursor;
    }

    Ok(())
}

fn zip_entry_kind(unix_mode: Option<u32>, is_dir: bool) -> EntryKind {
    match unix_mode.unwrap_or_default() & UNIX_FILE_TYPE_MASK {
        UNIX_FILE_TYPE_DIR => EntryKind::Directory("archive"),
        0 | UNIX_FILE_TYPE_REG if is_dir => EntryKind::Directory("archive"),
        0 | UNIX_FILE_TYPE_REG => EntryKind::File,
        UNIX_FILE_TYPE_LNK => EntryKind::Special(
            MemberRefusalReason::Symlink,
            "ZIP member is a symbolic link and cannot be extracted".to_owned(),
        ),
        other => EntryKind::Special(
            MemberRefusalReason::SpecialFile,
            format!("ZIP member has disallowed special Unix mode `0o{other:o}`"),
        ),
    }
}

fn check_declared_size_against_budget(
    declared: u64,
    budget: &ExpansionBudget,
) -> Result<(), ConvertError> {
    let max_member = u64::try_from(budget.limits().max_member_bytes).unwrap_or(u64::MAX);
    if declared > max_member {
        return Err(limit_exceeded_error(format!(
            "ZIP member declared size ({declared} bytes) exceeded per-member limit ({max_member} bytes)"
        )));
    }
    let remaining = u64::try_from(budget.remaining_bytes()).unwrap_or(u64::MAX);
    if declared > remaining {
        return Err(limit_exceeded_error(format!(
            "ZIP member declared size ({declared} bytes) exceeded remaining expansion budget ({remaining} bytes)"
        )));
    }
    Ok(())
}

fn classify_zip_open_error(err: &ZipError) -> (MemberRefusalReason, String) {
    match err {
        ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED) | ZipError::InvalidPassword => (
            MemberRefusalReason::EncryptedMember,
            format!("ZIP member requires decryption: {err}"),
        ),
        ZipError::CompressionMethodNotSupported(id) => (
            MemberRefusalReason::UnsupportedCompression,
            format!("ZIP member uses unsupported compression method {id}"),
        ),
        ZipError::UnsupportedArchive(msg) => (
            MemberRefusalReason::UnsupportedCompression,
            format!("ZIP member uses unsupported feature: {msg}"),
        ),
        _ => (
            MemberRefusalReason::MalformedMember,
            format!("ZIP member could not be read: {err}"),
        ),
    }
}
