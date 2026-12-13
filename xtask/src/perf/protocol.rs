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

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::figure::{Figure, HeadValue, Measured};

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

fn insert_unique(entries: &mut BTreeMap<String, u64>, key: String, bytes: u64) -> Result<()> {
    match entries.entry(key) {
        std::collections::btree_map::Entry::Vacant(slot) => {
            slot.insert(bytes);
            Ok(())
        }
        std::collections::btree_map::Entry::Occupied(slot) => {
            bail!("duplicate protocol figure `{}`", slot.key());
        }
    }
}

fn extract_mcp_profiles(tree: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let path = tree.join(PROFILE_TOOLS_LIST_SNAP);
    let profiles = read_insta_json(&path)?;
    let profiles_obj = profiles
        .as_object()
        .ok_or_else(|| anyhow!("profile_tools_list_bytes snapshot must be a JSON object"))?;
    let mut extracted = 0usize;
    for (product, per_profile) in profiles_obj {
        let map = per_profile.as_object().ok_or_else(|| {
            anyhow!(
                "product `{product}` in {} must be a JSON object",
                path.display()
            )
        })?;
        for (profile, stats) in map {
            let bytes = stats
                .get("tools_list_bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    anyhow!("missing numeric `tools_list_bytes` for {product}/{profile}")
                })?;
            insert_unique(
                entries,
                format!("mcp/tools-list/{product}/{profile}"),
                bytes,
            )?;
            extracted += 1;
        }
    }
    if extracted == 0 {
        bail!("{} yielded 0 MCP profile entries", path.display());
    }
    Ok(())
}

fn extract_mcp_workloads(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let workloads = read_insta_json(path)?;
    let workloads_obj = workloads
        .as_object()
        .ok_or_else(|| anyhow!("{} snapshot must be a JSON object", path.display()))?;
    let mut extracted = 0usize;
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
        insert_unique(entries, format!("mcp/tool-result/{workload}"), bytes)?;
        extracted += 1;
    }
    if extracted == 0 {
        bail!("{} yielded 0 MCP workload entries", path.display());
    }
    Ok(())
}

/// Extracts total deterministic wire bytes per CLI command section from
/// `it__crawl_commands__protocol_counts.snap`.
fn extract_cli_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let body = read_insta_body(path)?;
    let mut current: Option<String> = None;
    let mut total: u64 = 0;
    let mut byte_lines: usize = 0;
    let mut sections: usize = 0;

    let flush = |current: &mut Option<String>,
                 total: &mut u64,
                 byte_lines: &mut usize,
                 sections: &mut usize,
                 entries: &mut BTreeMap<String, u64>|
     -> Result<()> {
        if let Some(section) = current.take() {
            if *byte_lines == 0 {
                bail!(
                    "CLI section `{section}` in {} had 0 byte lines",
                    path.display()
                );
            }
            insert_unique(entries, format!("protocol/cli/foxhound/{section}"), *total)?;
            *sections += 1;
        }
        *total = 0;
        *byte_lines = 0;
        Ok(())
    };

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(
                &mut current,
                &mut total,
                &mut byte_lines,
                &mut sections,
                entries,
            )?;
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
        {
            let bytes = digits
                .parse::<u64>()
                .with_context(|| format!("parsing byte count `{digits}` in {}", path.display()))?;
            total = total.saturating_add(bytes);
            byte_lines += 1;
        }
    }
    flush(
        &mut current,
        &mut total,
        &mut byte_lines,
        &mut sections,
        entries,
    )?;
    if sections == 0 {
        bail!("{} yielded 0 CLI protocol-count sections", path.display());
    }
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
    insert_unique(
        entries,
        format!("protocol/sdk-rust/foxhound/{scenario}/sent"),
        sent,
    )?;
    insert_unique(
        entries,
        format!("protocol/sdk-rust/foxhound/{scenario}/received"),
        received,
    )?;
    Ok(())
}

/// Stateful parser for a `"bytes": { "sent": <u64>, "received": <u64> }` block
/// in either single-line or multi-line form.
struct BytesBlock {
    accept_single_quotes: bool,
    in_block: bool,
    sent: Option<u64>,
    received: Option<u64>,
}

impl BytesBlock {
    fn new(accept_single_quotes: bool) -> Self {
        Self {
            accept_single_quotes,
            in_block: false,
            sent: None,
            received: None,
        }
    }

    fn reset(&mut self) {
        self.in_block = false;
        self.sent = None;
        self.received = None;
    }

