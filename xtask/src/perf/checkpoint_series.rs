//! Persisted `HostIdentityHard`-keyed `Performance series`, Apache Otava
//! `0.8.1-incubating` change-point detection, and gate-timing longitudinal
//! drift / cost-per-merge reporting (amended ADR 0071, Spec #4666 / #4722).
//!
//! Records manual, milestone, and on-demand gate-timing checkpoints into an
//! append-only JSONL series persisted inside the private
//! `goodfetch/local-controlled-reports` repository under
//! `performance-series/<host_hard_hash>/perf-checkpoints.jsonl` (never inside
//! ephemeral `target/` or `.git` folders, zero scheduled crons).
//!
//! Change-point detection activates once at least [`MIN_CHECKPOINTS`] (15)
//! checkpoints exist per `(metric, host_hard_hash)` series, defaulting to
//! [`DEFAULT_PERMUTATIONS`] (3,839) permutations with Benjamini-Hochberg (`BH`)
//! or Benjamini-Yekutieli (`BY`) FDR multiplicity control, unclipped energy
//! distance estimates, and full variable `(tau, kappa)` windowing per Matteson
//! & James (2014) Section 2.2 so both permanent step shifts and transient
//! pulses are localized accurately. When Apache Otava (`0.8.1-incubating`) is
//! installed on the host (or configured via `GOODFETCH_OTAVA_BIN`), `scan_with`
//! dispatches to `otava analyze` per `host_hard_hash` and falls back
//! transparently to the built-in Rust detector in `Auto` mode when absent.
//!
//! Size: one cohesive longitudinal checkpoint series module (persisted
//! `HostIdentityHard` JSONL store, gate-timing ingestion and cost-per-merge
//! reporting, Apache Otava external driver, Matteson-James E-Divisive + BH/BY
//! FDR detector, and inline unit tests).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::reference_cache::{HostFingerprint, HostIdentityHard};

/// Schema version for lines in the append-only persisted checkpoint JSONL series.
pub(crate) const SCHEMA_VERSION: u32 = 2;

/// Default clone path of `goodfetch/local-controlled-reports` on the gate host
/// (`docs/testing/performance-budgets.md`, ADR 0134).
pub(crate) const DEFAULT_CONTROLLED_REPORTS_DIR: &str =
    "/mnt/HC_Volume_107255002/local-controlled-reports";

/// Environment variable overriding the `goodfetch/local-controlled-reports`
/// directory (for developer machines and deterministic tests).
pub(crate) const CONTROLLED_REPORTS_ENV: &str = "GOODFETCH_CONTROLLED_REPORTS_DIR";

/// Subdirectory inside `goodfetch/local-controlled-reports` holding
/// `HostIdentityHard`-keyed performance checkpoint series.
pub(crate) const DEFAULT_SERIES_SUBDIR: &str = "performance-series";

/// Append-only checkpoint JSONL filename inside each host's series directory.
pub(crate) const DEFAULT_SERIES_FILE: &str = "perf-checkpoints.jsonl";

/// Minimum number of checkpoints required per `(metric, host_hard_hash)`
/// series before change-point detection activates (#4162 / #4722).
pub(crate) const MIN_CHECKPOINTS: usize = 15;

/// Default permutation significance / FDR threshold.
pub(crate) const DEFAULT_ALPHA: f64 = 0.05;

/// Default permutation count (`B >= 3,839`, giving minimum resolution
/// `1 / 3,840 ≈ 0.00026` so BH/BY FDR remains well-powered across dozens of
/// metrics; Spec #4666 / #4722).
pub(crate) const DEFAULT_PERMUTATIONS: usize = 3_839;

/// Minimum permutations required when executing Apache Otava (`#4722`).
pub(crate) const MIN_OTAVA_PERMUTATIONS: usize = 3_839;

/// Pinned Apache Otava release expected for external change-point detection.
pub(crate) const OTAVA_VERSION: &str = "0.8.1-incubating";

/// Optional environment variable pointing to the `otava` executable (or a
/// deterministic stand-in binary in integration tests).
pub(crate) const OTAVA_BIN_ENV: &str = "GOODFETCH_OTAVA_BIN";

/// Minimum length of each sub-segment produced by a change-point split.
const MIN_SEGMENT_LEN: usize = 3;

/// Deterministic seed for E-Divisive permutation testing (reproducible scans).
const PERMUTATION_SEED: u64 = 0x4162_E017_D1F5_2026;

/// How a checkpoint was recorded (never from scheduled crons).
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckpointKind {
    Manual,
    Milestone,
    GateTiming,
}

/// Multiplicity control policy applied across all candidate change points.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FdrMethod {
    /// Benjamini-Hochberg step-up FDR control.
    #[default]
    Bh,
    /// Benjamini-Yekutieli step-up FDR control under arbitrary dependence.
    By,
}

impl FdrMethod {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Bh => "bh",
            Self::By => "by",
        }
    }
}

/// Change-point detector backend selection for `xtask perf drift-scan`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DetectorBackend {
    /// Prefer external Apache Otava (`0.8.1-incubating`) when available,
    /// falling back transparently to the built-in Rust E-Divisive + FDR
    /// detector when `otava` is absent on this host.
    #[default]
    Auto,
    /// Require external Apache Otava (`0.8.1-incubating`); fail closed if
    /// unavailable.
    Otava,
    /// Run the built-in Rust Matteson-James E-Divisive + BH/BY FDR detector.
    Builtin,
}

/// Configuration for [`scan_with`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScanOptions {
    pub(crate) alpha: f64,
    pub(crate) permutations: usize,
    pub(crate) fdr: FdrMethod,
    pub(crate) detector: DetectorBackend,
    pub(crate) hourly_rate_usd: Option<f64>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            alpha: DEFAULT_ALPHA,
            permutations: DEFAULT_PERMUTATIONS,
            fdr: FdrMethod::Bh,
            detector: DetectorBackend::Auto,
            hourly_rate_usd: None,
        }
    }
}

/// One append-only checkpoint line persisted in `perf-checkpoints.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checkpoint {
    pub(crate) schema_version: u32,
    pub(crate) commit: String,
    pub(crate) recorded_at: String,
    pub(crate) kind: CheckpointKind,
    /// Canonical `HostIdentityHard` SHA-256 (`sha256:<64-hex>`) partitioning
    /// longitudinal series strictly by machine identity.
    #[serde(default)]
    pub(crate) host_hard_hash: String,
    /// Full `HostIdentityHard` metadata when recorded by schema v2+.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_identity_hard: Option<HostIdentityHard>,
    pub(crate) fingerprint: HostFingerprint,
    pub(crate) metrics: BTreeMap<String, f64>,
    /// Optional merge-gate name (`quick`, `t2`, `full`, `docs`) for
    /// [`CheckpointKind::GateTiming`] entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate_name: Option<String>,
    /// Optional merge-gate outcome (`pass` / `fail`) for cost-per-merge
    /// accounting on [`CheckpointKind::GateTiming`] entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate_outcome: Option<String>,
}

impl Checkpoint {
    /// Returns the authoritative `host_hard_hash` key for this checkpoint,
    /// deriving a deterministic fallback from `host_identity_hard` or legacy
    /// `fingerprint` if a schema v1 line omitted `host_hard_hash`.
    pub(crate) fn effective_host_hard_hash(&self) -> String {
        if !self.host_hard_hash.is_empty() {
            return self.host_hard_hash.clone();
        }
        if let Some(hard) = &self.host_identity_hard {
            return hard.host_hard_hash();
        }
        self.fingerprint.legacy_hard_hash()
    }
}

