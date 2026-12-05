//! Protocol wire-byte counts (ADRs 0065 and 0071; issues 1360 and 1531):
//! MCP `tools/list` per profile and named workload tool results, plus
//! Foxhound's counted CLI and Rust / TypeScript / Python SDK scenarios,
//! extracted from committed snapshots on the base and head trees so
//! `xtask perf` compares every counted protocol figure against the base.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::figure::{Figure, Measured};

/// Relative path to the committed per-profile `tools/list` wire-byte snapshot.
pub(crate) const PROFILE_TOOLS_LIST_SNAP: &str =
    "crates/goodfetch-mcp/src/snapshots/goodfetch_mcp__tests__profile_tools_list_bytes.snap";

/// Relative path to the committed Collie named-workload tool-result wire-byte snapshot.
pub(crate) const WORKLOAD_RESULTS_SNAP: &str =
    "crates/goodfetch-mcp/src/snapshots/goodfetch_mcp__tests__workload_tool_result_bytes.snap";

/// Relative path to the committed Foxhound named-workload tool-result wire-byte snapshot.
pub(crate) const FOXHOUND_WORKLOAD_RESULTS_SNAP: &str = "crates/goodfetch-mcp/src/snapshots/goodfetch_mcp__tests__foxhound_workload_tool_result_bytes.snap";

/// Relative path to the committed Foxhound CLI protocol-counts snapshot.
pub(crate) const FOXHOUND_CLI_COUNTS_SNAP: &str = "crates/foxhound/goodfetch-foxhound/tests/it/snapshots/it__crawl_commands__protocol_counts.snap";

/// Committed Foxhound Rust SDK protocol-count insta snapshots: `(scenario, path)`.
pub(crate) const FOXHOUND_RUST_SDK_SNAPS: &[(&str, &str)] = &[
    (
        "connect",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_connect.snap",
    ),
    (
        "start-crawl-records",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_start_crawl_records.snap",
    ),
    (
        "start-crawl-outcomes",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_start_crawl_outcomes.snap",
    ),
    (
        "retry-failed",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_retry_failed.snap",
    ),
    (
        "before-request-hook",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__hooks__hooks_before_request_protocol_counts.snap",
    ),
    (
        "add-seeds-100",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_add_seeds_100.snap",
    ),
    (
        "export-save-as",
        "crates/foxhound/goodfetch-foxhound/tests/it/sdk/snapshots/it__sdk__protocol_counts__protocol_counts_export_save_as.snap",
    ),
];

/// Relative path to the committed Foxhound TypeScript SDK protocol-counts snapshot.
pub(crate) const FOXHOUND_TS_SDK_SNAP: &str =
    "sdks/typescript/foxhound/src/__snapshots__/protocol-counts.test.ts.snap";

/// Relative path to the committed Foxhound Python SDK protocol-counts test file
/// holding inline snapshots.
pub(crate) const FOXHOUND_PY_SDK_SNAP: &str =
    "sdks/python/foxhound/tests/unit/test_foxhound_protocol_counts.py";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    bytes: u64,
}

/// Whether `tree` holds the base MCP protocol wire-byte snapshots.
pub(crate) fn has_snapshots(tree: &Path) -> bool {
    tree.join(PROFILE_TOOLS_LIST_SNAP).is_file() && tree.join(WORKLOAD_RESULTS_SNAP).is_file()
}

