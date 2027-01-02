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

const TRACE_PREFIX: &str = "trace-redacted-";
const CALLGRIND_PREFIX: &str = "callgrind-";

pub(super) fn stage_release_assets(
    run_dir: &Path,
    output_dir: &Path,
    trials: &[Layer3TrialRecord],
    arm_holds: &BTreeMap<String, HoldStatus>,
    release_tag: &str,
    publish_date: IsoDate,
) -> Result<ReleaseAssetManifest, PublishError> {
    std::fs::create_dir_all(output_dir).map_err(|source| PublishError::Io {
        path: output_dir.to_path_buf(),
        source,
    })?;
    // Prepare the complete edition before touching any existing release assets.
    let staging = tempfile::tempdir_in(output_dir).map_err(|source| PublishError::Io {
        path: output_dir.to_path_buf(),
        source,
    })?;
    let staging_dir = staging.path();
    let partial = arm_holds
        .values()
        .any(|hold| hold.is_held())
        .then_some(arm_holds);
    let mut assets = Vec::new();

    // 1. Raw trials archive: withhold held competitors' trials and scrub any secrets/paths.
    let published_trials: Vec<Layer3TrialRecord> = trials
        .iter()
        .filter(|t| arm_holds.get(&t.key.arm) == Some(&HoldStatus::Published))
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

    // 2. A partial edition can include only traces attributable to a disclosed arm.
    stage_redacted_dir_assets(
        &run_dir.join("traces"),
        staging_dir,
        TRACE_PREFIX,
        ReleaseAssetKind::RedactedTrace,
        partial,
        release_tag,
        &mut assets,
    )?;

    // 3. Callgrind output follows the same disclosure policy as traces.
    stage_redacted_dir_assets(
        &run_dir.join("callgrind"),
        staging_dir,
        CALLGRIND_PREFIX,
        ReleaseAssetKind::Callgrind,
        partial,
        release_tag,
        &mut assets,
    )?;

    if partial.is_some() {
        reject_stale_traces(output_dir, staging_dir)?;
    }
    for asset in &assets {
        let path = output_dir.join(&asset.name);
        std::fs::rename(staging_dir.join(&asset.name), &path)
            .map_err(|source| PublishError::Io { path, source })?;
    }
    Ok(ReleaseAssetManifest {
        schema_version: RELEASE_ASSETS_SCHEMA_VERSION.to_owned(),
        release_tag: release_tag.to_owned(),
        published_date: publish_date,
        assets,
    })
}

fn reject_stale_traces(output_dir: &Path, staging_dir: &Path) -> Result<(), PublishError> {
    for path in sorted_files_in_dir(output_dir)? {
        if let Some(name) = path.file_name().and_then(|name| name.to_str())
            && (name.starts_with(TRACE_PREFIX) || name.starts_with(CALLGRIND_PREFIX))
            && !staging_dir.join(name).is_file()
        {
            return Err(PublishError::NotPublishable {
                reason: format!(
                    "stale asset `{name}` in a partial edition. Choose a clean --assets-out directory"
                ),
            });
        }
    }
    Ok(())
}

