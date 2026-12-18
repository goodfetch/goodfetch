//! Bounded offline ZIP archive reader (`zip` with `deflate-flate2`;
//! spec #4755, #4858).

use std::collections::BTreeSet;
use std::io::Cursor;

use goodfetch_encoding::sniff;
use goodfetch_protocol::convert::ConvertInvalidReason;
use zip::ZipArchive;
use zip::result::ZipError;

use super::{
    ArchiveMember, MemberOutcome, MemberRefusalReason, bound_raw_name, format_member_origin,
};
use crate::bounded_io::{
    ExpansionBudget, limit_exceeded_error, read_bounded, sanitize_archive_path,
    unreadable_document_error,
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
    parent: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<ArchiveMember>, ConvertError> {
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

    let mut members = Vec::new();
    let mut seen_paths = BTreeSet::new();
    let mut position = 0usize;

    for index in 0..entry_count {
        budget.reserve_entry()?;
        if let Some(member) = read_zip_entry(
            &mut archive,
            index,
            parent,
            &mut position,
            &mut seen_paths,
            budget,
        )? {
            members.push(member);
        }
    }

    Ok(members)
}

fn read_zip_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: usize,
    parent: &str,
    position: &mut usize,
    seen_paths: &mut BTreeSet<String>,
    budget: &mut ExpansionBudget,
) -> Result<Option<ArchiveMember>, ConvertError> {
    let meta = archive.by_index_data(index).map_err(|err| {
        unreadable_document_error(format!(
            "ZIP central directory entry {index} unreadable: {err}"
        ))
    })?;
    let declared_size = meta.size();
    let compressed_size = Some(meta.compressed_size());
    let is_dir_entry = meta.is_dir();
    let unix_mode = meta.unix_mode();
    let encrypted = meta.encrypted();
    let raw_name = match meta.name() {
        Ok(name) => name.into_owned(),
        Err(err) => {
            *position += 1;
            return Ok(Some(refused_member(
                parent,
                *position,
                format!("<entry-{position}>"),
                None,
                Some(declared_size),
                compressed_size,
                MemberRefusalReason::MalformedMember,
                format!("invalid ZIP entry filename encoding: {err}"),
            )));
        }
    };

    if let Some((reason, detail)) = classify_unix_special_mode(unix_mode) {
        *position += 1;
        let normalized = sanitize_archive_path(&raw_name).ok();
        return Ok(Some(refused_member(
            parent,
            *position,
            bound_raw_name(&raw_name),
            normalized,
            Some(declared_size),
            compressed_size,
            reason,
            detail,
        )));
    }

    if is_dir_entry || is_unix_directory(unix_mode) {
        return Ok(validate_directory_path(&raw_name).err().map(|err| {
            *position += 1;
            refused_member(
                parent,
                *position,
                bound_raw_name(&raw_name),
                None,
                Some(declared_size),
                compressed_size,
                MemberRefusalReason::PathTraversal,
                err.to_string(),
            )
        }));
    }

    *position += 1;
    let bounded = bound_raw_name(&raw_name);
    let normalized = match sanitize_archive_path(&raw_name) {
        Ok(path) => path,
        Err(err) => {
            return Ok(Some(refused_member(
                parent,
                *position,
                bounded,
                None,
                Some(declared_size),
                compressed_size,
                MemberRefusalReason::PathTraversal,
                err.to_string(),
            )));
        }
    };

    if let Some(refusal) = check_zip_member_admission(&normalized, seen_paths, encrypted) {
        return Ok(Some(refused_member(
            parent,
            *position,
            bounded,
            Some(normalized),
            Some(declared_size),
            compressed_size,
            refusal.0,
            refusal.1,
        )));
    }

    check_declared_size_against_budget(declared_size, budget)?;
    extract_zip_file_bytes(
        archive,
        index,
        parent,
        *position,
        bounded,
        normalized,
        declared_size,
        compressed_size,
        budget,
    )
    .map(Some)
}

fn check_zip_member_admission(
    normalized: &str,
    seen_paths: &mut BTreeSet<String>,
    encrypted: bool,
) -> Option<(MemberRefusalReason, String)> {
    if !seen_paths.insert(normalized.to_owned()) {
        return Some((
            MemberRefusalReason::DuplicateName,
            format!("archive member `{normalized}` duplicates an earlier normalized path"),
        ));
    }
    if encrypted {
        return Some((
            MemberRefusalReason::EncryptedMember,
            "ZIP member is encrypted and cannot be decrypted offline".to_owned(),
        ));
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal ZIP member extraction keeps validated metadata fields explicit without cloning a context struct"
)]
fn extract_zip_file_bytes(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: usize,
    parent: &str,
    position: usize,
    raw_name: String,
    normalized: String,
    declared_size: u64,
    compressed_size: Option<u64>,
    budget: &mut ExpansionBudget,
) -> Result<ArchiveMember, ConvertError> {
    let file = match archive.by_index(index) {
        Ok(file) => file,
        Err(err) => {
            let (reason, detail) = classify_zip_open_error(&err);
            return Ok(refused_member(
                parent,
                position,
                raw_name,
                Some(normalized),
                Some(declared_size),
                compressed_size,
                reason,
                detail,
            ));
        }
    };

    match read_bounded(file, budget.limits().max_member_bytes, budget) {
        Ok(extracted) => {
            let mime = sniff(&extracted, &normalized).to_owned();
            let origin = format_member_origin(parent, position, &normalized);
            Ok(ArchiveMember {
                parent: parent.to_owned(),
                position,
                origin,
                raw_name,
                normalized_path: Some(normalized),
                declared_size: Some(declared_size),
                compressed_size,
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
        Err(err) => Ok(refused_member(
            parent,
            position,
            raw_name,
            Some(normalized),
            Some(declared_size),
            compressed_size,
            MemberRefusalReason::MalformedMember,
            err.to_string(),
        )),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "constructs an ArchiveMember refusal record from all explicit metadata fields"
)]
fn refused_member(
    parent: &str,
    position: usize,
    raw_name: String,
    normalized_path: Option<String>,
    declared_size: Option<u64>,
    compressed_size: Option<u64>,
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
        declared_size,
        compressed_size,
        content_type: None,
        outcome: MemberOutcome::Refused { reason, detail },
    }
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

fn classify_unix_special_mode(unix_mode: Option<u32>) -> Option<(MemberRefusalReason, String)> {
    let mode = unix_mode?;
    let file_type = mode & UNIX_FILE_TYPE_MASK;
    match file_type {
        0 | UNIX_FILE_TYPE_REG | UNIX_FILE_TYPE_DIR => None,
        UNIX_FILE_TYPE_LNK => Some((
            MemberRefusalReason::Symlink,
            "ZIP member is a symbolic link and cannot be extracted".to_owned(),
        )),
        other => Some((
            MemberRefusalReason::SpecialFile,
            format!("ZIP member has disallowed special Unix mode `0o{other:o}`"),
        )),
    }
}

fn is_unix_directory(unix_mode: Option<u32>) -> bool {
    unix_mode.is_some_and(|mode| (mode & UNIX_FILE_TYPE_MASK) == UNIX_FILE_TYPE_DIR)
}

fn validate_directory_path(raw: &str) -> Result<(), ConvertError> {
    if raw.starts_with(['/', '\\']) || raw.contains('\0') {
        return Err(unreadable_document_error(format!(
            "archive directory path `{}` is absolute or contains a NUL byte",
            bound_raw_name(raw)
        )));
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "." {
        return Ok(());
    }
    sanitize_archive_path(trimmed).map(|_| ())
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