/// Extracts all committed protocol wire-byte counts from `tree`'s snapshots
/// (MCP `tools/list` and workload results, plus Foxhound's CLI and Rust /
/// TypeScript / Python SDK counted scenarios when present on `tree`) and writes
/// a JSON report to `report`.
pub(crate) fn extract_tree(tree: &Path, report: &Path) -> Result<PathBuf> {
    let mut entries = BTreeMap::new();

    extract_mcp_profiles(tree, &mut entries)?;
    extract_mcp_workloads(&tree.join(WORKLOAD_RESULTS_SNAP), &mut entries)?;

    let foxhound_mcp = tree.join(FOXHOUND_WORKLOAD_RESULTS_SNAP);
    if foxhound_mcp.is_file() {
        extract_mcp_workloads(&foxhound_mcp, &mut entries)?;
    }

    let cli_snap = tree.join(FOXHOUND_CLI_COUNTS_SNAP);
    if cli_snap.is_file() {
        extract_cli_counts(&cli_snap, &mut entries)?;
    }

    for &(scenario, rel_path) in FOXHOUND_RUST_SDK_SNAPS {
        let path = tree.join(rel_path);
        if path.is_file() {
            extract_rust_sdk_counts(&path, scenario, &mut entries)?;
        }
    }

    let ts_snap = tree.join(FOXHOUND_TS_SDK_SNAP);
    if ts_snap.is_file() {
        extract_ts_sdk_counts(&ts_snap, &mut entries)?;
    }

    let py_snap = tree.join(FOXHOUND_PY_SDK_SNAP);
    if py_snap.is_file() {
        extract_py_sdk_counts(&py_snap, &mut entries)?;
    }

    let list: Vec<Entry> = entries
        .into_iter()
        .map(|(name, bytes)| Entry { name, bytes })
        .collect();
    if let Some(parent) = report.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(report, serde_json::to_vec_pretty(&list)?)
        .with_context(|| format!("writing {}", report.display()))?;
    Ok(report.to_path_buf())
}

fn extract_mcp_profiles(tree: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let profiles = read_insta_json(&tree.join(PROFILE_TOOLS_LIST_SNAP))?;
    let profiles_obj = profiles
        .as_object()
        .ok_or_else(|| anyhow!("profile_tools_list_bytes snapshot must be a JSON object"))?;
    for (product, per_profile) in profiles_obj {
        let Some(map) = per_profile.as_object() else {
            continue;
        };
        for (profile, stats) in map {
            let bytes = stats
                .get("tools_list_bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    anyhow!("missing numeric `tools_list_bytes` for {product}/{profile}")
                })?;
            entries.insert(format!("mcp/tools-list/{product}/{profile}"), bytes);
        }
    }
    Ok(())
}

fn extract_mcp_workloads(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let workloads = read_insta_json(path)?;
    let workloads_obj = workloads
        .as_object()
        .ok_or_else(|| anyhow!("{} snapshot must be a JSON object", path.display()))?;
    for (workload, stats) in workloads_obj {
        let bytes = stats
            .get("wire_bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                anyhow!(
                    "missing numeric `wire_bytes` for workload `{workload}` in {}",
                    path.display()
                )
            })?;
        entries.insert(format!("mcp/tool-result/{workload}"), bytes);
    }
    Ok(())
}

/// Extracts total deterministic wire bytes per CLI command section from
/// `it__crawl_commands__protocol_counts.snap`.
fn extract_cli_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let body = read_insta_body(path)?;
    let mut current: Option<String> = None;
    let mut total: u64 = 0;

    let flush =
        |current: &mut Option<String>, total: &mut u64, entries: &mut BTreeMap<String, u64>| {
            if let Some(section) = current.take()
                && *total > 0
            {
                entries.insert(format!("protocol/cli/foxhound/{section}"), *total);
            }
            *total = 0;
        };

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(&mut current, &mut total, entries);
            continue;
        }
        if current.is_none() {
            let slug = line
                .split_whitespace()
                .map(|part| part.trim_start_matches('-'))
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            current = Some(slug);
            continue;
        }
        if let Some((_, rest)) = line.rsplit_once(", ")
            && let Some(digits) = rest.strip_suffix(" bytes")
            && let Ok(bytes) = digits.parse::<u64>()
        {
            total = total.saturating_add(bytes);
        }
    }
    flush(&mut current, &mut total, entries);
    Ok(())
}