    fn feed(&mut self, line: &str, context: &str) -> Result<Option<(u64, u64)>> {
        if !self.in_block {
            let Some(after_colon) = strip_quoted_key(line, "bytes", self.accept_single_quotes)
            else {
                return Ok(None);
            };
            let Some(after_open) = after_colon.strip_prefix('{') else {
                return Ok(None);
            };
            if let Some((inner, _)) = after_open.split_once('}') {
                let (mut sent, mut received) = (None, None);
                for part in inner.split(',') {
                    self.record_field(part.trim(), &mut sent, &mut received, context)?;
                }
                let sent =
                    sent.ok_or_else(|| anyhow!("missing `sent` in `bytes` block for {context}"))?;
                let received = received
                    .ok_or_else(|| anyhow!("missing `received` in `bytes` block for {context}"))?;
                return Ok(Some((sent, received)));
            }
            self.in_block = true;
            return Ok(None);
        }

        if line.starts_with('}') {
            self.in_block = false;
            let sent = self
                .sent
                .take()
                .ok_or_else(|| anyhow!("missing `sent` in `bytes` block for {context}"))?;
            let received = self
                .received
                .take()
                .ok_or_else(|| anyhow!("missing `received` in `bytes` block for {context}"))?;
            return Ok(Some((sent, received)));
        }

        let mut sent = self.sent;
        let mut received = self.received;
        self.record_field(line, &mut sent, &mut received, context)?;
        self.sent = sent;
        self.received = received;
        Ok(None)
    }

    fn record_field(
        &self,
        segment: &str,
        sent: &mut Option<u64>,
        received: &mut Option<u64>,
        context: &str,
    ) -> Result<()> {
        if let Some(value) = parse_quoted_u64(segment, "sent", self.accept_single_quotes)? {
            if sent.replace(value).is_some() {
                bail!("duplicate `sent` in `bytes` block for {context}");
            }
        } else if let Some(value) =
            parse_quoted_u64(segment, "received", self.accept_single_quotes)?
            && received.replace(value).is_some()
        {
            bail!("duplicate `received` in `bytes` block for {context}");
        }
        Ok(())
    }
}

/// Extracts `sent` and `received` wire-byte counts for each named scenario in
/// Vitest's `protocol-counts.test.ts.snap`.
fn extract_ts_sdk_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut current_scenario: Option<String> = None;
    let mut block = BytesBlock::new(false);
    let mut extracted = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("exports[`")
            && let Some((header, _)) = rest.split_once("`] = `")
            && let Some((_, tail)) = header.rsplit_once(" > ")
        {
            if let Some(prev) = current_scenario.take() {
                bail!(
                    "scenario `{prev}` in {} lacked `bytes` sent/received",
                    path.display()
                );
            }
            let scenario = tail.strip_suffix(" 1").unwrap_or(tail).trim().to_owned();
            current_scenario = Some(scenario);
            block.reset();
            continue;
        }
        let Some(scenario) = current_scenario.as_deref() else {
            continue;
        };
        let context = format!("{}:{scenario}", path.display());
        if let Some((sent, received)) = block.feed(line, &context)? {
            let scenario = current_scenario
                .take()
                .expect("invariant: current_scenario is Some");
            insert_unique(
                entries,
                format!("protocol/sdk-typescript/foxhound/{scenario}/sent"),
                sent,
            )?;
            insert_unique(
                entries,
                format!("protocol/sdk-typescript/foxhound/{scenario}/received"),
                received,
            )?;
            extracted += 1;
        }
    }
    if let Some(prev) = current_scenario {
        bail!(
            "scenario `{prev}` in {} lacked `bytes` sent/received",
            path.display()
        );
    }
    if extracted == 0 {
        bail!(
            "{} yielded 0 TypeScript SDK protocol-count entries",
            path.display()
        );
    }
    Ok(())
}

