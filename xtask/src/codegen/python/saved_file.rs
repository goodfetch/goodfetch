//! Generates Collie's ADR 0116 Saved-file declarative tables for
//! `goodfetch_collie_client` directly from `goodfetch-protocol::saved_file`.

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

use super::header;

/// Emits `sdks/python/collie-client/src/goodfetch_collie_client/generated/saved_file.py`.
pub(super) fn collie_file() -> Result<String> {
    let mut out = header(
        "Collie's ADR 0116 Saved-file declarative tables from `goodfetch-protocol::saved_file`.",
    );
    out.push_str(
        "\n\
         from typing import Final\n\
         \n\
         __all__ = [\n\
         \x20   \"APPLE_OS_CODES\",\n\
         \x20   \"CALL_PLACEHOLDER\",\n\
         \x20   \"FILE_CALL_PATH_FIX_DEFAULT\",\n\
         \x20   \"FILE_CALL_PATH_FIX_TEMPLATES\",\n\
         \x20   \"FILE_PATH_FIX_DEFAULT\",\n\
         \x20   \"FILE_PATH_FIX_MESSAGES\",\n\
         \x20   \"FOLDER_CALL_PATH_FIX_DEFAULT\",\n\
         \x20   \"FOLDER_CALL_PATH_FIX_TEMPLATES\",\n\
         \x20   \"FOLDER_PATH_FIX_DEFAULT\",\n\
         \x20   \"FOLDER_PATH_FIX_MESSAGES\",\n\
         \x20   \"FORBIDDEN_CHARS\",\n\
         \x20   \"LINUX_OS_CODES\",\n\
         \x20   \"NAME_MAX_BYTES\",\n\
         \x20   \"PATH_REASONS\",\n\
         \x20   \"POSIX_COMMON_OS_CODES\",\n\
         \x20   \"POSIX_ERROR_REASONS\",\n\
         \x20   \"REASON_OTHER\",\n\
         \x20   \"UNSUPPORTED_DIR_SYNC_APPLE_CODES\",\n\
         \x20   \"UNSUPPORTED_DIR_SYNC_POSIX_CODES\",\n\
         \x20   \"WINDOWS_ERROR_NAMES\",\n\
         \x20   \"WINDOWS_ERROR_REASONS\",\n\
         \x20   \"WINDOWS_RESERVED_DEVICE_NAMES\",\n\
         ]\n\n",
    );
    write_error_tables(&mut out)?;
    write_path_and_sync_tables(&mut out)?;
    write_path_fix_tables(&mut out)?;
    Ok(out)
}

fn write_error_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "REASON_OTHER: Final[str] = {}\n\
         \"\"\"Fallback ADR 0116 failure reason when an OS error matches no specific category.\"\"\"\n",
        py_str(REASON_OTHER)
    )?;
    write_str_frozenset(
        out,
        "PATH_REASONS",
        "The seven reasons ADR 0116 gives `path_not_writable`; every other one is the storage's.",
        &PATH_REASONS,
    )?;
    write_str_dict(
        out,
        "POSIX_ERROR_REASONS",
        "ADR 0116's reason for each POSIX error name a file write meets; any other is `other`.",
        &POSIX_ERROR_REASONS,
    )?;
    write_int_dict(
        out,
        "POSIX_COMMON_OS_CODES",
        "Common POSIX errno numbers mapped to their OS error names across Unix platforms.",
        &POSIX_COMMON_OS_CODES,
    )?;
    write_int_dict(
        out,
        "LINUX_OS_CODES",
        "Linux-specific errno numbers mapped to their OS error names.",
        &LINUX_OS_CODES,
    )?;
    write_int_dict(
        out,
        "APPLE_OS_CODES",
        "Apple (macOS/Darwin)-specific errno numbers mapped to their OS error names.",
        &APPLE_OS_CODES,
    )?;
    let windows_reasons: Vec<(i32, &str)> = WINDOWS_ERRORS
        .iter()
        .map(|entry| (entry.code, entry.reason))
        .collect();
    write_int_dict(
        out,
        "WINDOWS_ERROR_REASONS",
        "ADR 0116's reason for each Windows system error code, read before `errno`.",
        &windows_reasons,
    )?;
    let windows_names: Vec<(i32, &str)> = WINDOWS_ERRORS
        .iter()
        .map(|entry| (entry.code, entry.os_code))
        .collect();
    write_int_dict(
        out,
        "WINDOWS_ERROR_NAMES",
        "Symbolic OS error names for each Windows system error code a file write meets.",
        &windows_names,
    )
}