/// Resolves the root directory of `goodfetch/local-controlled-reports`.
///
/// Precedence (never inside `target/` or `.git/`):
/// 1. `GOODFETCH_CONTROLLED_REPORTS_DIR` when set and non-empty.
/// 2. `/mnt/HC_Volume_107255002/local-controlled-reports` when present.
/// 3. Sibling `<main-repo-parent>/local-controlled-reports` resolved from the
///    repository's main checkout (consistent across linked worktrees).
pub(crate) fn controlled_reports_dir(root: &Path) -> PathBuf {
    if let Some(raw) = std::env::var_os(CONTROLLED_REPORTS_ENV)
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    let host_clone = Path::new(DEFAULT_CONTROLLED_REPORTS_DIR);
    if host_clone.is_dir() {
        return host_clone.to_path_buf();
    }
    let main_repo_root = crate::git::line(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .map(PathBuf::from)
    .and_then(|common| {
        if common.file_name().is_some_and(|name| name == ".git") {
            common.parent().map(Path::to_path_buf)
        } else {
            Some(common)
        }
    })
    .unwrap_or_else(|| root.to_path_buf());
    main_repo_root
        .parent()
        .map_or_else(|| main_repo_root.clone(), Path::to_path_buf)
        .join("local-controlled-reports")
}

/// Sanitizes a `host_hard_hash` (`sha256:<hex>`) into a portable directory slug
/// free of colons or path separators.
pub(crate) fn host_hash_slug(host_hard_hash: &str) -> String {
    let trimmed = host_hard_hash
        .strip_prefix("sha256:")
        .unwrap_or(host_hard_hash);
    let slug: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if slug.is_empty() {
        "unknown-host".to_owned()
    } else {
        slug
    }
}

/// Root directory inside `local-controlled-reports` holding all per-host
/// checkpoint series (`<controlled-reports>/performance-series`).
pub(crate) fn default_series_root(root: &Path) -> PathBuf {
    controlled_reports_dir(root).join(DEFAULT_SERIES_SUBDIR)
}

/// Default persisted JSONL path for one specific `host_hard_hash` inside
/// `goodfetch/local-controlled-reports` (never under `.git/` or `target/`).
pub(crate) fn default_path_for_host(root: &Path, host_hard_hash: &str) -> PathBuf {
    default_series_root(root)
        .join(host_hash_slug(host_hard_hash))
        .join(DEFAULT_SERIES_FILE)
}

/// Builds a [`Checkpoint`] stamped with the current UTC timestamp and a
/// deterministic `host_hard_hash` derived from `fingerprint` (for callers
/// without an explicit [`HostIdentityHard`]).
#[cfg(test)]
pub(crate) fn new_checkpoint(
    commit: String,
    kind: CheckpointKind,
    fingerprint: HostFingerprint,
    metrics: BTreeMap<String, f64>,
) -> Checkpoint {
    let host_hard_hash = fingerprint.legacy_hard_hash();
    Checkpoint {
        schema_version: SCHEMA_VERSION,
        commit,
        recorded_at: Timestamp::now().to_string(),
        kind,
        host_hard_hash,
        host_identity_hard: None,
        fingerprint,
        metrics,
        gate_name: None,
        gate_outcome: None,
    }
}

/// Builds a [`Checkpoint`] explicitly keyed by [`HostIdentityHard`]'s SHA-256
/// `host_hard_hash`.
pub(crate) fn new_host_checkpoint(
    commit: String,
    kind: CheckpointKind,
    host_identity_hard: HostIdentityHard,
    fingerprint: HostFingerprint,
    metrics: BTreeMap<String, f64>,
) -> Checkpoint {
    let host_hard_hash = host_identity_hard.host_hard_hash();
    Checkpoint {
        schema_version: SCHEMA_VERSION,
        commit,
        recorded_at: Timestamp::now().to_string(),
        kind,
        host_hard_hash,
        host_identity_hard: Some(host_identity_hard),
        fingerprint,
        metrics,
        gate_name: None,
        gate_outcome: None,
    }
}

/// Appends one checkpoint JSON line to `path` (strictly append-only; creates
/// parent directories and file when absent).
pub(crate) fn append(path: &Path, checkpoint: &Checkpoint) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {} for append", path.display()))?;
    let line = serde_json::to_string(checkpoint).context("serializing checkpoint")?;
    writeln!(file, "{line}").with_context(|| format!("appending to {}", path.display()))?;
    file.flush()
        .with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

/// Reads all checkpoints from `path` in deterministic append order.
///
/// Accepts either a single JSONL file or a `performance-series/` directory
/// containing per-host `<hash>/perf-checkpoints.jsonl` files. Returns an empty
/// list when `path` does not exist yet.
pub(crate) fn read_all(path: &Path) -> Result<Vec<Checkpoint>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    if path.is_dir() {
        let mut files = Vec::new();
        let direct = path.join(DEFAULT_SERIES_FILE);
        if direct.is_file() {
            files.push(direct);
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .with_context(|| format!("reading directory {}", path.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                let candidate = entry.join(DEFAULT_SERIES_FILE);
                if candidate.is_file() {
                    files.push(candidate);
                }
            }
        }
        let mut all = Vec::new();
        for file in files {
            all.extend(read_single_file(&file)?);
        }
        return Ok(all);
    }
    read_single_file(path)
}

fn read_single_file(path: &Path) -> Result<Vec<Checkpoint>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut checkpoints = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.with_context(|| format!("reading {}:{}", path.display(), index + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut checkpoint: Checkpoint = serde_json::from_str(trimmed)
            .with_context(|| format!("parsing {}:{}", path.display(), index + 1))?;
        if checkpoint.host_hard_hash.is_empty() {
            checkpoint.host_hard_hash = checkpoint.effective_host_hard_hash();
        }
        checkpoints.push(checkpoint);
    }
    Ok(checkpoints)
}

/// Subset of `goodfetch-gate-timings.jsonl` fields ingested for longitudinal
/// gate drift and cost-per-merge reporting (compatible with v1 and v2 timing
/// records).
#[derive(Clone, Debug, Deserialize)]
struct GateTimingLine {
    recorded_at: String,
    head: String,
    gate: String,
    outcome: String,
    #[serde(default)]
    pre_filter_seconds: u64,
    #[serde(default)]
    lock_wait_seconds: u64,
    #[serde(default)]
    compile_seconds: u64,
    #[serde(default)]
    link_seconds: u64,
    #[serde(default)]
    compat_check_seconds: u64,
    request_to_verdict_seconds: u64,
}

/// Parses a `goodfetch-gate-timings.jsonl` file into `HostIdentityHard`-keyed
/// [`CheckpointKind::GateTiming`] checkpoints (read-only; never mutates the
/// timings log or adds latency to PR merge gates).
pub(crate) fn read_gate_timings_as_checkpoints(
    path: &Path,
    host_identity_hard: &HostIdentityHard,
    fingerprint: &HostFingerprint,
) -> Result<Vec<Checkpoint>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening gate timings {}", path.display()))?;
    let host_hard_hash = host_identity_hard.host_hard_hash();
    let mut out = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.with_context(|| format!("reading {}:{}", path.display(), index + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: GateTimingLine = serde_json::from_str(trimmed)
            .with_context(|| format!("parsing gate timing {}:{}", path.display(), index + 1))?;
        let gate = rec.gate.trim().to_ascii_lowercase();
        let outcome = rec.outcome.trim().to_ascii_lowercase();
        let mut metrics = BTreeMap::new();
        #[expect(
            clippy::cast_precision_loss,
            reason = "gate timing durations in seconds fit exactly in f64"
        )]
        {
            metrics.insert(
                format!("gate/{gate}/request_to_verdict_seconds"),
                rec.request_to_verdict_seconds as f64,
            );
            metrics.insert(
                format!("gate/{gate}/compile_seconds"),
                rec.compile_seconds as f64,
            );
            metrics.insert(format!("gate/{gate}/link_seconds"), rec.link_seconds as f64);
            metrics.insert(
                format!("gate/{gate}/lock_wait_seconds"),
                rec.lock_wait_seconds as f64,
            );
            metrics.insert(
                format!("gate/{gate}/pre_filter_seconds"),
                rec.pre_filter_seconds as f64,
            );
            metrics.insert(
                format!("gate/{gate}/compat_check_seconds"),
                rec.compat_check_seconds as f64,
            );
            metrics.insert(
                "gate/all/request_to_verdict_seconds".to_owned(),
                rec.request_to_verdict_seconds as f64,
            );
            if outcome == "pass" {
                metrics.insert(
                    "gate/passed/request_to_verdict_seconds".to_owned(),
                    rec.request_to_verdict_seconds as f64,
                );
            }
        }
        out.push(Checkpoint {
            schema_version: SCHEMA_VERSION,
            commit: rec.head,
            recorded_at: rec.recorded_at,
            kind: CheckpointKind::GateTiming,
            host_hard_hash: host_hard_hash.clone(),
            host_identity_hard: Some(host_identity_hard.clone()),
            fingerprint: fingerprint.clone(),
            metrics,
            gate_name: Some(gate),
            gate_outcome: Some(outcome),
        });
    }
    Ok(out)
}

type CheckpointDedupKey = (String, String, CheckpointKind, String);

fn checkpoint_dedup_key(cp: &Checkpoint) -> CheckpointDedupKey {
    (
        cp.commit.clone(),
        cp.recorded_at.clone(),
        cp.kind,
        cp.effective_host_hard_hash(),
    )
}

/// Extends `checkpoints` with `extra`, deduplicating by the canonical
/// `(commit, recorded_at, kind, host_hard_hash)` 4-tuple so passing
/// `--gate-timings` after `perf checkpoint --gate-timings` never double-counts.
pub(crate) fn extend_deduplicated(checkpoints: &mut Vec<Checkpoint>, extra: Vec<Checkpoint>) {
    let mut seen: BTreeSet<CheckpointDedupKey> =
        checkpoints.iter().map(checkpoint_dedup_key).collect();
    for cp in extra {
        if seen.insert(checkpoint_dedup_key(&cp)) {
            checkpoints.push(cp);
        }
    }
}

/// Appends new `GateTiming` checkpoints from `timings_path` into `series_path`,
/// deduplicating against already-persisted `(commit, recorded_at, kind,
/// host_hard_hash)` tuples so repeated on-demand ingestion is idempotent.
pub(crate) fn ingest_gate_timings(
    series_path: &Path,
    timings_path: &Path,
    host_identity_hard: &HostIdentityHard,
    fingerprint: &HostFingerprint,
) -> Result<usize> {
    let incoming = read_gate_timings_as_checkpoints(timings_path, host_identity_hard, fingerprint)?;
    if incoming.is_empty() {
        return Ok(0);
    }
    let existing = read_all(series_path)?;
    let mut seen: BTreeSet<CheckpointDedupKey> =
        existing.iter().map(checkpoint_dedup_key).collect();
    let mut appended = 0_usize;
    for cp in incoming {
        if seen.insert(checkpoint_dedup_key(&cp)) {
            append(series_path, &cp)?;
            appended += 1;
        }
    }
    Ok(appended)
}

/// Per-gate cost-per-merge breakdown derived from `GateTiming` checkpoints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct GateCostBreakdown {
    pub(crate) gate: String,
    pub(crate) attempts: usize,
    pub(crate) passed: usize,
    pub(crate) failed: usize,
    pub(crate) total_wall_seconds: f64,
    pub(crate) wall_seconds_per_merge: Option<f64>,
    pub(crate) median_seconds: f64,
    pub(crate) p95_seconds: f64,
}

