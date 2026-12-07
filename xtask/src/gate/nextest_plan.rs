//! Build-once `cargo-nextest` LPT scheduling and decoupled `cargo-insta`
//! snapshot-reference union checks (`GE2`, spec `#4378` / `#4380`).
//!
//! Synthesizes an ephemeral `--tool-config-file` TOML setting nextest
//! `priority` (`-100..=100`) overrides from historical `GOODFETCH_RESULTS_DIR`
//! (`index.jsonl`) durations, LPT-balances crate chunks when history exists,
//! and validates the union of `INSTA_SNAPSHOT_REFERENCES_FILE` manifests once
//! at gate end using the already-emitted `cargo-metadata.json`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use jiff::Timestamp;
use serde::Deserialize;

use crate::environment::Environment;
use crate::output;
use crate::results::{self, IndexedOutcome};

/// Minimum historical duration (seconds) for a test to receive an elevated
/// nextest LPT priority override.
const MIN_LPT_SECONDS: f64 = 2.0;

/// Maximum number of slowest tests emitted into the ephemeral LPT config so
/// nextest filterset parsing remains negligible.
const MAX_LPT_TESTS: usize = 500;

/// Priority tier assigned to tests at or above 30 seconds.
/// Kept strictly below 100 so exclusive `threads-required = "num-test-threads"`
/// overrides in `.config/nextest.toml` (priority 100) always schedule first,
/// while remaining above static long-pole overrides (priority 90).
const PRIORITY_CRITICAL: i8 = 95;

/// Priority tier assigned to tests at or above 10 seconds.
const PRIORITY_HIGH: i8 = 50;

/// Priority tier assigned to tests at or above 2 seconds.
const PRIORITY_MEDIUM: i8 = 20;

/// CLI arguments for `xtask gate nextest-lpt`.
#[derive(clap::Args)]
pub(crate) struct LptArguments {
    /// Path to `cargo nextest list --list-type binaries-only --message-format json` output.
    #[arg(long)]
    pub(crate) binaries_metadata: PathBuf,
    /// Destination path for the synthesized nextest `--tool-config-file` TOML.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// Optional explicit results store directory (defaults to `GOODFETCH_RESULTS_DIR`).
    #[arg(long)]
    pub(crate) store: Option<PathBuf>,
}

/// CLI arguments for `xtask gate unreferenced-snapshots`.
#[derive(clap::Args)]
pub(crate) struct UnreferencedSnapshotsArguments {
    /// Path to pre-generated `cargo metadata --format-version 1` JSON.
    #[arg(long)]
    pub(crate) cargo_metadata: PathBuf,
    /// Directory holding one or more `*.txt` `INSTA_SNAPSHOT_REFERENCES_FILE` outputs.
    #[arg(long)]
    pub(crate) references_dir: PathBuf,
    /// Optional quarantine exclusions JSON file (downgrades unreferenced snapshots to warnings when active).
    #[arg(long)]
    pub(crate) quarantine_file: Option<PathBuf>,
    /// Workspace crate names whose `*.snap` files must all be referenced.
    pub(crate) packages: Vec<String>,
}

/// Synthesized ephemeral nextest `--tool-config-file` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LptPlan {
    pub(crate) toml: String,
    pub(crate) rules_emitted: usize,
    pub(crate) tests_prioritized: usize,
}

/// Result of judging unreferenced `insta` snapshots across merged reference files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnreferencedReport {
    pub(crate) missing: Vec<String>,
    pub(crate) warn_only: bool,
}