/// Extracts `sent_bytes` and `received_bytes` from a Foxhound Rust SDK
/// `format_frames` insta snapshot.
fn extract_rust_sdk_counts(
    path: &Path,
    scenario: &str,
    entries: &mut BTreeMap<String, u64>,
) -> Result<()> {
    let body = read_insta_body(path)?;
    let totals_line = body
        .lines()
        .find(|line| line.starts_with("totals: "))
        .ok_or_else(|| anyhow!("{} has no `totals:` line", path.display()))?;
    let mut sent = None;
    let mut received = None;
    for token in totals_line.split_whitespace() {
        if let Some(value) = token.strip_prefix("sent_bytes=") {
            sent =
                Some(value.parse::<u64>().with_context(|| {
                    format!("parsing sent_bytes `{value}` in {}", path.display())
                })?);
        } else if let Some(value) = token.strip_prefix("received_bytes=") {
            received = Some(value.parse::<u64>().with_context(|| {
                format!("parsing received_bytes `{value}` in {}", path.display())
            })?);
        }
    }
    let sent = sent.ok_or_else(|| anyhow!("missing `sent_bytes=` in {}", path.display()))?;
    let received =
        received.ok_or_else(|| anyhow!("missing `received_bytes=` in {}", path.display()))?;
    entries.insert(format!("protocol/sdk-rust/foxhound/{scenario}/sent"), sent);
    entries.insert(
        format!("protocol/sdk-rust/foxhound/{scenario}/received"),
        received,
    );
    Ok(())
}

/// Extracts `sent` and `received` wire-byte counts for each named scenario in
/// Vitest's `protocol-counts.test.ts.snap`.
fn extract_ts_sdk_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut current_scenario: Option<String> = None;
    let mut in_bytes = false;
    let mut sent: Option<u64> = None;
    let mut received: Option<u64> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("exports[`")
            && let Some((header, _)) = rest.split_once("`] = `")
            && let Some((_, tail)) = header.rsplit_once(" > ")
        {
            let scenario = tail.strip_suffix(" 1").unwrap_or(tail).trim().to_owned();
            current_scenario = Some(scenario);
            in_bytes = false;
            sent = None;
            received = None;
            continue;
        }
        if current_scenario.is_none() {
            continue;
        }
        if line == "\"bytes\": {" {
            in_bytes = true;
            continue;
        }
        if in_bytes {
            if line.starts_with('}') {
                in_bytes = false;
                if let (Some(scenario), Some(s), Some(r)) =
                    (current_scenario.take(), sent.take(), received.take())
                {
                    entries.insert(
                        format!("protocol/sdk-typescript/foxhound/{scenario}/sent"),
                        s,
                    );
                    entries.insert(
                        format!("protocol/sdk-typescript/foxhound/{scenario}/received"),
                        r,
                    );
                }
            } else if let Some(value) = parse_key_u64(line, "\"sent\":")? {
                sent = Some(value);
            } else if let Some(value) = parse_key_u64(line, "\"received\":")? {
                received = Some(value);
            }
        }
    }
    Ok(())
}