fn write_path_and_sync_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "NAME_MAX_BYTES: Final[int] = {NAME_MAX_BYTES}\n\
         \"\"\"The most UTF-8 bytes one path segment may hold: a file system's name limit.\"\"\"\n"
    )?;
    let forbidden: Vec<String> = FORBIDDEN_CHARS.chars().map(|ch| ch.to_string()).collect();
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    write_str_frozenset(
        out,
        "FORBIDDEN_CHARS",
        "ASCII characters Windows forbids in a file or folder name (beside separators and `:`).",
        &forbidden_refs,
    )?;
    write_str_frozenset(
        out,
        "WINDOWS_RESERVED_DEVICE_NAMES",
        "The 32 Windows reserved device names, in upper case (ADR 0067, ADR 0116).",
        &WINDOWS_RESERVED_DEVICE_NAMES,
    )?;
    write_str_frozenset(
        out,
        "UNSUPPORTED_DIR_SYNC_POSIX_CODES",
        "Portable POSIX error names indicating directory `fsync(2)` is unsupported on this filesystem.",
        &UNSUPPORTED_DIR_SYNC_POSIX_CODES,
    )?;
    write_str_frozenset(
        out,
        "UNSUPPORTED_DIR_SYNC_APPLE_CODES",
        "Apple-only POSIX error names indicating directory `fsync(2)` is unsupported (ADR 0116, 2026-12-21 amendment).",
        &UNSUPPORTED_DIR_SYNC_APPLE_CODES,
    )
}

fn write_path_fix_tables(out: &mut String) -> Result<()> {
    writeln!(
        out,
        "CALL_PLACEHOLDER: Final[str] = {}\n\
         \"\"\"Placeholder token replaced by the client call name in call-parameterized `path_fix` templates.\"\"\"\n",
        py_str(CALL_PLACEHOLDER)
    )?;
    write_path_fix_dict(
        out,
        "FILE_CALL_PATH_FIX_TEMPLATES",
        "Call-parameterized `path_fix` templates for file targets.",
        &FILE_CALL_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "FILE_CALL_PATH_FIX_DEFAULT: Final[str] = {}\n\
         \"\"\"Default call-parameterized `path_fix` template for file targets.\"\"\"\n",
        py_str(FILE_CALL_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_dict(
        out,
        "FOLDER_CALL_PATH_FIX_TEMPLATES",
        "Call-parameterized `path_fix` templates for folder targets.",
        &FOLDER_CALL_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "FOLDER_CALL_PATH_FIX_DEFAULT: Final[str] = {}\n\
         \"\"\"Default call-parameterized `path_fix` template for folder targets.\"\"\"\n",
        py_str(FOLDER_CALL_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_dict(
        out,
        "FILE_PATH_FIX_MESSAGES",
        "Call-free engine `path_fix` guidance messages for file targets.",
        &FILE_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "FILE_PATH_FIX_DEFAULT: Final[str] = {}\n\
         \"\"\"Default call-free engine `path_fix` guidance message for file targets.\"\"\"\n",
        py_str(FILE_PATH_FIX_DEFAULT)
    )?;
    write_path_fix_dict(
        out,
        "FOLDER_PATH_FIX_MESSAGES",
        "Call-free engine `path_fix` guidance messages for folder targets.",
        &FOLDER_PATH_FIX_RULES,
    )?;
    writeln!(
        out,
        "FOLDER_PATH_FIX_DEFAULT: Final[str] = {}\n\
         \"\"\"Default call-free engine `path_fix` guidance message for folder targets.\"\"\"",
        py_str(FOLDER_PATH_FIX_DEFAULT)
    )?;
    Ok(())
}

fn write_str_frozenset(out: &mut String, name: &str, doc: &str, items: &[&str]) -> Result<()> {
    writeln!(out, "{name}: Final[frozenset[str]] = frozenset({{")?;
    for item in items {
        writeln!(out, "    {},", py_str(item))?;
    }
    writeln!(out, "}})\n\"\"\"{doc}\"\"\"\n")?;
    Ok(())
}

fn write_str_dict(out: &mut String, name: &str, doc: &str, entries: &[(&str, &str)]) -> Result<()> {
    writeln!(out, "{name}: Final[dict[str, str]] = {{")?;
    for (key, value) in entries {
        writeln!(out, "    {}: {},", py_str(key), py_str(value))?;
    }
    writeln!(out, "}}\n\"\"\"{doc}\"\"\"\n")?;
    Ok(())
}

fn write_int_dict(out: &mut String, name: &str, doc: &str, entries: &[(i32, &str)]) -> Result<()> {
    writeln!(out, "{name}: Final[dict[int, str]] = {{")?;
    for (key, value) in entries {
        writeln!(out, "    {key}: {},", py_str(value))?;
    }
    writeln!(out, "}}\n\"\"\"{doc}\"\"\"\n")?;
    Ok(())
}

fn write_path_fix_dict(
    out: &mut String,
    name: &str,
    doc: &str,
    rules: &[PathFixRule],
) -> Result<()> {
    writeln!(out, "{name}: Final[dict[str, str]] = {{")?;
    for rule in rules {
        writeln!(
            out,
            "    {}: {},",
            py_str(rule.reason),
            py_str(rule.template)
        )?;
    }
    writeln!(out, "}}\n\"\"\"{doc}\"\"\"\n")?;
    Ok(())
}

/// Formats `value` as a double-quoted Python string literal, escaping
/// non-ASCII characters as `\uXXXX` so generated files stay pure ASCII.
fn py_str(value: &str) -> String {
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
                    let _ = write!(escaped, "\\U{code:08x}");
                }
            }
        }
    }
    escaped.push('"');
    escaped
}