/// Aggregate cost-per-merge summary across merge-gate timing checkpoints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CostPerMergeSummary {
    pub(crate) attempts: usize,
    pub(crate) passed_merges: usize,
    pub(crate) failed_attempts: usize,
    pub(crate) total_wall_seconds: f64,
    pub(crate) passed_wall_seconds: f64,
    pub(crate) wall_seconds_per_merge: Option<f64>,
    pub(crate) retry_overhead_ratio: Option<f64>,
    pub(crate) median_request_to_verdict_seconds: f64,
    pub(crate) p95_request_to_verdict_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_usd_per_merge: Option<f64>,
    pub(crate) by_gate: Vec<GateCostBreakdown>,
}

/// Computes longitudinal cost-per-merge metrics from [`CheckpointKind::GateTiming`]
/// checkpoints. Returns `None` when no gate-timing checkpoints are present.
pub(crate) fn summarize_cost_per_merge(
    checkpoints: &[Checkpoint],
    hourly_rate_usd: Option<f64>,
) -> Option<CostPerMergeSummary> {
    let mut all_durations = Vec::new();
    let mut passed_merges = 0_usize;
    let mut failed_attempts = 0_usize;
    let mut total_wall_seconds = 0.0_f64;
    let mut passed_wall_seconds = 0.0_f64;
    let mut by_gate: BTreeMap<String, (Vec<f64>, usize, usize)> = BTreeMap::new();

    for cp in checkpoints {
        if cp.kind != CheckpointKind::GateTiming {
            continue;
        }
        let Some(&secs) = cp.metrics.get("gate/all/request_to_verdict_seconds") else {
            continue;
        };
        if !secs.is_finite() || secs < 0.0 {
            continue;
        }
        let passed = cp.gate_outcome.as_deref().map_or_else(
            || {
                cp.metrics
                    .contains_key("gate/passed/request_to_verdict_seconds")
            },
            |o| o.eq_ignore_ascii_case("pass"),
        );
        let gate = cp.gate_name.clone().unwrap_or_else(|| "unknown".to_owned());
        all_durations.push(secs);
        total_wall_seconds += secs;
        if passed {
            passed_merges += 1;
            passed_wall_seconds += secs;
        } else {
            failed_attempts += 1;
        }
        let entry = by_gate.entry(gate).or_insert_with(|| (Vec::new(), 0, 0));
        entry.0.push(secs);
        if passed {
            entry.1 += 1;
        } else {
            entry.2 += 1;
        }
    }

    if all_durations.is_empty() {
        return None;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "merge counts are small integers well below 2^52"
    )]
    let wall_seconds_per_merge =
        (passed_merges > 0).then(|| total_wall_seconds / passed_merges as f64);
    let retry_overhead_ratio =
        (passed_wall_seconds > 0.0).then(|| total_wall_seconds / passed_wall_seconds);
    let estimated_usd_per_merge = wall_seconds_per_merge
        .zip(hourly_rate_usd.filter(|r| r.is_finite() && *r >= 0.0))
        .map(|(secs, rate)| (secs / 3600.0) * rate);

    let gate_rows: Vec<GateCostBreakdown> = by_gate
        .into_iter()
        .map(|(gate, (durations, passed, failed))| {
            let total: f64 = durations.iter().sum();
            #[expect(
                clippy::cast_precision_loss,
                reason = "merge counts are small integers well below 2^52"
            )]
            let per_merge = (passed > 0).then(|| total / passed as f64);
            GateCostBreakdown {
                gate,
                attempts: durations.len(),
                passed,
                failed,
                total_wall_seconds: total,
                wall_seconds_per_merge: per_merge,
                median_seconds: median_f64(&durations),
                p95_seconds: percentile_f64(&durations, 0.95),
            }
        })
        .collect();

    Some(CostPerMergeSummary {
        attempts: all_durations.len(),
        passed_merges,
        failed_attempts,
        total_wall_seconds,
        passed_wall_seconds,
        wall_seconds_per_merge,
        retry_overhead_ratio,
        median_request_to_verdict_seconds: median_f64(&all_durations),
        p95_request_to_verdict_seconds: percentile_f64(&all_durations, 0.95),
        estimated_usd_per_merge,
        by_gate: gate_rows,
    })
}

/// One significant step change localized by change-point detection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ChangePoint {
    /// Zero-based index into the `(metric, host_hard_hash)` series where the
    /// new regime begins.
    pub(crate) index: usize,
    /// Commit SHA at `index` (the introducing commit).
    pub(crate) commit: String,
    /// Median value of the segment immediately before `index`.
    pub(crate) before_median: f64,
    /// Median value of the segment starting at `index`.
    pub(crate) after_median: f64,
    /// Percentage shift `(after_median - before_median) / before_median * 100`.
    pub(crate) percent_change: f64,
    /// Observed E-Divisive energy statistic `Q_hat`.
    pub(crate) statistic: f64,
    /// Raw permutation / Otava p-value.
    pub(crate) p_value: f64,
    /// Multiplicity-adjusted FDR q-value (`BH` or `BY`).
    #[serde(default)]
    pub(crate) q_value: f64,
}

/// Per-`(metric, host_hard_hash)` scan outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MetricScan {
    pub(crate) metric: String,
    pub(crate) host_hard_hash: String,
    pub(crate) fingerprint: HostFingerprint,
    pub(crate) checkpoints: usize,
    pub(crate) change_points: Vec<ChangePoint>,
}

/// Overall read-only drift-scan report across all `(metric, host_hard_hash)`
/// series.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ScanReport {
    pub(crate) total_checkpoints: usize,
    pub(crate) min_checkpoints: usize,
    pub(crate) alpha: f64,
    pub(crate) permutations: usize,
    pub(crate) fdr_method: FdrMethod,
    pub(crate) detector: String,
    pub(crate) otava_version: String,
    pub(crate) active: bool,
    pub(crate) metrics: Vec<MetricScan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cost_per_merge: Option<CostPerMergeSummary>,
}

/// Runs a read-only drift scan with default BH FDR and built-in detector
/// semantics (convenience wrapper used by unit tests).
#[cfg(test)]
pub(crate) fn scan(checkpoints: &[Checkpoint], alpha: f64, permutations: usize) -> ScanReport {
    scan_with(
        checkpoints,
        ScanOptions {
            alpha,
            permutations,
            fdr: FdrMethod::Bh,
            detector: DetectorBackend::Builtin,
            hourly_rate_usd: None,
        },
    )
    .expect("invariant: built-in E-Divisive scan is infallible")
}

/// Grouped series keyed by `(metric, host_hard_hash)`.
type SeriesPoint<'a> = (&'a str, &'a str, f64);
type GroupedSeries<'a> = BTreeMap<(String, String), (HostFingerprint, Vec<SeriesPoint<'a>>)>;

/// Runs a read-only change-point scan over `checkpoints`, strictly partitioned
/// by `(metric, host_hard_hash)` so hardware, kernel, governor, THP, allocator,
/// or compiler transitions never masquerade as code regressions.
///
/// Activates once at least one `(metric, host_hard_hash)` series reaches
/// [`MIN_CHECKPOINTS`] (15) points, and applies Benjamini-Hochberg (`BH`) or
/// Benjamini-Yekutieli (`BY`) FDR multiplicity control across all active
/// hypotheses.
pub(crate) fn scan_with(checkpoints: &[Checkpoint], options: ScanOptions) -> Result<ScanReport> {
    let mut by_series: GroupedSeries<'_> = BTreeMap::new();
    for cp in checkpoints {
        let host_hash = cp.effective_host_hard_hash();
        for (metric, &value) in &cp.metrics {
            if value.is_finite() {
                let entry = by_series
                    .entry((metric.clone(), host_hash.clone()))
                    .or_insert_with(|| (cp.fingerprint.clone(), Vec::new()));
                entry
                    .1
                    .push((cp.recorded_at.as_str(), cp.commit.as_str(), value));
            }
        }
    }

    let cost_per_merge = summarize_cost_per_merge(checkpoints, options.hourly_rate_usd);
    let active = by_series
        .values()
        .any(|(_, series)| series.len() >= MIN_CHECKPOINTS);

    if !active {
        return Ok(inactive_scan_report(
            checkpoints.len(),
            by_series,
            options,
            cost_per_merge,
        ));
    }

    let otava_bin = resolve_detector_binary(options)?;
    let (mut metrics, total_tests, detector) = if let Some(bin) = otava_bin {
        let (metrics, total_tests) = run_otava_scan(&bin, &by_series, options)?;
        (
            metrics,
            total_tests,
            format!("apache-otava-{OTAVA_VERSION}"),
        )
    } else {
        let (metrics, total_tests) = run_builtin_scan(by_series, options);
        (
            metrics,
            total_tests,
            detector_label_for(options.detector, false),
        )
    };

    apply_fdr_control(&mut metrics, total_tests, options.alpha, options.fdr);

    Ok(ScanReport {
        total_checkpoints: checkpoints.len(),
        min_checkpoints: MIN_CHECKPOINTS,
        alpha: options.alpha,
        permutations: options.permutations,
        fdr_method: options.fdr,
        detector,
        otava_version: OTAVA_VERSION.to_owned(),
        active: true,
        metrics,
        cost_per_merge,
    })
}

