//! Trace/credential/path redaction and digest-linked release asset staging
//! for published benchmark runs (ADR 0032).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::review::HoldStatus;
use super::schema::{ReleaseAssetEntry, ReleaseAssetKind, ReleaseAssetManifest};
use super::types::{IsoDate, PublishError, sha256_prefixed};
use super::{DEFAULT_RELEASE_DOWNLOAD_BASE, RELEASE_ASSETS_SCHEMA_VERSION, write_text_file};
use crate::trial_schema::{Layer3TrialRecord, serialize_ndjson};

/// Redacts credentials, tokens, cookies, personal home paths, and email addresses
/// from raw benchmark trace text before attaching as a public release asset (ADR 0032).
#[must_use]
pub fn redact_trace_content(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let redacted = redact_line(line);
        out.push_str(&redacted);
    }
    out
}

fn redact_line(line: &str) -> String {
    let mut work = redact_header_values(line);
    work = redact_prefixed_token(&work, "Bearer ");
    work = redact_prefixed_token(&work, "bearer ");
    work = redact_prefixed_token(&work, "ghp_");
    work = redact_prefixed_token(&work, "gho_");
    work = redact_prefixed_token(&work, "sk-");
    work = redact_kv_secret(&work, "api_key=");
    work = redact_kv_secret(&work, "token=");
    work = redact_home_paths(&work, "/Users/");
    work = redact_home_paths(&work, "/home/");
    work = redact_windows_home_paths(&work);
    redact_emails(&work)
}

fn redact_header_values(input: &str) -> String {
    let mut work = input.to_owned();
    for header in ["authorization:", "cookie:", "set-cookie:", "x-api-key:"] {
        work = redact_single_header(&work, header);
    }
    work
}

fn redact_single_header(input: &str, header_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(pos) = lower.find(header_lower) else {
            out.push_str(rest);
            break;
        };
        let header_end = pos + header_lower.len();
        out.push_str(&rest[..header_end]);
        let after = &rest[header_end..];
        let trimmed_ws = after.trim_start_matches([' ', '\t']);
        if let Some(inside) = trimmed_ws.strip_prefix('"') {
            // Structured JSON field: `"authorization": "secret"` -> preserve JSON quoting.
            let ws_len = after.len() - trimmed_ws.len();
            out.push_str(&after[..ws_len]);
            out.push_str("\"[REDACTED]\"");
            let end_quote = find_unescaped_quote(inside).unwrap_or(inside.len());
            rest = if end_quote < inside.len() {
                &inside[end_quote + 1..]
            } else {
                ""
            };
        } else {
            // Plain HTTP header or header embedded inside a JSON string (`"Cookie: sid=1"`).
            out.push_str(" [REDACTED]");
            let end_val = after.find(['"', '\r', '\n']).unwrap_or(after.len());
            rest = &after[end_val..];
        }
    }
    out
}

fn find_unescaped_quote(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(idx);
        }
    }
    None
}