fn stage_redacted_dir_assets(
    source_dir: &Path,
    staging_dir: &Path,
    asset_prefix: &str,
    kind: ReleaseAssetKind,
    partial: Option<&BTreeMap<String, HoldStatus>>,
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
        if source_path.is_symlink()
            || partial.is_some_and(|arms| !has_public_owner(file_name, arms))
        {
            continue;
        }
        let raw = std::fs::read_to_string(&source_path).map_err(|source| PublishError::Io {
            path: source_path.clone(),
            source,
        })?;
        if partial.is_some_and(|arms| mentions_held_arm(&raw, arms)) {
            continue;
        }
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

// Only `<arm>.<ext>` and `<arm>-raw.<ext>` identify one owner. Exact matching
// keeps e.g. Firecrawl and Firecrawl Local independent during review.
fn has_public_owner(file_name: &str, arms: &BTreeMap<String, HoldStatus>) -> bool {
    if mentions_held_arm(file_name, arms) {
        return false;
    }
    let Some(stem) = Path::new(file_name).file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    arms.get(stem)
        .or_else(|| arms.get(stem.strip_suffix("-raw")?))
        == Some(&HoldStatus::Published)
}

fn mentions_held_arm(raw: &str, arms: &BTreeMap<String, HoldStatus>) -> bool {
    raw.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '@'))
        .filter(|token| !token.is_empty())
        .any(|token| {
            arms.iter()
                .any(|(name, status)| status.is_held() && name.eq_ignore_ascii_case(token))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_staged_assets(manifest: ReleaseAssetManifest, output: &Path, expected: &[&str]) {
        let mut listed: Vec<_> = manifest
            .assets
            .into_iter()
            .map(|asset| asset.name)
            .collect();
        let mut staged: Vec<_> = std::fs::read_dir(output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        listed.sort_unstable();
        staged.sort_unstable();
        assert_eq!(listed, expected);
        assert_eq!(staged, expected);
    }

    /// Covers: story:2-24, story:2-64
    #[rstest::rstest]
    #[case::local_cleared(
        "firecrawl-local",
        "firecrawl",
        &[
            "callgrind-firecrawl-local-raw.out",
            "trace-redacted-firecrawl-local-raw.out",
            "trials-raw.ndjson",
        ],
        &[
            "callgrind-combined.log",
            "callgrind-firecrawl-local+firecrawl.out",
            "callgrind-firecrawl-local-raw.out",
            "callgrind-firecrawl-local.firecrawl",
            "callgrind-firecrawl-local.json",
            "callgrind-firecrawl.out",
            "callgrind-trace.firecrawl.log",
            "trace-redacted-combined.log",
            "trace-redacted-firecrawl-local+firecrawl.out",
            "trace-redacted-firecrawl-local-raw.out",
            "trace-redacted-firecrawl-local.firecrawl",
            "trace-redacted-firecrawl-local.json",
            "trace-redacted-firecrawl.out",
            "trace-redacted-trace.firecrawl.log",
            "trials-raw.ndjson",
        ],
    )]
    #[case::hosted_cleared(
        "firecrawl",
        "firecrawl-local",
        &[
            "callgrind-firecrawl-raw.out",
            "trace-redacted-firecrawl-raw.out",
            "trials-raw.ndjson",
        ],
        &[
            "callgrind-combined.log",
            "callgrind-firecrawl+firecrawl-local.out",
            "callgrind-firecrawl-local.out",
            "callgrind-firecrawl-raw.out",
            "callgrind-firecrawl.firecrawl-local",
            "callgrind-firecrawl.json",
            "callgrind-trace.firecrawl-local.log",
            "trace-redacted-combined.log",
            "trace-redacted-firecrawl+firecrawl-local.out",
            "trace-redacted-firecrawl-local.out",
            "trace-redacted-firecrawl-raw.out",
            "trace-redacted-firecrawl.firecrawl-local",
            "trace-redacted-firecrawl.json",
            "trace-redacted-trace.firecrawl-local.log",
            "trials-raw.ndjson",
        ],
    )]
    fn release_assets_follow_only_the_disclosed_arm(
        #[case] public: &str,
        #[case] held: &str,
        #[case] under_review: &[&str],
        #[case] after_review: &[&str],
    ) {
        let run = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let date = IsoDate::parse("2026-12-01").unwrap();
        let mut holds = BTreeMap::from([
            (public.to_owned(), HoldStatus::Published),
            (
                held.to_owned(),
                HoldStatus::HeldUntil {
                    until: date.add_days(1),
                },
            ),
        ]);
        for dir in ["traces", "callgrind"] {
            let source = run.path().join(dir);
            std::fs::create_dir(&source).unwrap();
            for (file, contents) in [
                (format!("{public}-raw.out"), format!("arm={public}\n")),
                (format!("{held}.out"), "held".to_owned()),
                (format!("trace.{held}.log"), "held".to_owned()),
                (format!("{public}+{held}.out"), "mixed".to_owned()),
                (format!("{public}.{held}"), "mixed".to_owned()),
                (
                    format!("{public}.json"),
                    format!(r#"{{"arm":"{}"}}"#, held.to_ascii_uppercase()),
                ),
                ("combined.log".to_owned(), "unattributed".to_owned()),
            ] {
                std::fs::write(source.join(file), contents).unwrap();
            }
        }

        let partial = stage_release_assets(run.path(), output.path(), &[], &holds, "v1", date)
            .expect("stage eligible raw assets");
        assert_staged_assets(partial, output.path(), under_review);

        holds.insert(held.to_owned(), HoldStatus::Published);
        let full = stage_release_assets(
            run.path(),
            output.path(),
            &[],
            &holds,
            "v1",
            date.add_days(1),
        )
        .expect("stage all assets after review");
        assert_staged_assets(full, output.path(), after_review);
    }

    /// Covers: story:2-24
    #[test]
    fn stale_assets_cannot_enter_a_later_held_edition() {
        let run = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let date = IsoDate::parse("2026-12-01").unwrap();
        let holds = BTreeMap::from([("spider".to_owned(), HoldStatus::HeldNotAnnounced)]);
        let prior = output.path().join("trace-redacted-spider.log");
        std::fs::write(&prior, "older edition").unwrap();
        let result = stage_release_assets(run.path(), output.path(), &[], &holds, "v1", date);
        assert!(matches!(result, Err(PublishError::NotPublishable { .. })));
        assert_eq!(std::fs::read_to_string(prior).unwrap(), "older edition");
        assert!(!output.path().join("trials-raw.ndjson").exists());
    }
}