fn inactive_scan_report(
    total_checkpoints: usize,
    by_series: GroupedSeries<'_>,
    options: ScanOptions,
    cost_per_merge: Option<CostPerMergeSummary>,
) -> ScanReport {
    let metrics = by_series
        .into_iter()
        .map(
            |((metric, host_hard_hash), (fingerprint, series))| MetricScan {
                metric,
                host_hard_hash,
                fingerprint,
                checkpoints: series.len(),
                change_points: Vec::new(),
            },
        )
        .collect();
    ScanReport {
        total_checkpoints,
        min_checkpoints: MIN_CHECKPOINTS,
        alpha: options.alpha,
        permutations: options.permutations,
        fdr_method: options.fdr,
        detector: detector_label_for(options.detector, resolve_otava_bin().is_some()),
        otava_version: OTAVA_VERSION.to_owned(),
        active: false,
        metrics,
        cost_per_merge,
    }
}

fn resolve_detector_binary_with(
    options: ScanOptions,
    resolved_otava: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    match options.detector {
        DetectorBackend::Builtin => Ok(None),
        DetectorBackend::Auto => match resolved_otava {
            Some(bin) => {
                if options.permutations < MIN_OTAVA_PERMUTATIONS {
                    bail!(
                        "Apache Otava {OTAVA_VERSION} requires at least {MIN_OTAVA_PERMUTATIONS} permutations (got {})",
                        options.permutations
                    );
                }
                Ok(Some(bin))
            }
            None => Ok(None),
        },
        DetectorBackend::Otava => {
            if options.permutations < MIN_OTAVA_PERMUTATIONS {
                bail!(
                    "Apache Otava {OTAVA_VERSION} requires at least {MIN_OTAVA_PERMUTATIONS} permutations (got {})",
                    options.permutations
                );
            }
            resolved_otava.ok_or_else(|| {
                anyhow::anyhow!(
                    "Apache Otava {OTAVA_VERSION} executable not found on PATH (install `otava` or set {OTAVA_BIN_ENV})"
                )
            })
            .map(Some)
        }
    }
}

fn resolve_detector_binary(options: ScanOptions) -> Result<Option<PathBuf>> {
    resolve_detector_binary_with(options, resolve_otava_bin())
}

fn run_builtin_scan(
    by_series: GroupedSeries<'_>,
    options: ScanOptions,
) -> (Vec<MetricScan>, usize) {
    let mut metrics = Vec::with_capacity(by_series.len());
    let mut total_tests = 0_usize;
    for ((metric, host_hard_hash), (fingerprint, series)) in by_series {
        let (change_points, tests_run) = if series.len() >= MIN_CHECKPOINTS {
            let commits: Vec<&str> = series.iter().map(|(_, commit, _)| *commit).collect();
            let values: Vec<f64> = series.iter().map(|(_, _, value)| *value).collect();
            edivisive_detect_counted(&values, &commits, options.alpha, options.permutations)
        } else {
            (Vec::new(), 0)
        };
        total_tests += tests_run;
        metrics.push(MetricScan {
            metric,
            host_hard_hash,
            fingerprint,
            checkpoints: series.len(),
            change_points,
        });
    }
    (metrics, total_tests)
}

fn detector_label_for(backend: DetectorBackend, otava_found: bool) -> String {
    match backend {
        DetectorBackend::Builtin => "edivisive-builtin".to_owned(),
        DetectorBackend::Otava => format!("apache-otava-{OTAVA_VERSION}"),
        DetectorBackend::Auto => {
            if otava_found {
                format!("apache-otava-{OTAVA_VERSION}")
            } else {
                format!("edivisive-builtin (apache-otava-{OTAVA_VERSION} unavailable)")
            }
        }
    }
}

