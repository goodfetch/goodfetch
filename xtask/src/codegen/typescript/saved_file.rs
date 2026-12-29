//! Generates Collie's ADR 0116 Saved-file declarative tables for
//! `@goodfetch/collie-client` directly from `goodfetch-protocol::saved_file`.

use std::fmt::Write as _;

use anyhow::Result;
use goodfetch_protocol::saved_file::{
    APPLE_OS_CODES, CALL_PLACEHOLDER, FILE_CALL_PATH_FIX_DEFAULT, FILE_CALL_PATH_FIX_RULES,
    FILE_PATH_FIX_DEFAULT, FILE_PATH_FIX_RULES, FOLDER_CALL_PATH_FIX_DEFAULT,
    FOLDER_CALL_PATH_FIX_RULES, FOLDER_PATH_FIX_DEFAULT, FOLDER_PATH_FIX_RULES, FORBIDDEN_CHARS,
    LINUX_OS_CODES, NAME_MAX_BYTES, PATH_REASONS, POSIX_COMMON_OS_CODES, POSIX_ERROR_REASONS,
    PathFixRule, REASON_OTHER, UNSUPPORTED_DIR_SYNC_APPLE_CODES, UNSUPPORTED_DIR_SYNC_POSIX_CODES,
    WINDOWS_ERRORS, WINDOWS_RESERVED_DEVICE_NAMES,
};

use super::HEADER;

/// Emits `sdks/typescript/collie-client/src/generated/saved-file.ts`.
pub(super) fn collie_file() -> Result<String> {
    let mut out = String::from(HEADER);
    out.push_str(
        "\n\
         // Canonical ADR 0116 Saved-file declarative tables from `goodfetch-protocol::saved_file`.\n\
         // Kept internal to `@goodfetch/collie-client` (not re-exported on the public barrel).\n\n",
    );
    write_error_tables(&mut out)?;
    write_path_and_sync_tables(&mut out)?;
    write_path_fix_tables(&mut out)?;
    Ok(out)
}

fn write_error_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "/** Fallback ADR 0116 failure reason when an OS error matches no specific category. */\n\
         export const REASON_OTHER = {};\n",
        ts_str(REASON_OTHER)
    )?;
    write_str_set(
        out,
        "The seven reasons ADR 0116 gives `path_not_writable`; every other one is the storage's.",
        "PATH_REASONS",
        &PATH_REASONS,
    )?;
    write_str_record(
        out,
        "ADR 0116's reason for each POSIX error code a file write meets; any other is `other`.",
        "POSIX_ERROR_REASONS",
        &POSIX_ERROR_REASONS,
    )?;
    write_num_record(
        out,
        "Common POSIX errno numbers mapped to their OS error names across Unix platforms.",
        "POSIX_COMMON_OS_CODES",
        &POSIX_COMMON_OS_CODES,
    )?;
    write_num_record(
        out,
        "Linux-specific errno numbers mapped to their OS error names.",
        "LINUX_OS_CODES",
        &LINUX_OS_CODES,
    )?;
    write_num_record(
        out,
        "Apple (macOS/Darwin)-specific errno numbers mapped to their OS error names.",
        "APPLE_OS_CODES",
        &APPLE_OS_CODES,
    )?;
    let windows_reasons: Vec<(i32, &str)> = WINDOWS_ERRORS
        .iter()
        .map(|entry| (entry.code, entry.reason))
        .collect();
    write_num_record(
        out,
        "ADR 0116's reason for each Windows system error code a file write meets.",
        "WINDOWS_ERROR_REASONS",
        &windows_reasons,
    )?;
    let windows_names: Vec<(i32, &str)> = WINDOWS_ERRORS
        .iter()
        .map(|entry| (entry.code, entry.os_code))
        .collect();
    write_num_record(
        out,
        "Symbolic OS error names for each Windows system error code a file write meets.",
        "WINDOWS_ERROR_NAMES",
        &windows_names,
    )
}

fn write_path_and_sync_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "/** The most UTF-8 bytes one path segment may hold: a file system's name limit. */\n\
         export const NAME_MAX_BYTES = {NAME_MAX_BYTES};\n"
    )?;
    let forbidden: Vec<String> = FORBIDDEN_CHARS.chars().map(|ch| ch.to_string()).collect();
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    write_str_set(
        out,
        "ASCII characters Windows forbids in a file or folder name (beside separators and `:`).",
        "FORBIDDEN_CHARS",
        &forbidden_refs,
    )?;
    write_str_set(
        out,
        "The 32 Windows reserved device names, in upper case (ADR 0067, ADR 0116).",
        "WINDOWS_RESERVED_DEVICE_NAMES",
        &WINDOWS_RESERVED_DEVICE_NAMES,
    )?;
    write_str_set(
        out,
        "Portable POSIX error codes that mean `fsync(2)` on a directory is unsupported.",
        "UNSUPPORTED_DIR_SYNC_POSIX_CODES",
        &UNSUPPORTED_DIR_SYNC_POSIX_CODES,
    )?;
    write_str_set(
        out,
        "Apple-only POSIX error codes that mean `fsync(2)` on a directory or special file is unsupported (ADR 0116, 2026-12-21 amendment).",
        "UNSUPPORTED_DIR_SYNC_APPLE_CODES",
        &UNSUPPORTED_DIR_SYNC_APPLE_CODES,
    )
}