/// Extracts `sent` and `received` wire-byte counts for each
/// `test_<scenario>_protocol_counts` inline snapshot in Python's
/// `test_foxhound_protocol_counts.py`.
fn extract_py_sdk_counts(path: &Path, entries: &mut BTreeMap<String, u64>) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut current_scenario: Option<String> = None;
    let mut in_snapshot = false;
    let mut block = BytesBlock::new(true);
    let mut extracted = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("async def test_")
            .or_else(|| line.strip_prefix("def test_"))
            && let Some((stem, _)) = rest.split_once("_protocol_counts(")
        {
            if let Some(prev) = current_scenario.take() {
                bail!(
                    "scenario `{prev}` in {} lacked `bytes` sent/received",
                    path.display()
                );
            }
            current_scenario = Some(stem.replace('_', "-"));
            in_snapshot = false;
            block.reset();
            continue;
        }
        let Some(scenario) = current_scenario.as_deref() else {
            continue;
        };
        let to_parse = if in_snapshot {
            line
        } else if let Some((_, after)) = line.split_once("snapshot(") {
            in_snapshot = true;
            after.trim().trim_start_matches('{').trim()
        } else {
            continue;
        };
        let context = format!("{}:{scenario}", path.display());
        if let Some((sent, received)) = block.feed(to_parse, &context)? {
            let scenario = current_scenario
                .take()
                .expect("invariant: current_scenario is Some");
            in_snapshot = false;
            insert_unique(
                entries,
                format!("protocol/sdk-python/foxhound/{scenario}/sent"),
                sent,
            )?;
            insert_unique(
                entries,
                format!("protocol/sdk-python/foxhound/{scenario}/received"),
                received,
            )?;
            extracted += 1;
        }
    }
    if let Some(prev) = current_scenario {
        bail!(
            "scenario `{prev}` in {} lacked `bytes` sent/received",
            path.display()
        );
    }
    if extracted == 0 {
        bail!(
            "{} yielded 0 Python SDK protocol-count entries",
            path.display()
        );
    }
    Ok(())
}

fn strip_quoted_key<'a>(line: &'a str, key: &str, accept_single_quotes: bool) -> Option<&'a str> {
    let rest = line
        .strip_prefix('"')
        .and_then(|s| s.strip_prefix(key))
        .and_then(|s| s.strip_prefix('"'))
        .or_else(|| {
            accept_single_quotes
                .then(|| {
                    line.strip_prefix('\'')
                        .and_then(|s| s.strip_prefix(key))
                        .and_then(|s| s.strip_prefix('\''))
                })
                .flatten()
        })?;
    Some(rest.trim_start().strip_prefix(':')?.trim_start())
}