fn resolve_otava_bin() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(OTAVA_BIN_ENV) {
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        return path.is_file().then_some(path);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("otava");
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join("otava.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn deserialize_optional_f64_or_string<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrString {
        Number(f64),
        Text(String),
    }

    match Option::<NumberOrString>::deserialize(deserializer)? {
        None => Ok(None),
        Some(NumberOrString::Number(value)) => {
            if value.is_finite() {
                Ok(Some(value))
            } else {
                Err(serde::de::Error::custom(format!(
                    "expected finite float, got {value}"
                )))
            }
        }
        Some(NumberOrString::Text(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let value = trimmed.parse::<f64>().map_err(|err| {
                serde::de::Error::custom(format!("invalid float string `{text}`: {err}"))
            })?;
            if value.is_finite() {
                Ok(Some(value))
            } else {
                Err(serde::de::Error::custom(format!(
                    "expected finite float string, got `{text}`"
                )))
            }
        }
    }
}

#[derive(Deserialize)]
struct OtavaJsonChange {
    #[serde(default)]
    metric: Option<String>,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64_or_string")]
    pvalue: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64_or_string")]
    p_value: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64_or_string")]
    statistic: Option<f64>,
}

#[derive(Deserialize)]
struct OtavaJsonPoint {
    #[serde(default)]
    attributes: BTreeMap<String, String>,
    #[serde(default)]
    changes: Vec<OtavaJsonChange>,
}

type HostMetricEntry<'a> = (&'a str, &'a HostFingerprint, &'a [SeriesPoint<'a>]);

/// Runs external Apache Otava (`0.8.1-incubating`) once per active
/// `host_hard_hash` over a generated temporary CSV + `otava.yaml` config,
/// guaranteeing strict hardware-identity isolation across hosts.
fn run_otava_scan(
    otava_bin: &Path,
    by_series: &GroupedSeries<'_>,
    options: ScanOptions,
) -> Result<(Vec<MetricScan>, usize)> {
    let mut by_host: BTreeMap<&str, Vec<HostMetricEntry<'_>>> = BTreeMap::new();
    for ((metric, host_hash), (fp, series)) in by_series {
        by_host.entry(host_hash.as_str()).or_default().push((
            metric.as_str(),
            fp,
            series.as_slice(),
        ));
    }

    let mut metrics_out = Vec::with_capacity(by_series.len());
    let mut total_tests = 0_usize;

    for (host_hash, host_metrics) in by_host {
        let active_metrics: Vec<_> = host_metrics
            .iter()
            .copied()
            .filter(|(_, _, series)| series.len() >= MIN_CHECKPOINTS)
            .collect();
        for (metric, fp, series) in &host_metrics {
            if series.len() < MIN_CHECKPOINTS {
                metrics_out.push(MetricScan {
                    metric: (*metric).to_owned(),
                    host_hard_hash: host_hash.to_owned(),
                    fingerprint: (*fp).clone(),
                    checkpoints: series.len(),
                    change_points: Vec::new(),
                });
            }
        }
        if active_metrics.is_empty() {
            continue;
        }
        let work = tempfile::tempdir().context("creating temporary Apache Otava workspace")?;
        for (slot_idx, (metric, fp, series)) in active_metrics.into_iter().enumerate() {
            let cps = run_otava_metric(otava_bin, work.path(), slot_idx, metric, series, options)?;
            total_tests += 1 + cps.len();
            metrics_out.push(MetricScan {
                metric: metric.to_owned(),
                host_hard_hash: host_hash.to_owned(),
                fingerprint: fp.clone(),
                checkpoints: series.len(),
                change_points: cps,
            });
        }
    }

    metrics_out.sort_by(|a, b| {
        a.metric
            .cmp(&b.metric)
            .then_with(|| a.host_hard_hash.cmp(&b.host_hard_hash))
    });
    Ok((metrics_out, total_tests))
}

fn fallback_otava_timestamp(row_idx: usize) -> String {
    // 2026-01-01T00:00:00Z + row_idx seconds, always valid RFC 3339 for any series length.
    const BASE_EPOCH_SECS: i64 = 1_767_225_600;
    let offset = i64::try_from(row_idx).unwrap_or(i64::MAX - BASE_EPOCH_SECS);
    Timestamp::from_second(BASE_EPOCH_SECS.saturating_add(offset))
        .map_or_else(|_| "2026-01-01T00:00:00Z".to_owned(), |ts| ts.to_string())
}

/// Runs Apache Otava `0.8.1-incubating` on one metric series using its real
/// `otava analyze` CLI flags (`--output json`, `--p-value <alpha>`) and
/// `OTAVA_CONFIG` YAML. Otava's CLI does not expose a `--permutations` flag, so
/// the `>= MIN_OTAVA_PERMUTATIONS` floor is enforced in
/// [`resolve_detector_binary`] and BH/BY FDR is applied across all returned
/// per-metric p-values in [`scan_with`].
fn run_otava_metric(
    otava_bin: &Path,
    work_dir: &Path,
    slot_idx: usize,
    metric: &str,
    series: &[SeriesPoint<'_>],
    options: ScanOptions,
) -> Result<Vec<ChangePoint>> {
    let csv_path = work_dir.join(format!("series_{slot_idx}.csv"));
    let yaml_path = work_dir.join(format!("otava_{slot_idx}.yaml"));
    let col_name = format!("m_{slot_idx}");
    let mut csv = format!("time,commit,{col_name}\n");
    for (row_idx, (ts, commit, value)) in series.iter().enumerate() {
        let time_val = if ts.is_empty() {
            fallback_otava_timestamp(row_idx)
        } else {
            (*ts).to_owned()
        };
        let _ = writeln!(csv, "{time_val},{commit},{value}");
    }
    std::fs::write(&csv_path, csv).with_context(|| format!("writing {}", csv_path.display()))?;

    let yaml = format!(
        "tests:\n  goodfetch_series:\n    type: csv\n    file: {}\n    time_column: time\n    metrics:\n      - {col_name}\n    attributes:\n      - commit\n    csv_options:\n      delimiter: \",\"\n",
        csv_path.display()
    );
    std::fs::write(&yaml_path, yaml).with_context(|| format!("writing {}", yaml_path.display()))?;

    let output = Command::new(otava_bin)
        .args([
            "analyze",
            "goodfetch_series",
            "--output",
            "json",
            "--p-value",
            &options.alpha.to_string(),
        ])
        .env("OTAVA_CONFIG", &yaml_path)
        .output()
        .with_context(|| format!("running Apache Otava `{}`", otava_bin.display()))?;
    if !output.status.success() {
        bail!(
            "Apache Otava `{}` failed (status {}): {}",
            otava_bin.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_otava_json(&stdout, &col_name, series)
        .with_context(|| format!("parsing Apache Otava JSON for `{metric}`"))
}

fn parse_otava_json(
    raw: &str,
    col_name: &str,
    series: &[(&str, &str, f64)],
) -> Result<Vec<ChangePoint>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let root: serde_json::Value =
        serde_json::from_str(trimmed).context("Apache Otava output is not valid JSON")?;
    let mut raw_hits: Vec<(usize, f64, f64)> = Vec::new();

    if let Some(points_val) = root.get("goodfetch_series").and_then(|v| v.as_array()) {
        let points: Vec<OtavaJsonPoint> =
            serde_json::from_value(serde_json::Value::Array(points_val.clone()))
                .context("decoding Apache Otava `goodfetch_series` points")?;
        for point in points {
            let point_commit = point.attributes.get("commit").map(String::as_str);
            for ch in point.changes {
                if ch.metric.as_deref().is_some_and(|m| m != col_name) {
                    continue;
                }
                let idx = ch.index.or_else(|| {
                    let target = ch.commit.as_deref().or(point_commit)?;
                    series.iter().position(|(_, c, _)| *c == target)
                });
                let Some(index) = idx else {
                    continue;
                };
                if index == 0 || index >= series.len() {
                    continue;
                }
                let p_value = ch.pvalue.or(ch.p_value).unwrap_or(0.0);
                let statistic = ch.statistic.unwrap_or(0.0);
                raw_hits.push((index, statistic, p_value));
            }
        }
    } else if let Some(changes_val) = root.get("change_points").and_then(|v| v.as_array()) {
        let changes: Vec<OtavaJsonChange> =
            serde_json::from_value(serde_json::Value::Array(changes_val.clone()))
                .context("decoding Apache Otava `change_points` array")?;
        for ch in changes {
            if ch.metric.as_deref().is_some_and(|m| m != col_name) {
                continue;
            }
            let idx = ch.index.or_else(|| {
                let target = ch.commit.as_deref()?;
                series.iter().position(|(_, c, _)| *c == target)
            });
            let Some(index) = idx else {
                continue;
            };
            if index == 0 || index >= series.len() {
                continue;
            }
            let p_value = ch.pvalue.or(ch.p_value).unwrap_or(0.0);
            let statistic = ch.statistic.unwrap_or(0.0);
            raw_hits.push((index, statistic, p_value));
        }
    }

    raw_hits.sort_by_key(|(idx, _, _)| *idx);
    raw_hits.dedup_by_key(|(idx, _, _)| *idx);

    let values: Vec<f64> = series.iter().map(|(_, _, v)| *v).collect();
    let commits: Vec<&str> = series.iter().map(|(_, c, _)| *c).collect();
    let mut boundaries = vec![0_usize];
    boundaries.extend(raw_hits.iter().map(|(idx, _, _)| *idx));
    boundaries.push(values.len());
    Ok(build_change_points(
        &values,
        &commits,
        &boundaries,
        raw_hits,
    ))
}

/// Applies Benjamini-Hochberg (`BH`) or Benjamini-Yekutieli (`BY`) step-up FDR
/// control across all detected candidate change points, populating `q_value`
/// and dropping candidates whose adjusted `q_value > alpha`.
fn apply_fdr_control(
    metrics: &mut [MetricScan],
    total_tests: usize,
    alpha: f64,
    method: FdrMethod,
) {
    let mut indexed: Vec<(usize, usize, f64)> = Vec::new();
    for (m_idx, scan) in metrics.iter().enumerate() {
        for (c_idx, cp) in scan.change_points.iter().enumerate() {
            indexed.push((m_idx, c_idx, cp.p_value));
        }
    }
    if indexed.is_empty() {
        return;
    }
    let m = total_tests.max(indexed.len());
    #[expect(
        clippy::cast_precision_loss,
        reason = "hypothesis count m is well below 2^52"
    )]
    let harmonic = match method {
        FdrMethod::Bh => 1.0_f64,
        FdrMethod::By => (1..=m).map(|k| 1.0 / k as f64).sum::<f64>(),
    };
    indexed.sort_by(|a, b| a.2.total_cmp(&b.2));

    let k = indexed.len();
    let mut q_values = vec![1.0_f64; k];
    let mut running_min = 1.0_f64;
    for rank_rev in (0..k).rev() {
        #[expect(clippy::cast_precision_loss, reason = "rank and m are well below 2^52")]
        let adjusted = (indexed[rank_rev].2 * (m as f64) * harmonic) / ((rank_rev + 1) as f64);
        running_min = running_min.min(adjusted.min(1.0));
        q_values[rank_rev] = running_min;
    }

    let mut keep_map: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for (pos, &(m_idx, c_idx, _)) in indexed.iter().enumerate() {
        if q_values[pos] <= alpha {
            keep_map.insert((m_idx, c_idx), q_values[pos]);
        }
    }

    for (m_idx, scan) in metrics.iter_mut().enumerate() {
        let mut retained = Vec::new();
        for (c_idx, mut cp) in std::mem::take(&mut scan.change_points)
            .into_iter()
            .enumerate()
        {
            if let Some(&q) = keep_map.get(&(m_idx, c_idx)) {
                cp.q_value = q;
                retained.push(cp);
            }
        }
        scan.change_points = retained;
    }
}

/// Renders `report` as concise human-readable lines for `just perf drift-scan`.
pub(crate) fn render_report(report: &ScanReport) -> String {
    let mut out = String::new();
    if report.active {
        let active_series = report
            .metrics
            .iter()
            .filter(|m| m.checkpoints >= report.min_checkpoints)
            .count();
        let total_found: usize = report.metrics.iter().map(|m| m.change_points.len()).sum();
        let _ = writeln!(
            out,
            "perf drift-scan: scanned {} active series ({} total checkpoints, detector={}, fdr={}, alpha={}, permutations={}): {} step change(s) detected.",
            active_series,
            report.total_checkpoints,
            report.detector,
            report.fdr_method.label(),
            report.alpha,
            report.permutations,
            total_found
        );
        for metric in &report.metrics {
            let short_host = &metric.host_hard_hash[..metric.host_hard_hash.len().min(19)];
            for cp in &metric.change_points {
                let _ = writeln!(
                    out,
                    "  step change: {} [{} / {}] at commit {} (index {}): {:.2} -> {:.2} ({:+.2}%, p={:.4}, q={:.4})",
                    metric.metric,
                    metric.fingerprint.cpu_model,
                    short_host,
                    cp.commit,
                    cp.index,
                    cp.before_median,
                    cp.after_median,
                    cp.percent_change,
                    cp.p_value,
                    cp.q_value,
                );
            }
        }
    } else {
        let _ = writeln!(
            out,
            "perf drift-scan: {} checkpoint(s) recorded across {} series (need at least {} per metric+host series to run {}).",
            report.total_checkpoints,
            report.metrics.len(),
            report.min_checkpoints,
            report.detector,
        );
    }
    if let Some(cost) = &report.cost_per_merge {
        let per_merge = cost
            .wall_seconds_per_merge
            .map_or_else(|| "n/a".to_owned(), |s| format!("{s:.1}s"));
        let overhead = cost
            .retry_overhead_ratio
            .map_or_else(|| "n/a".to_owned(), |r| format!("{r:.2}x"));
        let usd = cost
            .estimated_usd_per_merge
            .map(|u| format!(", est=${u:.4}/merge"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "gate cost-per-merge: {} attempts ({} passed, {} failed), total={:.1}s, wall/merge={}, retry_overhead={}, p50={:.1}s, p95={:.1}s{}",
            cost.attempts,
            cost.passed_merges,
            cost.failed_attempts,
            cost.total_wall_seconds,
            per_merge,
            overhead,
            cost.median_request_to_verdict_seconds,
            cost.p95_request_to_verdict_seconds,
            usd,
        );
        for row in &cost.by_gate {
            let gate_per_merge = row
                .wall_seconds_per_merge
                .map_or_else(|| "n/a".to_owned(), |s| format!("{s:.1}s"));
            let _ = writeln!(
                out,
                "  gate {}: {} attempts ({} passed, {} failed), wall/merge={}, p50={:.1}s, p95={:.1}s",
                row.gate,
                row.attempts,
                row.passed,
                row.failed,
                gate_per_merge,
                row.median_seconds,
                row.p95_seconds,
            );
        }
    }
    out
}

/// Pure Matteson & James (2014) Section 2.2 hierarchical E-Divisive
/// change-point detector on a 1D series `values` paired with `commits`.
///
/// At each hierarchical iteration, maximizes the unclipped energy-distance
/// statistic `Q_hat(tau, kappa)` over all valid `(tau, kappa)` pairs across
/// existing segments `[boundaries[k]..boundaries[k+1]]` (so transient pulses
/// with `kappa < end` are detected alongside permanent step shifts), then
/// evaluates significance by permuting observations **within each existing
/// segment** and taking the global maximum statistic across segments.
#[cfg(test)]
pub(crate) fn edivisive_detect(
    values: &[f64],
    commits: &[&str],
    alpha: f64,
    permutations: usize,
) -> Vec<ChangePoint> {
    edivisive_detect_counted(values, commits, alpha, permutations).0
}

fn edivisive_detect_counted(
    values: &[f64],
    commits: &[&str],
    alpha: f64,
    permutations: usize,
) -> (Vec<ChangePoint>, usize) {
    assert_eq!(values.len(), commits.len());
    if values.len() < 2 * MIN_SEGMENT_LEN || permutations == 0 {
        return (Vec::new(), 0);
    }
    let mut rng = SplitMix64::new(PERMUTATION_SEED);
    let mut boundaries = vec![0, values.len()];
    let mut accepted: Vec<(usize, f64, f64)> = Vec::new();
    let mut scratch = values.to_vec();
    let mut prefix_buf = Vec::new();
    let mut tests_run = 0_usize;

    while let Some((best_global_index, obs_stat)) =
        global_best_split(values, &boundaries, &mut prefix_buf)
    {
        if obs_stat <= 1e-12 {
            break;
        }
        tests_run += 1;
        let mut greater_or_equal = 0_usize;
        for _ in 0..permutations {
            scratch.copy_from_slice(values);
            for window in boundaries.windows(2) {
                rng.shuffle(&mut scratch[window[0]..window[1]]);
            }
            if let Some((_, perm_stat)) = global_best_split(&scratch, &boundaries, &mut prefix_buf)
                && perm_stat >= obs_stat
            {
                greater_or_equal += 1;
            }
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "permutation counts are small integers well below 2^52"
        )]
        let p_value = (1 + greater_or_equal) as f64 / (1 + permutations) as f64;
        if p_value <= alpha {
            accepted.push((best_global_index, obs_stat, p_value));
            let pos = boundaries
                .binary_search(&best_global_index)
                .expect_err("invariant: split index is strictly inside an existing segment");
            boundaries.insert(pos, best_global_index);
        } else {
            break;
        }
    }

    accepted.sort_by_key(|(idx, _, _)| *idx);
    let cps = build_change_points(values, commits, &boundaries, accepted);
    (cps, tests_run)
}

fn build_change_points(
    values: &[f64],
    commits: &[&str],
    boundaries: &[usize],
    accepted: Vec<(usize, f64, f64)>,
) -> Vec<ChangePoint> {
    accepted
        .into_iter()
        .enumerate()
        .map(|(pos, (index, statistic, p_value))| {
            let before = &values[boundaries[pos]..index];
            let after = &values[index..boundaries[pos + 2]];
            let before_median = median_f64(before);
            let after_median = median_f64(after);
            let percent_change = if before_median.abs() > 1e-12 {
                (after_median - before_median) / before_median * 100.0
            } else {
                0.0
            };
            ChangePoint {
                index,
                commit: commits[index].to_owned(),
                before_median,
                after_median,
                percent_change,
                statistic,
                p_value,
                q_value: p_value,
            }
        })
        .collect()
}

/// Finds the single global split `(global_index, max_stat)` maximizing
/// unclipped `Q_hat(tau, kappa)` across all segments defined by `boundaries`.
fn global_best_split(
    values: &[f64],
    boundaries: &[usize],
    prefix_buf: &mut Vec<f64>,
) -> Option<(usize, f64)> {
    let mut best: Option<(usize, f64)> = None;
    for window in boundaries.windows(2) {
        let (start, end) = (window[0], window[1]);
        if let Some((local_tau, stat)) = best_split(&values[start..end], prefix_buf)
            && best.is_none_or(|(_, current)| stat > current)
        {
            best = Some((start + local_tau, stat));
        }
    }
    best
}

/// Finds the split index `tau` maximizing the Matteson & James (2014) Section
/// 2.2 unclipped energy-distance statistic `Q_hat(tau, kappa)` over ALL valid
/// `(tau, kappa)` pairs:
/// - `MIN_SEGMENT_LEN <= tau <= n - MIN_SEGMENT_LEN`
/// - `tau + MIN_SEGMENT_LEN <= kappa <= n`
///
/// Uses an O(n^2) 2D pairwise-distance prefix-sum table so every `(tau, kappa)`
/// evaluation is O(1) without clipping negative null energy estimates to `0.0`.
fn best_split(segment: &[f64], prefix_buf: &mut Vec<f64>) -> Option<(usize, f64)> {
    let n = segment.len();
    if n < 2 * MIN_SEGMENT_LEN {
        return None;
    }
    let stride = n + 1;
    let total_cells = stride * stride;
    prefix_buf.clear();
    prefix_buf.resize(total_cells, 0.0);
    for i in 0..n {
        let mut row_acc = 0.0_f64;
        let row_offset = (i + 1) * stride;
        let prev_row_offset = i * stride;
        let xi = segment[i];
        for j in 0..n {
            row_acc += (xi - segment[j]).abs();
            prefix_buf[row_offset + j + 1] = prefix_buf[prev_row_offset + j + 1] + row_acc;
        }
    }

    let box_sum = |r0: usize, r1: usize, c0: usize, c1: usize| -> f64 {
        prefix_buf[r1 * stride + c1] - prefix_buf[r0 * stride + c1] - prefix_buf[r1 * stride + c0]
            + prefix_buf[r0 * stride + c0]
    };

    let mut best_tau = MIN_SEGMENT_LEN;
    let mut best_stat = f64::NEG_INFINITY;
    for tau in MIN_SEGMENT_LEN..=(n - MIN_SEGMENT_LEN) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "segment lengths are far below 2^52"
        )]
        let left_len = tau as f64;
        let left_sum = box_sum(0, tau, 0, tau);
        let left_mean = left_sum / (left_len * (left_len - 1.0));
        for kappa in (tau + MIN_SEGMENT_LEN)..=n {
            #[expect(
                clippy::cast_precision_loss,
                reason = "segment lengths are far below 2^52"
            )]
            let right_len = (kappa - tau) as f64;
            let cross_sum = box_sum(0, tau, tau, kappa);
            let right_sum = box_sum(tau, kappa, tau, kappa);
            let cross_mean = cross_sum / (left_len * right_len);
            let right_mean = right_sum / (right_len * (right_len - 1.0));
            // Unclipped unbiased U-statistic energy estimate (Matteson & James 2014).
            let energy = 2.0 * cross_mean - left_mean - right_mean;
            let stat = (left_len * right_len / (left_len + right_len)) * energy;
            if stat > best_stat {
                best_stat = stat;
                best_tau = tau;
            }
        }
    }
    best_stat.is_finite().then_some((best_tau, best_stat))
}