fn write_path_fix_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "/** Placeholder token replaced by the client call name in call-parameterized `path_fix` templates. */\n\
         export const CALL_PLACEHOLDER = {};\n",
        ts_str(CALL_PLACEHOLDER)
    )?;
    write_path_fix_record(
        out,
        "Call-parameterized `path_fix` templates for file targets.",
        "FILE_CALL_PATH_FIX_TEMPLATES",
        &FILE_CALL_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "/** Default call-parameterized `path_fix` template for file targets. */\n\
         export const FILE_CALL_PATH_FIX_DEFAULT = {};\n",
        ts_str(FILE_CALL_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_record(
        out,
        "Call-parameterized `path_fix` templates for folder targets.",
        "FOLDER_CALL_PATH_FIX_TEMPLATES",
        &FOLDER_CALL_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "/** Default call-parameterized `path_fix` template for folder targets. */\n\
         export const FOLDER_CALL_PATH_FIX_DEFAULT = {};\n",
        ts_str(FOLDER_CALL_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_record(
        out,
        "Call-free engine `path_fix` guidance messages for file targets.",
        "FILE_PATH_FIX_MESSAGES",
        &FILE_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "/** Default call-free engine `path_fix` guidance message for file targets. */\n\
         export const FILE_PATH_FIX_DEFAULT = {};\n",
        ts_str(FILE_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_record(
        out,
        "Call-free engine `path_fix` guidance messages for folder targets.",
        "FOLDER_PATH_FIX_MESSAGES",
        &FOLDER_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "/** Default call-free engine `path_fix` guidance message for folder targets. */\n\
         export const FOLDER_PATH_FIX_DEFAULT = {};",
        ts_str(FOLDER_PATH_FIX_DEFAULT)
    )?;
    Ok(())
}

fn write_str_set(out: &mut String, doc: &str, name: &str, items: &[&str]) -> Result<()> {
    writeln!(
        out,
        "/** {doc} */\nexport const {name}: ReadonlySet<string> = new Set(["
    )?;
    for item in items {
        writeln!(out, "  {},", ts_str(item))?;
    }
    writeln!(out, "]);\n")?;
    Ok(())
}

fn write_str_record(
    out: &mut String,
    doc: &str,
    name: &str,
    entries: &[(&str, &str)],
) -> Result<()> {
    writeln!(
        out,
        "/** {doc} */\nexport const {name}: Readonly<Record<string, string>> = {{"
    )?;
    for (key, value) in entries {
        writeln!(out, "  {key}: {},", ts_str(value))?;
    }
    writeln!(out, "}};\n")?;
    Ok(())
}

fn write_num_record(
    out: &mut String,
    doc: &str,
    name: &str,
    entries: &[(i32, &str)],
) -> Result<()> {
    writeln!(
        out,
        "/** {doc} */\nexport const {name}: Readonly<Record<number, string>> = {{"
    )?;
    for (key, value) in entries {
        writeln!(out, "  {key}: {},", ts_str(value))?;
    }
    writeln!(out, "}};\n")?;
    Ok(())
}

fn write_path_fix_record(
    out: &mut String,
    doc: &str,
    name: &str,
    rules: &[PathFixRule],
) -> Result<()> {
    writeln!(
        out,
        "/** {doc} */\nexport const {name}: Readonly<Record<string, string>> = {{"
    )?;
    for rule in rules {
        writeln!(out, "  {}: {},", rule.reason, ts_str(rule.template))?;
    }
    writeln!(out, "}};\n")?;
    Ok(())
}

/// Formats `value` as a double-quoted TypeScript string literal, escaping
/// non-ASCII characters as `\uXXXX` so generated files stay pure ASCII.
fn ts_str(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_ascii() && !c.is_ascii_control() => escaped.push(c),
            c => {
                let code = u32::from(c);
                if code <= 0xFFFF {
                    let _ = write!(escaped, "\\u{code:04x}");
                } else {
                    let _ = write!(escaped, "\\u{{{code:x}}}");
                }
            }
        }
    }
    escaped.push('"');
    escaped
}