/// Extracts `sent` and `received` wire-byte counts for each
/// `test_<scenario>_protocol_counts` inline snapshot in Python's
/// `test_protocol_counts.py`.
fn extract_py_sdk_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut current_scenario: Option<String> = None;
    let mut in_bytes = false;
    let mut sent: Option<u64> = None;
    let mut received: Option<u64> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("async def test_")
            .or_else(|| line.strip_prefix("def test_"))
            && let Some((stem, _)) = rest.split_once("_protocol_counts(")
        {
            current_scenario = Some(stem.replace('_', "-"));
            in_bytes = false;
            sent = None;
            received = None;
            continue;
        }
        let Some(scenario) = current_scenario.as_ref() else {
            continue;
        };
        // Single-line form: `"bytes": {"sent": 180, "received": 144},`
        if let Some(after) = line.strip_prefix("\"bytes\": {") {
            if let Some((inner, _)) = after.split_once('}') {
                let mut s = None;
                let mut r = None;
                for part in inner.split(',') {
                    let part = part.trim();
                    if let Some(value) = parse_key_u64(part, "\"sent\":")? {
                        s = Some(value);
                    } else if let Some(value) = parse_key_u64(part, "\"received\":")? {
                        r = Some(value);
                    }
                }
                if let (Some(s), Some(r)) = (s, r) {
                    entries.insert(format!("protocol/sdk-python/foxhound/{scenario}/sent"), s);
                    entries.insert(
                        format!("protocol/sdk-python/foxhound/{scenario}/received"),
                        r,
                    );
                    current_scenario = None;
                }
            } else {
                in_bytes = true;
            }
            continue;
        }
        if in_bytes {
            if line.starts_with('}') {
                in_bytes = false;
                if let (Some(scenario), Some(s), Some(r)) =
                    (current_scenario.take(), sent.take(), received.take())
                {
                    entries.insert(format!("protocol/sdk-python/foxhound/{scenario}/sent"), s);
                    entries.insert(
                        format!("protocol/sdk-python/foxhound/{scenario}/received"),
                        r,
                    );
                }
            } else if let Some(value) = parse_key_u64(line, "\"sent\":")? {
                sent = Some(value);
            } else if let Some(value) = parse_key_u64(line, "\"received\":")? {
                received = Some(value);
            }
        }
    }
    Ok(())
}

fn parse_key_u64(line: &str, prefix: &str) -> Result<Option<u64>> {
    let Some(rest) = line.strip_prefix(prefix) else {
        return Ok(None);
    };
    let digits = rest.trim().trim_end_matches(',').trim();
    let parsed = digits
        .parse::<u64>()
        .with_context(|| format!("parsing `{prefix}` value `{digits}`"))?;
    Ok(Some(parsed))
}

fn read_insta_body(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let body = strip_insta_header(&text)
        .ok_or_else(|| anyhow!("{} has no insta snapshot frontmatter", path.display()))?;
    Ok(body.to_owned())
}

fn read_insta_json(path: &Path) -> Result<Value> {
    let body = read_insta_body(path)?;
    serde_json::from_str(&body).with_context(|| format!("parsing JSON body of {}", path.display()))
}

fn strip_insta_header(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let end = rest
        .find("\n---\n")
        .map(|pos| pos + 5)
        .or_else(|| rest.find("\r\n---\r\n").map(|pos| pos + 7))?;
    Some(&rest[end..])
}

fn entries(path: &Path) -> Result<BTreeMap<String, u64>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let entries: Vec<Entry> =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.name, entry.bytes))
        .collect())
}

/// The subjects of the entries of the report at `path`.
pub(crate) fn entry_subjects(path: &Path) -> Result<BTreeSet<String>> {
    Ok(entries(path)?.into_keys().collect())
}