fn median_f64(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    }
}

fn percentile_f64(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "percentile index on small non-empty slice fits in usize"
    )]
    let idx = (((sorted.len() - 1) as f64) * p).ceil() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Small deterministic `SplitMix64` PRNG for reproducible permutation tests.
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "modulo by slice index (<= usize::MAX) always fits in usize"
            )]
            let j = (self.next_u64() % (i as u64 + 1)) as usize;
            slice.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::reference_cache::{
        OptimizationFlag, PgoDisclosure, TransparentHugePagesState,
    };

    fn sample_fingerprint() -> HostFingerprint {
        HostFingerprint {
            cpu_model: "AMD EPYC 7763".to_owned(),
            kernel: "Linux 6.8.0".to_owned(),
            rustc_version: "rustc 1.99.0".to_owned(),
            ci_image_digest: "goodfetch-ci:0123456789abcdef".to_owned(),
            ..HostFingerprint::default()
        }
    }

    fn sample_host_hard(cpu_model: &str, governor: &str) -> HostIdentityHard {
        HostIdentityHard {
            arch: "x86_64".to_owned(),
            os: "linux".to_owned(),
            kernel: "Linux 6.8.0".to_owned(),
            cpu_model: cpu_model.to_owned(),
            cpu_stepping: Some("1".to_owned()),
            cpu_microcode: Some("0xa0011d1".to_owned()),
            logical_cpus: 32,
            smt_enabled: Some(false),
            numa_nodes: Some(1),
            physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
            cpu_governor: Some(governor.to_owned()),
            turbo_enabled: Some(false),
            thp_state: TransparentHugePagesState::Madvise,
            allocator: "mimalloc".to_owned(),
            build_profile: "bench".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
        }
    }

    /// Deterministic symmetric zero-mean noise (~±0.4%) for 20-point synthetic series.
    const NOISE_20: [f64; 20] = [
        -3.2, 2.8, -1.5, 4.1, -2.6, 1.9, -3.7, 2.2, -0.9, 1.4, -2.1, 3.5, -1.8, 2.9, -3.4, 1.1,
        -2.5, 3.1, -1.2, 2.0,
    ];

    /// Pure unit test (#4162 AC3): exact localization of a synthetic `+3%` step
    /// in a 20-point noisy series to its exact introducing commit.
    #[test]
    fn edivisive_localizes_synthetic_three_percent_step_in_noisy_20_point_series() {
        let step_at = 11;
        let commits: Vec<String> = (0..20).map(|i| format!("commit-{i:02}")).collect();
        let commit_refs: Vec<&str> = commits.iter().map(String::as_str).collect();
        let values: Vec<f64> = NOISE_20
            .iter()
            .enumerate()
            .map(|(i, &noise)| {
                let base = if i < step_at { 1000.0 } else { 1030.0 };
                base + noise
            })
            .collect();

        let detected = edivisive_detect(&values, &commit_refs, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);

        assert_eq!(
            detected.len(),
            1,
            "expected exactly 1 step change, got {detected:?}"
        );
        assert_eq!(detected[0].index, step_at);
        assert_eq!(detected[0].commit, "commit-11");
        assert!(
            (detected[0].percent_change - 3.0).abs() < 0.6,
            "expected ~+3% shift, got {:.2}%",
            detected[0].percent_change
        );
        assert!(detected[0].p_value <= DEFAULT_ALPHA);
    }

    /// Pure unit test (#4162 AC3): zero false alarms on a stationary A/A noisy
    /// series across 20 checkpoints.
    #[test]
    fn edivisive_raises_zero_false_alarms_on_stationary_aa_series() {
        let commits: Vec<String> = (0..20).map(|i| format!("aa-{i:02}")).collect();
        let commit_refs: Vec<&str> = commits.iter().map(String::as_str).collect();
        let values: Vec<f64> = NOISE_20.iter().map(|&noise| 1000.0 + noise).collect();

        let detected = edivisive_detect(&values, &commit_refs, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);

        assert!(
            detected.is_empty(),
            "stationary A/A series must raise zero false alarms, got {detected:?}"
        );
    }

    /// Partitioning by `HostFingerprint`: a compiler/host upgrade shifting a
    /// metric by +20% across two 10-checkpoint fingerprints does NOT fabricate
    /// a code regression and stays inactive until a single fingerprint has 15+.
    #[test]
    fn scan_partitions_by_host_fingerprint_preventing_cross_host_false_alarms() {
        let fp1 = sample_fingerprint();
        let fp2 = HostFingerprint {
            rustc_version: "rustc 2.0.0".to_owned(),
            ..fp1.clone()
        };
        let mut checkpoints = Vec::new();
        for (i, &noise) in NOISE_20.iter().enumerate() {
            let (fp, base) = if i < 10 {
                (fp1.clone(), 1000.0)
            } else {
                (fp2.clone(), 1200.0)
            };
            checkpoints.push(new_checkpoint(
                format!("sha-{i:02}"),
                CheckpointKind::Manual,
                fp,
                BTreeMap::from([("engine/dispatch Ir".to_owned(), base + noise)]),
            ));
        }

        let report = scan(&checkpoints, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);
        assert!(
            !report.active,
            "neither host fingerprint series has 15 checkpoints yet"
        );
        assert_eq!(report.metrics.len(), 2);
        assert!(report.metrics.iter().all(|m| m.change_points.is_empty()));
    }

    /// Append-only JSONL round-trip and `< 15` checkpoint activation guard.
    #[test]
    fn append_only_series_round_trips_and_requires_15_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let series_path = dir.path().join("perf-checkpoints.jsonl");
        let fp = sample_fingerprint();

        for (i, &noise) in NOISE_20.iter().enumerate().take(14) {
            let cp = new_checkpoint(
                format!("sha-{i:02}"),
                if i % 5 == 0 {
                    CheckpointKind::Milestone
                } else {
                    CheckpointKind::Manual
                },
                fp.clone(),
                BTreeMap::from([("engine/dispatch Ir".to_owned(), 1000.0 + noise)]),
            );
            append(&series_path, &cp).unwrap();
        }
        let read = read_all(&series_path).unwrap();
        assert_eq!(read.len(), 14);
        let below = scan(&read, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);
        assert!(!below.active);
        assert!(render_report(&below).contains("need at least 15"));

        // Append 6 more checkpoints with a +3% step starting at index 14 -> active scan detects it!
        for (i, &noise) in NOISE_20.iter().enumerate().skip(14) {
            let cp = new_checkpoint(
                format!("sha-{i:02}"),
                CheckpointKind::Manual,
                fp.clone(),
                BTreeMap::from([("engine/dispatch Ir".to_owned(), 1030.0 + noise)]),
            );
            append(&series_path, &cp).unwrap();
        }
        let all = read_all(&series_path).unwrap();
        assert_eq!(all.len(), 20);
        let active = scan(&all, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);
        assert!(active.active);
        assert_eq!(active.metrics.len(), 1);
        assert_eq!(active.metrics[0].change_points.len(), 1);
        assert_eq!(active.metrics[0].change_points[0].commit, "sha-14");
    }

    /// Ticket #4722: default checkpoint series resolves into the persisted
    /// `local-controlled-reports/performance-series/<host_hard_hash>/` folder
    /// (identical across main checkout and linked worktrees, never inside
    /// `.git/` or `target/`).
    #[test]
    fn default_path_resolves_to_controlled_reports_outside_git_and_target() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&repo, &["init", "--quiet"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "--quiet", "-m", "init"]);

        let wt = dir.path().join("wt-slot");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "wt",
                wt.to_str().unwrap(),
            ],
        );

        let host = sample_host_hard("AMD EPYC 7763", "performance");
        let hash = host.host_hard_hash();
        let from_main = default_path_for_host(&repo, &hash);
        let from_wt = default_path_for_host(&wt, &hash);
        assert_eq!(from_main, from_wt);
        assert!(
            from_main.ends_with(
                Path::new(DEFAULT_SERIES_SUBDIR)
                    .join(host_hash_slug(&hash))
                    .join(DEFAULT_SERIES_FILE)
            ),
            "unexpected controlled-reports checkpoint path: {}",
            from_main.display()
        );
        let path_str = from_main.to_string_lossy();
        assert!(
            !path_str.contains("/.git/") && !path_str.contains("/target/"),
            "checkpoint series must never live inside .git or target: {path_str}"
        );
        assert!(
            !from_main.starts_with(&wt),
            "checkpoint series must live outside worktree: {}",
            from_main.display()
        );
    }

    /// Ticket #4722: default permutation count is >= 3,839 and variable right
    /// endpoint `kappa` detects a short transient pulse (both start and end
    /// change points) that fixed `kappa = n` misses.
    #[test]
    fn edivisive_detects_transient_pulse_and_uses_at_least_3839_permutations() {
        const {
            assert!(
                DEFAULT_PERMUTATIONS >= 3_839,
                "default permutations must be >= 3839 for FDR power"
            );
        }
        // 24-point series: baseline 1000 for 0..9, +3% pulse 1030 for 9..14,
        // returns to baseline 1000 for 14..24.
        let noise: [f64; 24] = [
            -2.1, 1.8, -1.4, 2.5, -1.9, 1.2, -2.4, 1.6, -0.8, 1.1, -1.7, 2.2, -1.3, 1.9, -2.0, 0.9,
            -1.5, 2.1, -1.1, 1.4, -1.8, 2.0, -0.9, 1.3,
        ];
        let commits: Vec<String> = (0..24).map(|i| format!("pulse-{i:02}")).collect();
        let commit_refs: Vec<&str> = commits.iter().map(String::as_str).collect();
        let values: Vec<f64> = noise
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let base = if (9..14).contains(&i) { 1030.0 } else { 1000.0 };
                base + n
            })
            .collect();

        let detected = edivisive_detect(&values, &commit_refs, DEFAULT_ALPHA, DEFAULT_PERMUTATIONS);
        let indices: Vec<usize> = detected.iter().map(|cp| cp.index).collect();
        assert_eq!(
            indices,
            vec![9, 14],
            "expected both pulse onset (9) and recovery (14), got {detected:?}"
        );
    }

    /// Ticket #4722: strict `HostIdentityHard` separation keeps distinct
    /// hardware/governor hashes in separate series even when their legacy
    /// `HostFingerprint` fields are identical, and `read_all` aggregates a
    /// directory of per-host files while preserving strict isolation.
    #[test]
    fn host_identity_hard_strictly_isolates_series_on_disk_and_in_scan() {
        let dir = tempfile::tempdir().unwrap();
        let series_root = dir.path().join(DEFAULT_SERIES_SUBDIR);
        let fp = sample_fingerprint();
        let host_a = sample_host_hard("AMD EPYC 7763", "performance");
        let host_b = sample_host_hard("AMD EPYC 7763", "powersave");
        assert_ne!(host_a.host_hard_hash(), host_b.host_hard_hash());

        let path_a = series_root
            .join(host_hash_slug(&host_a.host_hard_hash()))
            .join(DEFAULT_SERIES_FILE);
        let path_b = series_root
            .join(host_hash_slug(&host_b.host_hard_hash()))
            .join(DEFAULT_SERIES_FILE);

        // Host A has 20 stationary checkpoints at ~1000; Host B has 20
        // stationary checkpoints at ~1500. Mixed together they would look like
        // a massive +50% step, but strict HostIdentityHard separation must
        // yield zero false alarms!
        for (i, &noise) in NOISE_20.iter().enumerate() {
            append(
                &path_a,
                &new_host_checkpoint(
                    format!("a-{i:02}"),
                    CheckpointKind::Manual,
                    host_a.clone(),
                    fp.clone(),
                    BTreeMap::from([("engine/dispatch Ir".to_owned(), 1000.0 + noise)]),
                ),
            )
            .unwrap();
            append(
                &path_b,
                &new_host_checkpoint(
                    format!("b-{i:02}"),
                    CheckpointKind::Manual,
                    host_b.clone(),
                    fp.clone(),
                    BTreeMap::from([("engine/dispatch Ir".to_owned(), 1500.0 + noise)]),
                ),
            )
            .unwrap();
        }

        let all = read_all(&series_root).unwrap();
        assert_eq!(all.len(), 40);
        let report = scan_with(
            &all,
            ScanOptions {
                alpha: DEFAULT_ALPHA,
                permutations: DEFAULT_PERMUTATIONS,
                fdr: FdrMethod::By,
                detector: DetectorBackend::Builtin,
                hourly_rate_usd: None,
            },
        )
        .unwrap();
        assert!(report.active);
        assert_eq!(report.metrics.len(), 2);
        assert!(
            report.metrics.iter().all(|m| m.change_points.is_empty()),
            "distinct HostIdentityHard series must never fabricate cross-host alarms: {report:?}"
        );
    }

    /// Ticket #4722: BH and BY FDR multiplicity control populate `q_value` and
    /// retain a real step shift among 20 stationary sibling metrics with
    /// `B = 3,839` permutations.
    #[test]
    fn fdr_bh_and_by_retain_real_step_among_many_stationary_metrics() {
        let fp = sample_fingerprint();
        let host = sample_host_hard("AMD EPYC 7763", "performance");
        let mut checkpoints = Vec::new();
        for (i, &noise) in NOISE_20.iter().enumerate() {
            let mut metrics = BTreeMap::new();
            for m in 0..19 {
                metrics.insert(format!("stationary/metric_{m:02}"), 1000.0 + noise);
            }
            let regressed = if i < 11 { 1000.0 } else { 1035.0 } + noise;
            metrics.insert("regressed/metric".to_owned(), regressed);
            checkpoints.push(new_host_checkpoint(
                format!("fdr-{i:02}"),
                CheckpointKind::Manual,
                host.clone(),
                fp.clone(),
                metrics,
            ));
        }

        for method in [FdrMethod::Bh, FdrMethod::By] {
            let report = scan_with(
                &checkpoints,
                ScanOptions {
                    alpha: DEFAULT_ALPHA,
                    permutations: DEFAULT_PERMUTATIONS,
                    fdr: method,
                    detector: DetectorBackend::Builtin,
                    hourly_rate_usd: None,
                },
            )
            .unwrap();
            let regressed = report
                .metrics
                .iter()
                .find(|m| m.metric == "regressed/metric")
                .expect("regressed metric present");
            assert_eq!(
                regressed.change_points.len(),
                1,
                "FDR {method:?} with 3839 permutations must retain real step shift: {regressed:?}"
            );
            assert_eq!(regressed.change_points[0].commit, "fdr-11");
            assert!(regressed.change_points[0].q_value <= DEFAULT_ALPHA);
            let false_alarms: usize = report
                .metrics
                .iter()
                .filter(|m| m.metric != "regressed/metric")
                .map(|m| m.change_points.len())
                .sum();
            assert_eq!(
                false_alarms, 0,
                "stationary sibling metrics must yield zero false alarms under {method:?}"
            );
        }
    }

    /// Ticket #4722: gate-timing ingestion feeds `goodfetch-gate-timings.jsonl`
    /// into longitudinal drift detection and cost-per-merge reporting
    /// idempotently without modifying the gate timings file.
    #[test]
    fn gate_timing_ingestion_reports_drift_and_cost_per_merge_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let timings_path = dir.path().join("goodfetch-gate-timings.jsonl");
        let series_path = dir.path().join("perf-checkpoints.jsonl");
        let fp = sample_fingerprint();
        let host = sample_host_hard("AMD EPYC 7763", "performance");

        let mut lines = String::new();
        for i in 0..20_u64 {
            let (secs, outcome, exit_status) = if i < 12 {
                (
                    100 + (i % 3) * 2,
                    if i % 5 == 0 { "fail" } else { "pass" },
                    i32::from(i % 5 == 0),
                )
            } else {
                (160 + (i % 3) * 2, "pass", 0)
            };
            let _ = writeln!(
                lines,
                r#"{{"schema_version":2,"recorded_at":"2026-12-13T10:{i:02}:00Z","pr":{pr},"head":"gate-{i:02}","gate":"t2","outcome":"{outcome}","exit_status":{exit_status},"pre_filter_seconds":3,"lock_wait_seconds":5,"compile_seconds":40,"link_seconds":10,"compat_check_seconds":4,"request_to_verdict_seconds":{secs}}}"#,
                pr = 5000 + i
            );
        }
        std::fs::write(&timings_path, &lines).unwrap();

        let first = ingest_gate_timings(&series_path, &timings_path, &host, &fp).unwrap();
        assert_eq!(first, 20);
        // Re-ingesting the same timings file is idempotent.
        let second = ingest_gate_timings(&series_path, &timings_path, &host, &fp).unwrap();
        assert_eq!(second, 0);

        let all = read_all(&series_path).unwrap();
        let report = scan_with(
            &all,
            ScanOptions {
                alpha: DEFAULT_ALPHA,
                permutations: DEFAULT_PERMUTATIONS,
                fdr: FdrMethod::Bh,
                detector: DetectorBackend::Builtin,
                hourly_rate_usd: Some(0.36),
            },
        )
        .unwrap();
        assert!(report.active);
        let gate_metric = report
            .metrics
            .iter()
            .find(|m| m.metric == "gate/t2/request_to_verdict_seconds")
            .expect("gate timing metric present");
        assert_eq!(gate_metric.change_points.len(), 1);
        assert_eq!(gate_metric.change_points[0].commit, "gate-12");

        let cost = report
            .cost_per_merge
            .as_ref()
            .expect("cost_per_merge summary present");
        assert_eq!(cost.attempts, 20);
        assert_eq!(cost.passed_merges, 17);
        assert_eq!(cost.failed_attempts, 3);
        assert!(cost.wall_seconds_per_merge.unwrap() > 140.0);
        assert!(cost.retry_overhead_ratio.unwrap() > 1.0);
        assert!(cost.estimated_usd_per_merge.unwrap() > 0.0);
        let rendered = render_report(&report);
        assert!(rendered.contains("gate cost-per-merge:"));
        assert!(rendered.contains("gate t2:"));

        // Combining persisted checkpoints with the same gate-timings file must not double-count.
        let mut combined = all;
        let extra = read_gate_timings_as_checkpoints(&timings_path, &host, &fp).unwrap();
        extend_deduplicated(&mut combined, extra);
        assert_eq!(combined.len(), 20);
    }

    #[test]
    fn otava_json_parses_string_and_numeric_pvalues_and_auto_enforces_permutation_floor() {
        let series: Vec<(&str, &str, f64)> = (0..16)
            .map(|i| {
                let value = if i < 10 { 100.0 } else { 150.0 };
                let commit = if i == 10 { "c10" } else { "c00" };
                ("", commit, value)
            })
            .collect();

        // Real Apache Otava `otava/report.py --output json` format emits string `"pvalue"`.
        let real_otava_json = r#"{
            "goodfetch_series": [
                {
                    "time": 1767225610,
                    "attributes": {"commit": "c10"},
                    "changes": [
                        {
                            "metric": "m_0",
                            "index": 10,
                            "forward_change_percent": "50",
                            "backward_change_percent": "-33",
                            "magnitude": "0.500000",
                            "mean_before": "100.000000",
                            "stddev_before": "0.000000",
                            "mean_after": "150.000000",
                            "stddev_after": "0.000000",
                            "pvalue": "0.000005"
                        }
                    ]
                }
            ]
        }"#;
        let parsed = parse_otava_json(real_otava_json, "m_0", &series)
            .expect("real Apache Otava string pvalue JSON must parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].index, 10);
        assert!((parsed[0].p_value - 0.000_005).abs() < 1e-12);

        // Numeric JSON pvalue remains accepted as well.
        let numeric_json = r#"{
            "goodfetch_series": [
                {
                    "attributes": {"commit": "c10"},
                    "changes": [{"metric": "m_0", "index": 10, "pvalue": 0.00026, "statistic": 42.5}]
                }
            ]
        }"#;
        let parsed_num = parse_otava_json(numeric_json, "m_0", &series)
            .expect("numeric pvalue JSON must also parse");
        assert_eq!(parsed_num.len(), 1);
        assert!((parsed_num[0].p_value - 0.000_26).abs() < 1e-12);

        // Malformed string pvalue fails cleanly.
        let bad_json = r#"{
            "goodfetch_series": [
                {
                    "attributes": {"commit": "c10"},
                    "changes": [{"metric": "m_0", "index": 10, "pvalue": "not-a-number"}]
                }
            ]
        }"#;
        assert!(parse_otava_json(bad_json, "m_0", &series).is_err());

        // Fallback timestamps remain valid ISO-8601 past 60 rows.
        assert_eq!(fallback_otava_timestamp(0), "2026-01-01T00:00:00Z");
        assert_eq!(fallback_otava_timestamp(60), "2026-01-01T00:01:00Z");
        assert_eq!(fallback_otava_timestamp(65), "2026-01-01T00:01:05Z");
        assert_eq!(fallback_otava_timestamp(3661), "2026-01-01T01:01:01Z");

        // Auto mode enforces MIN_OTAVA_PERMUTATIONS whenever Otava is selected.
        let low_opts = ScanOptions {
            permutations: 100,
            detector: DetectorBackend::Auto,
            ..ScanOptions::default()
        };
        let err = resolve_detector_binary_with(low_opts, Some(PathBuf::from("/usr/bin/otava")))
            .expect_err("Auto mode must reject permutations < 3839 when Otava is available");
        assert!(err.to_string().contains("3839"), "{err}");
        assert!(
            resolve_detector_binary_with(low_opts, None)
                .expect("Auto mode falls back to builtin cleanly when Otava is absent")
                .is_none()
        );
    }
}