#[derive(Deserialize)]
struct BinariesMetadata {
    #[serde(rename = "rust-binaries")]
    rust_binaries: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct QuarantineExclusions {
    #[serde(default)]
    nextest: Vec<String>,
}

/// Parses the set of valid nextest binary IDs from `binaries-metadata.json`.
pub(crate) fn extract_binary_ids(binaries_metadata_json: &str) -> Result<BTreeSet<String>> {
    let parsed: BinariesMetadata = serde_json::from_str(binaries_metadata_json)
        .context("parsing cargo-nextest binaries-metadata JSON")?;
    Ok(parsed.rust_binaries.into_keys().collect())
}

/// Extracts the latest positive duration (by `started_at`) per nextest test ID
/// (`<binary_id> <test_name>`) from historical `index.jsonl` rows.
#[cfg(test)]
pub(crate) fn latest_nextest_durations(rows: &[IndexedOutcome]) -> BTreeMap<String, f64> {
    let mut latest: BTreeMap<String, (Timestamp, f64)> = BTreeMap::new();
    for row in rows {
        record_nextest_duration(&mut latest, row);
    }
    latest.into_iter().map(|(k, (_, dur))| (k, dur)).collect()
}

fn record_nextest_duration(latest: &mut BTreeMap<String, (Timestamp, f64)>, row: &IndexedOutcome) {
    if row.runner != "nextest" || !row.duration_seconds.is_finite() || row.duration_seconds <= 0.0 {
        return;
    }
    if let Some((ts, dur)) = latest.get_mut(&row.key.test_id) {
        if row.started_at >= *ts {
            *ts = row.started_at;
            *dur = row.duration_seconds;
        }
    } else {
        latest.insert(
            row.key.test_id.clone(),
            (row.started_at, row.duration_seconds),
        );
    }
}

/// Loads historical nextest durations by streaming `<store>/index.jsonl` and
/// the previous-month `index-archive/YYYY-MM.jsonl` shard line-by-line,
/// returning an empty map if the store is absent or unreadable so LPT
/// scheduling never blocks a gate.
pub(crate) fn load_nextest_durations(
    root: &Path,
    explicit_store: Option<&Path>,
    env_results_dir: Option<&Path>,
) -> BTreeMap<String, f64> {
    let store = results::resolve_store_dir(root, explicit_store, env_results_dir);
    load_nextest_durations_in_window(&store, results::IndexWindow::current_two_months())
}

fn load_nextest_durations_in_window(
    store: &Path,
    window: results::IndexWindow,
) -> BTreeMap<String, f64> {
    let mut latest: BTreeMap<String, (Timestamp, f64)> = BTreeMap::new();
    if results::stream_index(store, window, |row| {
        record_nextest_duration(&mut latest, &row);
        Ok(())
    })
    .is_err()
    {
        return BTreeMap::new();
    }
    latest.into_iter().map(|(k, (_, dur))| (k, dur)).collect()
}

fn is_safe_nextest_literal(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-' | b'.' | b'/' | b'@')
        })
}

fn priority_for_duration(duration_seconds: f64) -> Option<i8> {
    if duration_seconds >= 30.0 {
        Some(PRIORITY_CRITICAL)
    } else if duration_seconds >= 10.0 {
        Some(PRIORITY_HIGH)
    } else if duration_seconds >= MIN_LPT_SECONDS {
        Some(PRIORITY_MEDIUM)
    } else {
        None
    }
}

/// Synthesizes an ephemeral `--tool-config-file` TOML with nextest `priority`
/// overrides for the slowest historical tests whose `binary_id` exists in the
/// current workspace's `binaries-metadata.json`.
pub(crate) fn synthesize_lpt_toml(
    durations: &BTreeMap<String, f64>,
    known_binaries: &BTreeSet<String>,
) -> LptPlan {
    let mut candidates: Vec<(&str, &str, f64)> = durations
        .iter()
        .filter_map(|(test_id, &duration)| {
            if !duration.is_finite() || duration < MIN_LPT_SECONDS {
                return None;
            }
            let (binary_id, test_name) = test_id.split_once(' ')?;
            if !known_binaries.contains(binary_id)
                || !is_safe_nextest_literal(binary_id)
                || !is_safe_nextest_literal(test_name)
            {
                return None;
            }
            Some((binary_id, test_name, duration))
        })
        .collect();

    // Sort descending by duration, breaking ties deterministically by (binary_id, test_name).
    candidates.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.0.cmp(b.0))
            .then_with(|| a.1.cmp(b.1))
    });
    candidates.truncate(MAX_LPT_TESTS);

    // Group by (negated priority for descending order, binary_id).
    let mut grouped: BTreeMap<(i8, &str), Vec<&str>> = BTreeMap::new();
    for (binary_id, test_name, duration) in &candidates {
        if let Some(priority) = priority_for_duration(*duration) {
            grouped
                .entry((-priority, *binary_id))
                .or_default()
                .push(*test_name);
        }
    }

    if grouped.is_empty() {
        return LptPlan {
            toml: String::new(),
            rules_emitted: 0,
            tests_prioritized: 0,
        };
    }

    let mut toml = String::from(
        "# Ephemeral LPT priority overrides generated from GOODFETCH_RESULTS_DIR/index.jsonl.\n",
    );
    let mut rules_emitted = 0usize;
    let mut tests_prioritized = 0usize;

    for ((neg_priority, binary_id), mut tests) in grouped {
        tests.sort_unstable();
        tests.dedup();
        let priority = -neg_priority;
        let test_expr = if tests.len() == 1 {
            format!("test(={})", tests[0])
        } else {
            let joined = tests
                .iter()
                .map(|name| format!("test(={name})"))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("({joined})")
        };
        let _ = writeln!(toml, "\n[[profile.default.overrides]]");
        let _ = writeln!(toml, "filter = 'binary_id(={binary_id}) & {test_expr}'");
        let _ = writeln!(toml, "priority = {priority}");
        rules_emitted += 1;
        tests_prioritized += tests.len();
    }

    LptPlan {
        toml,
        rules_emitted,
        tests_prioritized,
    }
}