fn parse_quoted_u64(line: &str, key: &str, accept_single_quotes: bool) -> Result<Option<u64>> {
    let Some(rest) = strip_quoted_key(line, key, accept_single_quotes) else {
        return Ok(None);
    };
    let digits = rest.trim().trim_end_matches(',').trim();
    let parsed = digits
        .parse::<u64>()
        .with_context(|| format!("parsing `{key}` value `{digits}`"))?;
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
    if let Some(rest) = text.strip_prefix("---\r\n") {
        let end = rest.find("\r\n---\r\n")? + 7;
        Some(&rest[end..])
    } else if let Some(rest) = text.strip_prefix("---\n") {
        let end = rest.find("\n---\n")? + 5;
        Some(&rest[end..])
    } else {
        None
    }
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
/// subject when a base report is given; base entries absent from head are
/// emitted with [`HeadValue::Removed`].
pub(crate) fn read(base: Option<&Path>, head: &Path) -> Result<Vec<Measured>> {
    let base = base.map(entries).transpose()?.unwrap_or_default();
    let head = entries(head)?;
    let mut measured: Vec<Measured> = head
        .iter()
        .map(|(subject, &bytes)| Measured {
            base: base.get(subject).copied(),
            subject: subject.clone(),
            figure: Figure::WireBytes,
            head: HeadValue::Measured(bytes),
        })
        .collect();
    for (subject, base_bytes) in base {
        if !head.contains_key(&subject) {
            measured.push(Measured {
                subject,
                figure: Figure::WireBytes,
                base: Some(base_bytes),
                head: HeadValue::Removed,
            });
        }
    }
    Ok(measured)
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
            "mcp/tool-result/dataset_query",
        ];
        for subject in required_mcp {
            assert!(
                by_name.get(subject).copied().unwrap_or(0) > 0,
                "missing or zero MCP Foxhound figure `{subject}`"
            );
        }

        let required_cli = [
            "protocol/cli/foxhound/crawl-start-follow",
            "protocol/cli/foxhound/run-outcomes-follow",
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

    fn write_fixture(dir: &Path, rel: &str, contents: &str) -> PathBuf {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn strip_insta_header_matches_closing_delimiter_to_opening_line_ending() {
        let crlf_with_lf_body = "---\r\nsource: foo.rs\r\n---\r\nline1\n---\nline2\r\n";
        assert_eq!(
            strip_insta_header(crlf_with_lf_body),
            Some("line1\n---\nline2\r\n")
        );

        let lf_with_crlf_body = "---\nsource: foo.rs\n---\nline1\r\n---\r\nline2\n";
        assert_eq!(
            strip_insta_header(lf_with_crlf_body),
            Some("line1\r\n---\r\nline2\n")
        );

        let mismatched = "---\r\nsource: foo.rs\n---\nbody";
        assert_eq!(strip_insta_header(mismatched), None);
    }

    #[test]
    fn extract_mcp_profiles_rejects_non_object_product_and_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(
            dir.path(),
            PROFILE_TOOLS_LIST_SNAP,
            "---\nsource: test\n---\n{\"collie\": 42}\n",
        );
        let mut entries = BTreeMap::new();
        assert!(extract_mcp_profiles(dir.path(), &mut entries).is_err());

        write_fixture(
            dir.path(),
            PROFILE_TOOLS_LIST_SNAP,
            "---\nsource: test\n---\n{}\n",
        );
        let mut empty_entries = BTreeMap::new();
        assert!(extract_mcp_profiles(dir.path(), &mut empty_entries).is_err());
    }

    #[test]
    fn extract_cli_counts_rejects_empty_zero_byte_duplicate_and_bad_u64() {
        let dir = tempfile::tempdir().unwrap();

        let empty = write_fixture(dir.path(), "empty.snap", "---\nsource: t\n---\n\n");
        assert!(extract_cli_counts(&empty, &mut BTreeMap::new()).is_err());

        let zero_bytes = write_fixture(
            dir.path(),
            "zero.snap",
            "---\nsource: t\n---\ncrawl start --follow\nN x received response\n",
        );
        assert!(extract_cli_counts(&zero_bytes, &mut BTreeMap::new()).is_err());

        let bad_u64 = write_fixture(
            dir.path(),
            "bad.snap",
            "---\nsource: t\n---\nrun records\n1 x sent request hello, nope bytes\n",
        );
        assert!(extract_cli_counts(&bad_u64, &mut BTreeMap::new()).is_err());

        let dup = write_fixture(
            dir.path(),
            "dup.snap",
            "---\nsource: t\n---\nrun records\n1 x sent request hello, 10 bytes\n\nrun records\n1 x sent request hello, 20 bytes\n",
        );
        assert!(extract_cli_counts(&dup, &mut BTreeMap::new()).is_err());
    }

    #[test]
    fn extract_ts_sdk_counts_supports_single_line_and_rejects_malformed_or_duplicate() {
        let dir = tempfile::tempdir().unwrap();

        let single_line = write_fixture(
            dir.path(),
            "single.snap",
            "exports[`suite > connect 1`] = `\n{\n  \"bytes\": { \"sent\": 187, \"received\": 144 },\n}\n`;\n",
        );
        let mut parsed = BTreeMap::new();
        extract_ts_sdk_counts(&single_line, &mut parsed).expect("single-line TS bytes");
        assert_eq!(parsed["protocol/sdk-typescript/foxhound/connect/sent"], 187);
        assert_eq!(
            parsed["protocol/sdk-typescript/foxhound/connect/received"],
            144
        );

        let empty = write_fixture(dir.path(), "empty.snap", "// empty\n");
        assert!(extract_ts_sdk_counts(&empty, &mut BTreeMap::new()).is_err());

        let missing_received = write_fixture(
            dir.path(),
            "missing.snap",
            "exports[`suite > connect 1`] = `\n{\n  \"bytes\": {\n    \"sent\": 187,\n  },\n}\n`;\n",
        );
        assert!(extract_ts_sdk_counts(&missing_received, &mut BTreeMap::new()).is_err());

        let missing_block = write_fixture(
            dir.path(),
            "noblock.snap",
            "exports[`suite > connect 1`] = `\n{\n  \"answers\": 1,\n}\n`;\n",
        );
        assert!(extract_ts_sdk_counts(&missing_block, &mut BTreeMap::new()).is_err());

        let dup = write_fixture(
            dir.path(),
            "dup.snap",
            "exports[`suite > connect 1`] = `\n{\n  \"bytes\": { \"sent\": 10, \"received\": 20 },\n}\n`;\nexports[`suite > connect 1`] = `\n{\n  \"bytes\": { \"sent\": 30, \"received\": 40 },\n}\n`;\n",
        );
        assert!(extract_ts_sdk_counts(&dup, &mut BTreeMap::new()).is_err());
    }

    #[test]
    fn extract_py_sdk_counts_waits_for_snapshot_handles_quotes_and_rejects_errors() {
        let dir = tempfile::tempdir().unwrap();

        let py = write_fixture(
            dir.path(),
            "good.py",
            r#"
async def test_connect_protocol_counts() -> None:
    fixture = '"bytes": {"sent": 9999, "received": 9999}'
    assert protocol_counts(played.messages) == snapshot(
        {
            'bytes': {'sent': 180, 'received': 144},
        }
    )

def test_retry_failed_protocol_counts() -> None:
    assert protocol_counts(played.messages) == snapshot(
        {
            'bytes': {
                'sent': 485,
                'received': 522,
            },
        }
    )
"#,
        );
        let mut parsed = BTreeMap::new();
        extract_py_sdk_counts(&py, &mut parsed).expect("valid Python snapshots");
        assert_eq!(parsed["protocol/sdk-python/foxhound/connect/sent"], 180);
        assert_eq!(parsed["protocol/sdk-python/foxhound/connect/received"], 144);
        assert_eq!(
            parsed["protocol/sdk-python/foxhound/retry-failed/sent"],
            485
        );
        assert_eq!(
            parsed["protocol/sdk-python/foxhound/retry-failed/received"],
            522
        );

        let empty = write_fixture(dir.path(), "empty.py", "# nothing here\n");
        assert!(extract_py_sdk_counts(&empty, &mut BTreeMap::new()).is_err());

        let missing = write_fixture(
            dir.path(),
            "missing.py",
            "async def test_connect_protocol_counts() -> None:\n    assert True\n",
        );
        assert!(extract_py_sdk_counts(&missing, &mut BTreeMap::new()).is_err());

        let pre_snapshot_only = write_fixture(
            dir.path(),
            "pre.py",
            "async def test_connect_protocol_counts() -> None:\n    x = {\"bytes\": {\"sent\": 1, \"received\": 2}}\n    assert x\n",
        );
        assert!(extract_py_sdk_counts(&pre_snapshot_only, &mut BTreeMap::new()).is_err());

        let dup = write_fixture(
            dir.path(),
            "dup.py",
            "def test_connect_protocol_counts() -> None:\n    assert x == snapshot({'bytes': {'sent': 1, 'received': 2}})\ndef test_connect_protocol_counts() -> None:\n    assert x == snapshot({'bytes': {'sent': 3, 'received': 4}})\n",
        );
        assert!(extract_py_sdk_counts(&dup, &mut BTreeMap::new()).is_err());
    }

    #[test]
    fn protocol_comparison_emits_removed_and_missing_verdicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_report = dir.path().join("protocol-base.json");
        let head_report = dir.path().join("protocol-head.json");
        let base_entries = vec![
            Entry {
                name: "mcp/tools-list/collie/browser".to_owned(),
                bytes: 2_000,
            },
            Entry {
                name: "mcp/tool-result/removed_workload".to_owned(),
                bytes: 4_500,
            },
        ];
        let head_entries = vec![Entry {
            name: "mcp/tools-list/collie/browser".to_owned(),
            bytes: 2_000,
        }];
        std::fs::write(
            &base_report,
            serde_json::to_vec_pretty(&base_entries).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &head_report,
            serde_json::to_vec_pretty(&head_entries).unwrap(),
        )
        .unwrap();

        let mut measured = read(Some(&base_report), &head_report).expect("read protocol counts");
        compare::apply_expected(
            &mut measured,
            &[(
                "mcp/tool-result/expected_missing".to_owned(),
                Figure::WireBytes,
            )],
        );
        let rows: Vec<_> = measured.into_iter().map(compare::row).collect();

        let removed = rows
            .iter()
            .find(|row| row.measured.subject == "mcp/tool-result/removed_workload")
            .expect("removed protocol row");
        assert_eq!(removed.verdict, Verdict::Removed);
        assert_eq!(removed.measured.base, Some(4_500));
        assert_eq!(removed.measured.head, HeadValue::Removed);

        let missing = rows
            .iter()
            .find(|row| row.measured.subject == "mcp/tool-result/expected_missing")
            .expect("missing protocol row");
        assert_eq!(missing.verdict, Verdict::Missing);
        assert_eq!(missing.measured.base, None);
        assert_eq!(missing.measured.head, HeadValue::Missing);
    }
}