/// Every head protocol count, paired with the base's count for the same
/// subject when a base report is given.
pub(crate) fn read(base: Option<&Path>, head: &Path) -> Result<Vec<Measured>> {
    let base = base.map(entries).transpose()?.unwrap_or_default();
    Ok(entries(head)?
        .into_iter()
        .map(|(subject, bytes)| Measured {
            base: base.get(&subject).copied(),
            subject,
            figure: Figure::WireBytes,
            head: bytes,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::compare::{self, Verdict};

    #[test]
    fn extracts_and_compares_mcp_protocol_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_report = dir.path().join("protocol-base.json");
        let head_report = dir.path().join("protocol-head.json");

        // Extract real committed snapshots from the repository root.
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        assert!(has_snapshots(repo_root));
        extract_tree(repo_root, &base_report).expect("extract base");

        let mut base_entries: Vec<Entry> =
            serde_json::from_slice(&std::fs::read(&base_report).unwrap()).unwrap();
        assert!(
            base_entries
                .iter()
                .any(|e| e.name == "mcp/tools-list/collie/browser"),
            "expected collie browser tools/list entry"
        );
        assert!(
            base_entries
                .iter()
                .any(|e| e.name == "mcp/tool-result/run_start"),
            "expected run_start workload entry"
        );

        // Increase one entry by +10% to prove `compare::row` trips past the +5% budget.
        for entry in &mut base_entries {
            if entry.name == "mcp/tool-result/run_start" {
                entry.bytes = entry.bytes.saturating_mul(110) / 100 + 1;
            }
        }
        std::fs::write(
            &head_report,
            serde_json::to_vec_pretty(&base_entries).unwrap(),
        )
        .unwrap();

        let measured = read(Some(&base_report), &head_report).expect("read protocol counts");
        let rows: Vec<_> = measured.into_iter().map(compare::row).collect();
        let run_start = rows
            .iter()
            .find(|row| row.measured.subject == "mcp/tool-result/run_start")
            .expect("run_start row");
        assert_eq!(run_start.verdict, Verdict::Tripped);

        let browser = rows
            .iter()
            .find(|row| row.measured.subject == "mcp/tools-list/collie/browser")
            .expect("browser row");
        assert_eq!(browser.verdict, Verdict::Within);
    }

    #[test]
    fn extracts_and_compares_all_foxhound_protocol_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_report = dir.path().join("protocol-base.json");
        let head_report = dir.path().join("protocol-head.json");

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        extract_tree(repo_root, &base_report).expect("extract base");

        let mut base_entries: Vec<Entry> =
            serde_json::from_slice(&std::fs::read(&base_report).unwrap()).unwrap();
        let by_name: BTreeMap<String, u64> = base_entries
            .iter()
            .map(|e| (e.name.clone(), e.bytes))
            .collect();

        let required_mcp = [
            "mcp/tools-list/foxhound/crawl",
            "mcp/tools-list/foxhound/data",
            "mcp/tool-result/crawl_start",
            "mcp/tool-result/run_records",
            "mcp/tool-result/run_outcomes",
        ];
        for subject in required_mcp {
            assert!(
                by_name.get(subject).copied().unwrap_or(0) > 0,
                "missing or zero MCP Foxhound figure `{subject}`"
            );
        }

        let required_cli = [
            "protocol/cli/foxhound/crawl-start-follow",
            "protocol/cli/foxhound/run-records",
        ];
        for subject in required_cli {
            assert!(
                by_name.get(subject).copied().unwrap_or(0) > 0,
                "missing or zero CLI Foxhound figure `{subject}`"
            );
        }

        let scenarios = [
            "connect",
            "start-crawl-records",
            "start-crawl-outcomes",
            "retry-failed",
            "before-request-hook",
            "add-seeds-100",
            "export-save-as",
        ];
        for sdk in ["sdk-rust", "sdk-typescript", "sdk-python"] {
            for scenario in scenarios {
                for dir_label in ["sent", "received"] {
                    let subject = format!("protocol/{sdk}/foxhound/{scenario}/{dir_label}");
                    assert!(
                        by_name.get(&subject).copied().unwrap_or(0) > 0,
                        "missing or zero Foxhound SDK figure `{subject}`"
                    );
                }
            }
        }

        // Increase one Foxhound entry by +10% and prove `compare::row` trips.
        for entry in &mut base_entries {
            if entry.name == "protocol/sdk-typescript/foxhound/start-crawl-records/sent" {
                entry.bytes = entry.bytes.saturating_mul(110) / 100 + 1;
            }
        }
        std::fs::write(
            &head_report,
            serde_json::to_vec_pretty(&base_entries).unwrap(),
        )
        .unwrap();

        let measured = read(Some(&base_report), &head_report).expect("read protocol counts");
        let rows: Vec<_> = measured.into_iter().map(compare::row).collect();
        let tripped = rows
            .iter()
            .find(|row| {
                row.measured.subject == "protocol/sdk-typescript/foxhound/start-crawl-records/sent"
            })
            .expect("tripped row");
        assert_eq!(tripped.verdict, Verdict::Tripped);

        let unchanged = rows
            .iter()
            .find(|row| row.measured.subject == "mcp/tools-list/foxhound/crawl")
            .expect("unchanged row");
        assert_eq!(unchanged.verdict, Verdict::Within);
    }
}