/// Balances `crates` into chunks of at most `chunk_size` crates using Longest
/// Processing Time (LPT) greedy bin-packing over historical per-crate duration
/// totals. When no crate in `crates` has historical timing data, preserves the
/// exact input slice order (`crates.chunks(chunk_size)`).
pub(crate) fn lpt_balance_crate_chunks(
    crates: &[String],
    chunk_size: usize,
    durations: &BTreeMap<String, f64>,
) -> Vec<Vec<String>> {
    if crates.is_empty() {
        return Vec::new();
    }
    if chunk_size == 0 || crates.len() <= chunk_size {
        return vec![crates.to_vec()];
    }

    let mut crate_totals: BTreeMap<&str, f64> = BTreeMap::new();
    for (test_id, &duration) in durations {
        if !duration.is_finite() || duration <= 0.0 {
            continue;
        }
        let binary_id = test_id.split_once(' ').map_or(test_id.as_str(), |(b, _)| b);
        let crate_name = binary_id.split("::").next().unwrap_or(binary_id);
        *crate_totals.entry(crate_name).or_insert(0.0) += duration;
    }

    let any_known = crates
        .iter()
        .any(|name| crate_totals.get(name.as_str()).copied().unwrap_or(0.0) > 0.0);
    if !any_known {
        return crates.chunks(chunk_size).map(<[String]>::to_vec).collect();
    }

    let bin_count = crates.len().div_ceil(chunk_size);
    let mut ranked: Vec<(&String, f64, usize)> = crates
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            let weight = crate_totals.get(name.as_str()).copied().unwrap_or(0.0);
            (name, weight, idx)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

    let mut bins: Vec<(f64, Vec<String>)> = vec![(0.0, Vec::with_capacity(chunk_size)); bin_count];
    for (name, weight, _) in ranked {
        let target_idx = bins
            .iter()
            .enumerate()
            .filter(|(_, (_, items))| items.len() < chunk_size)
            .min_by(|(i, (wa, _)), (j, (wb, _))| wa.total_cmp(wb).then_with(|| i.cmp(j)))
            .map_or(0, |(idx, _)| idx);
        bins[target_idx].0 += weight;
        bins[target_idx].1.push(name.clone());
    }

    // Order heaviest bin first so long-pole crates start immediately.
    bins.sort_by(|a, b| b.0.total_cmp(&a.0));
    bins.into_iter()
        .map(|(_, items)| items)
        .filter(|items| !items.is_empty())
        .collect()
}

fn collect_snap_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("reading directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("iterating {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_dir() {
            if entry.file_name() == "target" || entry.file_name() == "node_modules" {
                continue;
            }
            collect_snap_files(&path, out)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "snap") {
            out.push(path);
        }
    }
    Ok(())
}