fn redact_prefixed_token(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        if prefix.ends_with(' ') {
            out.push_str(prefix);
        }
        out.push_str("[REDACTED]");
        let after = &rest[pos + prefix.len()..];
        let skip = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '}'))
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_kv_secret(input: &str, key: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(key) {
        out.push_str(&rest[..pos + key.len()]);
        out.push_str("[REDACTED]");
        let after = &rest[pos + key.len()..];
        let skip = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';' | ')' | '}')
            })
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_home_paths(input: &str, marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(marker) {
        out.push_str(&rest[..pos]);
        out.push_str(marker);
        out.push_str("[REDACTED]");
        let after = &rest[pos + marker.len()..];
        let skip = after
            .find(|c: char| c == '/' || c.is_whitespace() || matches!(c, '"' | '\'' | ','))
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_windows_home_paths(input: &str) -> String {
    let marker = "C:\\Users\\";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(marker) {
        out.push_str(&rest[..pos]);
        out.push_str(marker);
        out.push_str("[REDACTED]");
        let after = &rest[pos + marker.len()..];
        let skip = after
            .find(|c: char| c == '\\' || c.is_whitespace() || matches!(c, '"' | '\'' | ','))
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'@' && idx > 0 && idx + 1 < bytes.len() {
            let mut local_start = idx;
            while local_start > 0 && is_email_char(bytes[local_start - 1]) {
                local_start -= 1;
            }
            let mut domain_end = idx + 1;
            while domain_end < bytes.len() && is_email_char(bytes[domain_end]) {
                domain_end += 1;
            }
            let local = &input[local_start..idx];
            let domain = &input[idx + 1..domain_end];
            if !local.is_empty()
                && domain.contains('.')
                && !domain.ends_with(".localhost")
                && domain != "localhost"
            {
                let already_pushed = idx - local_start;
                let new_len = out.len().saturating_sub(already_pushed);
                out.truncate(new_len);
                out.push_str("[REDACTED_EMAIL]");
                idx = domain_end;
                continue;
            }
        }
        let ch = input[idx..].chars().next().unwrap_or('\0');
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

const fn is_email_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

pub(super) fn stage_release_assets(
    run_dir: &Path,
    staging_dir: &Path,
    trials: &[Layer3TrialRecord],
    arm_holds: &BTreeMap<String, HoldStatus>,
    release_tag: &str,
    publish_date: IsoDate,
) -> Result<ReleaseAssetManifest, PublishError> {
    std::fs::create_dir_all(staging_dir).map_err(|source| PublishError::Io {
        path: staging_dir.to_path_buf(),
        source,
    })?;

    let held_arms: Vec<&str> = arm_holds
        .iter()
        .filter(|(_, hold)| hold.is_held())
        .map(|(arm, _)| arm.as_str())
        .collect();

    let mut assets = Vec::new();

    // 1. Raw trials archive: withhold held competitors' trials and scrub any secrets/paths.
    let published_trials: Vec<Layer3TrialRecord> = trials
        .iter()
        .filter(|t| !arm_holds.get(&t.key.arm).is_some_and(|h| h.is_held()))
        .cloned()
        .collect();
    let trials_ndjson =
        serialize_ndjson(&published_trials).map_err(|err| PublishError::InvalidRunData {
            reason: format!("serializing staged raw trials NDJSON: {err}"),
        })?;
    let redacted_trials = redact_trace_content(&trials_ndjson);
    let trials_asset_name = "trials-raw.ndjson".to_owned();
    let trials_out_path = staging_dir.join(&trials_asset_name);
    write_text_file(&trials_out_path, &redacted_trials)?;
    assets.push(ReleaseAssetEntry {
        name: trials_asset_name.clone(),
        kind: ReleaseAssetKind::RawTrials,
        sha256: sha256_prefixed(redacted_trials.as_bytes()),
        bytes: u64::try_from(redacted_trials.len()).unwrap_or(0),
        url: format!("{DEFAULT_RELEASE_DOWNLOAD_BASE}/{release_tag}/{trials_asset_name}"),
        redacted: true,
    });

    // 2. Redacted traces under run_dir/traces/ (withholding any trace named for a held arm).
    stage_redacted_dir_assets(
        &run_dir.join("traces"),
        staging_dir,
        "trace-redacted-",
        ReleaseAssetKind::RedactedTrace,
        &held_arms,
        release_tag,
        &mut assets,
    )?;

    // 3. Callgrind outputs under run_dir/callgrind/ (withholding any file named for a held arm).
    stage_redacted_dir_assets(
        &run_dir.join("callgrind"),
        staging_dir,
        "callgrind-",
        ReleaseAssetKind::Callgrind,
        &held_arms,
        release_tag,
        &mut assets,
    )?;

    Ok(ReleaseAssetManifest {
        schema_version: RELEASE_ASSETS_SCHEMA_VERSION.to_owned(),
        release_tag: release_tag.to_owned(),
        published_date: publish_date,
        assets,
    })
}

fn stage_redacted_dir_assets(
    source_dir: &Path,
    staging_dir: &Path,
    asset_prefix: &str,
    kind: ReleaseAssetKind,
    held_arms: &[&str],
    release_tag: &str,
    assets: &mut Vec<ReleaseAssetEntry>,
) -> Result<(), PublishError> {
    if !source_dir.is_dir() {
        return Ok(());
    }
    for source_path in sorted_files_in_dir(source_dir)? {
        let Some(file_name) = source_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_mentions_held_arm(file_name, held_arms) {
            continue;
        }
        let raw = std::fs::read_to_string(&source_path).map_err(|source| PublishError::Io {
            path: source_path.clone(),
            source,
        })?;
        let redacted = redact_trace_content(&raw);
        let asset_name = format!("{asset_prefix}{file_name}");
        let out_path = staging_dir.join(&asset_name);
        write_text_file(&out_path, &redacted)?;
        assets.push(ReleaseAssetEntry {
            name: asset_name.clone(),
            kind,
            sha256: sha256_prefixed(redacted.as_bytes()),
            bytes: u64::try_from(redacted.len()).unwrap_or(0),
            url: format!("{DEFAULT_RELEASE_DOWNLOAD_BASE}/{release_tag}/{asset_name}"),
            redacted: true,
        });
    }
    Ok(())
}

fn file_mentions_held_arm(file_name: &str, held_arms: &[&str]) -> bool {
    let lower = file_name.to_ascii_lowercase();
    held_arms.iter().any(|arm| {
        let arm_lower = arm.to_ascii_lowercase();
        lower.starts_with(&arm_lower)
            || lower.contains(&format!("-{arm_lower}"))
            || lower.contains(&format!("_{arm_lower}"))
    })
}

fn sorted_files_in_dir(dir: &Path) -> Result<Vec<PathBuf>, PublishError> {
    let entries = std::fs::read_dir(dir).map_err(|source| PublishError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PublishError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}