fn normalize_snap_path(root: &Path, raw: &str) -> String {
    let path = Path::new(raw);
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// Validates that every `*.snap` file owned by `packages` appears in the union
/// of `references_files` (`INSTA_SNAPSHOT_REFERENCES_FILE`), using the
/// already-emitted `cargo-metadata.json`.
pub(crate) fn check_unreferenced_snapshots(
    root: &Path,
    cargo_metadata_json: &str,
    references_files: &[PathBuf],
    packages: &[String],
    quarantine_active: bool,
) -> Result<UnreferencedReport> {
    let meta: CargoMetadata =
        serde_json::from_str(cargo_metadata_json).context("parsing cargo-metadata JSON")?;
    let manifest_dirs: BTreeMap<String, PathBuf> = meta
        .packages
        .into_iter()
        .filter_map(|pkg| {
            pkg.manifest_path
                .parent()
                .map(|dir| (pkg.name, dir.to_path_buf()))
        })
        .collect();

    let mut referenced = BTreeSet::new();
    for file in references_files {
        if !file.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("reading snapshot references {}", file.display()))?;
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                referenced.insert(normalize_snap_path(root, trimmed));
            }
        }
    }

    let mut missing = Vec::new();
    for pkg in packages {
        let Some(manifest_dir) = manifest_dirs.get(pkg) else {
            continue;
        };
        if !manifest_dir.is_dir() {
            continue;
        }
        let mut snaps = Vec::new();
        collect_snap_files(manifest_dir, &mut snaps)?;
        snaps.sort();
        for snap in snaps {
            let norm = normalize_snap_path(root, &snap.to_string_lossy());
            if !referenced.contains(&norm) {
                missing.push(snap.display().to_string());
            }
        }
    }

    Ok(UnreferencedReport {
        missing,
        warn_only: quarantine_active,
    })
}

/// Runs `xtask gate nextest-lpt`: writes an ephemeral `--tool-config-file` TOML
/// with LPT `priority` overrides derived from `GOODFETCH_RESULTS_DIR/index.jsonl`.
pub(crate) fn run_lpt(arguments: &LptArguments, environment: &Environment) -> Result<ExitCode> {
    let bin_meta_path = environment.path(&arguments.binaries_metadata);
    let bin_meta_json = std::fs::read_to_string(&bin_meta_path)
        .with_context(|| format!("reading {}", bin_meta_path.display()))?;
    let known_binaries = extract_binary_ids(&bin_meta_json)?;
    let durations = load_nextest_durations(
        environment.root.as_path(),
        arguments.store.as_deref(),
        environment.results_dir.as_deref(),
    );
    let plan = synthesize_lpt_toml(&durations, &known_binaries);
    let out_path = environment.path(&arguments.out);
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&out_path, &plan.toml)
        .with_context(|| format!("writing {}", out_path.display()))?;
    output::error(&format!(
        "nextest-lpt: emitted {} priority rule(s) covering {} test(s)",
        plan.rules_emitted, plan.tests_prioritized
    ));
    Ok(ExitCode::SUCCESS)
}

/// Runs `xtask gate unreferenced-snapshots`: validates the union of
/// `INSTA_SNAPSHOT_REFERENCES_FILE` outputs once at gate end.
pub(crate) fn run_unreferenced_snapshots(
    arguments: &UnreferencedSnapshotsArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let cargo_meta_path = environment.path(&arguments.cargo_metadata);
    let cargo_meta_json = std::fs::read_to_string(&cargo_meta_path)
        .with_context(|| format!("reading {}", cargo_meta_path.display()))?;
    let refs_dir = environment.path(&arguments.references_dir);
    let mut ref_files = Vec::new();
    if refs_dir.is_dir() {
        for entry in std::fs::read_dir(&refs_dir)
            .with_context(|| format!("reading {}", refs_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "txt") {
                ref_files.push(path);
            }
        }
        ref_files.sort();
    }
    let quarantine_active = arguments
        .quarantine_file
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| environment.path(path))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<QuarantineExclusions>(&text).ok())
        .is_some_and(|ex| !ex.nextest.is_empty());

    let report = check_unreferenced_snapshots(
        environment.root.as_path(),
        &cargo_meta_json,
        &ref_files,
        &arguments.packages,
        quarantine_active,
    )?;
    if report.missing.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    for snap in &report.missing {
        output::error(&format!("insta: unreferenced snapshot: {snap}"));
    }
    if report.warn_only {
        output::error(
            "insta: unreferenced snapshots warn while the quarantine list skips a nextest test",
        );
        return Ok(ExitCode::SUCCESS);
    }
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::{
        check_unreferenced_snapshots, extract_binary_ids, latest_nextest_durations,
        lpt_balance_crate_chunks, synthesize_lpt_toml,
    };
    use crate::results::{IndexedOutcome, Outcome, OutcomeIndexKey};
    use jiff::Timestamp;
    use std::collections::{BTreeMap, BTreeSet};

    fn sample_row(runner: &str, test_id: &str, duration_seconds: f64, ts: &str) -> IndexedOutcome {
        IndexedOutcome {
            key: OutcomeIndexKey {
                test_id: test_id.to_owned(),
                tree_hash: "tree".to_owned(),
                config: "t2".to_owned(),
                order_seed: None,
            },
            runner: runner.to_owned(),
            suite: "t2".to_owned(),
            tier: "t2".to_owned(),
            commit: "abc1234".to_owned(),
            outcome: Outcome::Passed,
            duration_seconds,
            started_at: ts.parse::<Timestamp>().expect("valid timestamp"),
            archive: "run-1".to_owned(),
        }
    }

    #[test]
    fn extract_binary_ids_reads_rust_binaries_keys() {
        let json = r#"{
            "rust-binaries": {
                "goodfetch-foxhound::it": {},
                "xtask::bin/xtask": {}
            }
        }"#;
        let ids = extract_binary_ids(json).expect("valid json");
        assert_eq!(
            ids,
            BTreeSet::from([
                "goodfetch-foxhound::it".to_owned(),
                "xtask::bin/xtask".to_owned()
            ])
        );
    }

    #[test]
    fn latest_nextest_durations_keeps_latest_observation_and_ignores_other_runners() {
        let rows = vec![
            sample_row("nextest", "crate-a::it slow", 42.0, "2026-12-01T00:00:00Z"),
            sample_row("nextest", "crate-a::it slow", 12.5, "2026-12-02T00:00:00Z"),
            sample_row("vitest", "foo > bar", 99.0, "2026-12-02T00:00:00Z"),
            sample_row("nextest", "crate-b::it zero", 0.0, "2026-12-02T00:00:00Z"),
        ];
        let durations = latest_nextest_durations(&rows);
        assert_eq!(durations.len(), 1);
        assert_eq!(durations.get("crate-a::it slow"), Some(&12.5));
    }

    #[test]
    fn synthesize_lpt_toml_buckets_priorities_and_filters_unknown_binaries() {
        let durations = BTreeMap::from([
            ("goodfetch-foxhound::it exports::heavy".to_owned(), 45.0),
            ("goodfetch-foxhound::it pacing::mid".to_owned(), 15.0),
            ("xtask::it fast_enough".to_owned(), 3.2),
            ("xtask::it tiny".to_owned(), 0.4),
            ("deleted-crate::it stale_slow".to_owned(), 120.0),
        ]);
        let known = BTreeSet::from(["goodfetch-foxhound::it".to_owned(), "xtask::it".to_owned()]);
        let plan = synthesize_lpt_toml(&durations, &known);
        assert_eq!(plan.rules_emitted, 3);
        assert_eq!(plan.tests_prioritized, 3);
        assert!(plan.toml.contains("priority = 95"));
        assert!(plan.toml.contains("priority = 50"));
        assert!(plan.toml.contains("priority = 20"));
        assert!(
            !plan.toml.contains("deleted-crate"),
            "unknown binary IDs must be excluded to prevent nextest parse errors"
        );
        assert!(
            !plan.toml.contains("tiny"),
            "tests below minimum duration threshold must not be emitted"
        );
    }

    #[test]
    fn lpt_balance_crate_chunks_preserves_order_without_history_and_balances_with_history() {
        let crates: Vec<String> = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        // Without history: exact input order.
        let cold = lpt_balance_crate_chunks(&crates, 2, &BTreeMap::new());
        assert_eq!(
            cold,
            vec![
                vec!["a".to_owned(), "b".to_owned()],
                vec!["c".to_owned(), "d".to_owned()],
                vec!["e".to_owned(), "f".to_owned()],
            ]
        );

        // With history: heavy crates `c` (100s) and `d` (90s) are separated into
        // different chunks instead of sitting together in chunk 2.
        let durations = BTreeMap::from([
            ("c::it heavy_1".to_owned(), 100.0),
            ("d::it heavy_2".to_owned(), 90.0),
            ("a::it light_1".to_owned(), 5.0),
            ("b::it light_2".to_owned(), 5.0),
            ("e::it mid_1".to_owned(), 50.0),
            ("f::it mid_2".to_owned(), 40.0),
        ]);
        let balanced = lpt_balance_crate_chunks(&crates, 2, &durations);
        assert_eq!(balanced.len(), 3);
        assert!(
            balanced
                .iter()
                .all(|chunk| !(chunk.contains(&"c".to_owned()) && chunk.contains(&"d".to_owned()))),
            "heavy crates c and d must be placed in separate chunks: {balanced:?}"
        );
    }

    #[test]
    fn check_unreferenced_snapshots_unions_chunk_references_and_honors_quarantine() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let pkg_a = root.join("crates/pkg-a");
        let pkg_b = root.join("crates/pkg-b");
        std::fs::create_dir_all(pkg_a.join("src/snapshots")).unwrap();
        std::fs::create_dir_all(pkg_b.join("src/snapshots")).unwrap();
        let snap_a = pkg_a.join("src/snapshots/a.snap");
        let snap_b = pkg_b.join("src/snapshots/b.snap");
        std::fs::write(&snap_a, "snap a").unwrap();
        std::fs::write(&snap_b, "snap b").unwrap();

        let meta_json = serde_json::json!({
            "packages": [
                { "name": "pkg-a", "manifest_path": pkg_a.join("Cargo.toml") },
                { "name": "pkg-b", "manifest_path": pkg_b.join("Cargo.toml") }
            ]
        })
        .to_string();

        let ref1 = root.join("chunk-1.txt");
        let ref2 = root.join("chunk-2.txt");
        std::fs::write(&ref1, format!("{}\n", snap_a.display())).unwrap();
        std::fs::write(&ref2, "crates/pkg-b/src/snapshots/b.snap\n").unwrap();

        let pkgs = vec!["pkg-a".to_owned(), "pkg-b".to_owned()];
        let ok =
            check_unreferenced_snapshots(root, &meta_json, &[ref1.clone(), ref2], &pkgs, false)
                .expect("union passes");
        assert!(
            ok.missing.is_empty(),
            "expected empty missing: {:?}",
            ok.missing
        );

        let missing = check_unreferenced_snapshots(
            root,
            &meta_json,
            std::slice::from_ref(&ref1),
            &pkgs,
            false,
        )
        .expect("detects missing snap");
        assert_eq!(missing.missing.len(), 1);
        assert!(!missing.warn_only);

        let warned = check_unreferenced_snapshots(
            root,
            &meta_json,
            std::slice::from_ref(&ref1),
            &pkgs,
            true,
        )
        .expect("warns when quarantine active");
        assert_eq!(warned.missing.len(), 1);
        assert!(warned.warn_only);
    }

    #[test]
    fn load_nextest_durations_streams_active_and_previous_month_archive_skipping_malformed_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = temp.path().join("results-store");
        let archive_dir = store.join("index-archive");
        std::fs::create_dir_all(&archive_dir).unwrap();

        let today = Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC).date();
        let current_ym = (today.year(), today.month());
        let prev_ym = if current_ym.1 == 1 {
            (current_ym.0 - 1, 12)
        } else {
            (current_ym.0, current_ym.1 - 1)
        };
        let old_ym = if prev_ym.1 == 1 {
            (prev_ym.0 - 1, 12)
        } else {
            (prev_ym.0, prev_ym.1 - 1)
        };

        let old_ts = format!("{:04}-{:02}-15T00:00:00Z", old_ym.0, old_ym.1);
        let prev_ts = format!("{:04}-{:02}-20T00:00:00Z", prev_ym.0, prev_ym.1);
        let cur_ts = format!("{:04}-{:02}-01T12:00:00Z", current_ym.0, current_ym.1);

        // Two-months-old archive must be skipped by the bounded two-month window.
        let old_row = sample_row("nextest", "crate-old::it stale", 99.0, &old_ts);
        std::fs::write(
            archive_dir.join(format!("{:04}-{:02}.jsonl", old_ym.0, old_ym.1)),
            format!("{}\n", serde_json::to_string(&old_row).unwrap()),
        )
        .unwrap();

        // Previous-month archive provides rollover continuity plus a malformed line.
        let prev_only = sample_row("nextest", "crate-prev::it carried_over", 18.5, &prev_ts);
        let prev_updated = sample_row("nextest", "crate-both::it updated", 40.0, &prev_ts);
        std::fs::write(
            archive_dir.join(format!("{:04}-{:02}.jsonl", prev_ym.0, prev_ym.1)),
            format!(
                "{}\n{{not-valid-json\n{}\n",
                serde_json::to_string(&prev_only).unwrap(),
                serde_json::to_string(&prev_updated).unwrap(),
            ),
        )
        .unwrap();

        // Active current-month index.jsonl updates one test, adds another, and has malformed/non-nextest lines.
        let cur_updated = sample_row("nextest", "crate-both::it updated", 14.0, &cur_ts);
        let cur_vitest = sample_row("vitest", "suite > ts_test", 55.0, &cur_ts);
        let mut active_bytes = Vec::new();
        active_bytes.extend_from_slice(b"\xff\xfeinvalid-utf8\n");
        active_bytes.extend_from_slice(serde_json::to_string(&cur_updated).unwrap().as_bytes());
        active_bytes.push(b'\n');
        active_bytes.extend_from_slice(b"{\"truncated\":\n");
        active_bytes.extend_from_slice(serde_json::to_string(&cur_vitest).unwrap().as_bytes());
        active_bytes.push(b'\n');
        std::fs::write(store.join("index.jsonl"), active_bytes).unwrap();

        let durations = super::load_nextest_durations(temp.path(), Some(&store), None);
        assert_eq!(durations.get("crate-prev::it carried_over"), Some(&18.5));
        assert_eq!(durations.get("crate-both::it updated"), Some(&14.0));
        assert!(
            !durations.contains_key("crate-old::it stale"),
            "archived shard older than previous month must not be loaded: {durations:?}"
        );
        assert!(!durations.contains_key("suite > ts_test"));
    }

    #[test]
    fn load_nextest_durations_in_window_handles_year_boundary_rollover() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = temp.path().join("results-store");
        let archive_dir = store.join(crate::results::INDEX_ARCHIVE_DIR);
        std::fs::create_dir_all(&archive_dir).unwrap();

        let nov = sample_row(
            "nextest",
            "crate::it nov_stale",
            77.0,
            "2026-11-20T00:00:00Z",
        );
        let dec = sample_row(
            "nextest",
            "crate::it dec_kept",
            25.0,
            "2026-12-30T00:00:00Z",
        );
        let jan = sample_row("nextest", "crate::it jan_new", 9.0, "2027-01-01T00:05:00Z");

        std::fs::write(
            archive_dir.join("2026-11.jsonl"),
            format!("{}\n", serde_json::to_string(&nov).unwrap()),
        )
        .unwrap();
        std::fs::write(
            archive_dir.join("2026-12.jsonl"),
            format!("{}\n", serde_json::to_string(&dec).unwrap()),
        )
        .unwrap();
        std::fs::write(
            store.join(crate::results::INDEX_FILE),
            format!("{}\n", serde_json::to_string(&jan).unwrap()),
        )
        .unwrap();

        let durations = super::load_nextest_durations_in_window(
            &store,
            crate::results::IndexWindow::MonthAndPrevious(jiff::civil::date(2027, 1, 1)),
        );
        assert_eq!(durations.get("crate::it dec_kept"), Some(&25.0));
        assert_eq!(durations.get("crate::it jan_new"), Some(&9.0));
        assert!(!durations.contains_key("crate::it nov_stale"));
    }
}
