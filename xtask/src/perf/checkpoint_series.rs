//! Append-only local checkpoint series and read-only E-Divisive drift scanner
//! (amended ADR 0071, Spec #4141 / #4162).
//!
//! Records manual and milestone `main` performance checkpoints into a strictly
//! local, append-only JSONL series outside Git (default
//! `<git-common-dir>/goodfetch-perf/perf-checkpoints.jsonl`, zero scheduled
//! crons), and
//! provides a read-only Matteson & James (2014) Section 2.2 hierarchical
//! E-Divisive change-point scan (`just perf drift-scan` / `xtask perf
//! drift-scan`) partitioned by [`HostFingerprint`] and active once at least
//! [`MIN_CHECKPOINTS`] (15) checkpoints exist for a `(metric, fingerprint)`
//! series to localize slow cumulative step changes under `+5%` directly to
//! their introducing commit.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::reference_cache::HostFingerprint;

/// Schema version for lines in the append-only local checkpoint JSONL series.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Default subdirectory inside `<git-common-dir>` for shared append-only perf
/// history outside ephemeral worktrees and `target/` (`#4474` D1 history-only).
pub(crate) const DEFAULT_SERIES_SUBDIR: &str = "goodfetch-perf";

/// Default local checkpoint series filename inside `<git-common-dir>/goodfetch-perf/`.
pub(crate) const DEFAULT_SERIES_FILE: &str = "perf-checkpoints.jsonl";

/// Minimum number of checkpoints required per `(metric, host_fingerprint)`
/// series before E-Divisive activates (#4162).
pub(crate) const MIN_CHECKPOINTS: usize = 15;

/// Default permutation significance threshold.
pub(crate) const DEFAULT_ALPHA: f64 = 0.05;

/// Default number of permutations for the E-Divisive significance test.
pub(crate) const DEFAULT_PERMUTATIONS: usize = 499;

/// Minimum length of each sub-segment produced by a change-point split.
const MIN_SEGMENT_LEN: usize = 3;

/// Deterministic seed for E-Divisive permutation testing (reproducible scans).
const PERMUTATION_SEED: u64 = 0x4162_E017_D1F5_2026;

/// How a checkpoint was recorded on `main` (never from scheduled crons).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckpointKind {
    Manual,
    Milestone,
}

/// One append-only checkpoint line recorded on `main`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checkpoint {
    pub(crate) schema_version: u32,
    pub(crate) commit: String,
    pub(crate) recorded_at: String,
    pub(crate) kind: CheckpointKind,
    pub(crate) fingerprint: HostFingerprint,
    pub(crate) metrics: BTreeMap<String, f64>,
}

/// Default strictly host-local path for the append-only checkpoint JSONL file:
/// `<git-common-dir>/goodfetch-perf/perf-checkpoints.jsonl`, shared across
/// worktrees of the same clone outside ephemeral `target/` directories.
///
/// `perf-reference-cache.json` intentionally remains per-target-directory and
/// is NOT stored here.
pub(crate) fn default_path(root: &Path) -> PathBuf {
    let common = crate::git::line(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_or_else(|_| root.join(".git"), PathBuf::from);
    common.join(DEFAULT_SERIES_SUBDIR).join(DEFAULT_SERIES_FILE)
}

/// Builds a [`Checkpoint`] stamped with the current UTC timestamp.
pub(crate) fn new_checkpoint(
    commit: String,
    kind: CheckpointKind,
    fingerprint: HostFingerprint,
    metrics: BTreeMap<String, f64>,
) -> Checkpoint {
    Checkpoint {
        schema_version: SCHEMA_VERSION,
        commit,
        recorded_at: Timestamp::now().to_string(),
        kind,
        fingerprint,
        metrics,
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

/// Reads all checkpoints from `path` in append order. Returns an empty list
/// when `path` does not exist yet.
pub(crate) fn read_all(path: &Path) -> Result<Vec<Checkpoint>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut checkpoints = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.with_context(|| format!("reading {}:{}", path.display(), index + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let checkpoint: Checkpoint = serde_json::from_str(trimmed)
            .with_context(|| format!("parsing {}:{}", path.display(), index + 1))?;
        checkpoints.push(checkpoint);
    }
    Ok(checkpoints)
}

/// One significant step change localized by E-Divisive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ChangePoint {
    /// Zero-based index into the `(metric, fingerprint)` series where the new
    /// regime begins.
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
    /// Permutation test p-value.
    pub(crate) p_value: f64,
}

/// Per-`(metric, host_fingerprint)` scan outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MetricScan {
    pub(crate) metric: String,
    pub(crate) fingerprint: HostFingerprint,
    pub(crate) checkpoints: usize,
    pub(crate) change_points: Vec<ChangePoint>,
}

/// Overall read-only drift-scan report across all `(metric, fingerprint)` series.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ScanReport {
    pub(crate) total_checkpoints: usize,
    pub(crate) min_checkpoints: usize,
    pub(crate) alpha: f64,
    pub(crate) permutations: usize,
    pub(crate) active: bool,
    pub(crate) metrics: Vec<MetricScan>,
}

/// Runs a read-only E-Divisive scan over `checkpoints`, strictly partitioned by
/// `(metric, HostFingerprint)` so environment/compiler/CPU transitions never
/// masquerade as code regressions. Activates once at least one
/// `(metric, fingerprint)` series reaches [`MIN_CHECKPOINTS`] (15) points.
pub(crate) fn scan(checkpoints: &[Checkpoint], alpha: f64, permutations: usize) -> ScanReport {
    let mut by_series: BTreeMap<(&str, &HostFingerprint), Vec<(&str, f64)>> = BTreeMap::new();
    for cp in checkpoints {
        for (metric, &value) in &cp.metrics {
            if value.is_finite() {
                by_series
                    .entry((metric.as_str(), &cp.fingerprint))
                    .or_default()
                    .push((cp.commit.as_str(), value));
            }
        }
    }
    let mut metrics = Vec::with_capacity(by_series.len());
    for ((metric, fingerprint), series) in by_series {
        let change_points = if series.len() >= MIN_CHECKPOINTS {
            let commits: Vec<&str> = series.iter().map(|(commit, _)| *commit).collect();
            let values: Vec<f64> = series.iter().map(|(_, value)| *value).collect();
            edivisive_detect(&values, &commits, alpha, permutations)
        } else {
            Vec::new()
        };
        metrics.push(MetricScan {
            metric: metric.to_owned(),
            fingerprint: fingerprint.clone(),
            checkpoints: series.len(),
            change_points,
        });
    }
    let active = metrics.iter().any(|m| m.checkpoints >= MIN_CHECKPOINTS);
    ScanReport {
        total_checkpoints: checkpoints.len(),
        min_checkpoints: MIN_CHECKPOINTS,
        alpha,
        permutations,
        active,
        metrics,
    }
}

/// Renders `report` as concise human-readable lines for `just perf drift-scan`.
pub(crate) fn render_report(report: &ScanReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if !report.active {
        let _ = writeln!(
            out,
            "perf drift-scan: {} checkpoint(s) recorded across {} series (need at least {} per metric+host series to run E-Divisive).",
            report.total_checkpoints,
            report.metrics.len(),
            report.min_checkpoints
        );
        return out;
    }
    let active_series = report
        .metrics
        .iter()
        .filter(|m| m.checkpoints >= report.min_checkpoints)
        .count();
    let total_found: usize = report.metrics.iter().map(|m| m.change_points.len()).sum();
    let _ = writeln!(
        out,
        "perf drift-scan: scanned {} active series ({} total checkpoints, alpha={}, permutations={}): {} step change(s) detected.",
        active_series, report.total_checkpoints, report.alpha, report.permutations, total_found
    );
    for metric in &report.metrics {
        for cp in &metric.change_points {
            let _ = writeln!(
                out,
                "  step change: {} [{}] at commit {} (index {}): {:.2} -> {:.2} ({:+.2}%, p={:.4})",
                metric.metric,
                metric.fingerprint.cpu_model,
                cp.commit,
                cp.index,
                cp.before_median,
                cp.after_median,
                cp.percent_change,
                cp.p_value,
            );
        }
    }
    out
}

/// Pure Matteson & James (2014) Section 2.2 hierarchical E-Divisive
/// change-point detector on a 1D series `values` paired with `commits`.
///
/// At each hierarchical iteration, finds the single candidate split maximizing
/// `Q_hat` across all current segments `[boundaries[k]..boundaries[k+1]]`, then
/// evaluates significance by permuting observations **within each existing
/// segment** and taking the global maximum statistic across segments (preserving
/// FWER across multiple splits).
pub(crate) fn edivisive_detect(
    values: &[f64],
    commits: &[&str],
    alpha: f64,
    permutations: usize,
) -> Vec<ChangePoint> {
    assert_eq!(values.len(), commits.len());
    if values.len() < 2 * MIN_SEGMENT_LEN || permutations == 0 {
        return Vec::new();
    }
    let mut rng = SplitMix64::new(PERMUTATION_SEED);
    let mut boundaries = vec![0, values.len()];
    let mut accepted: Vec<(usize, f64, f64)> = Vec::new();
    let mut scratch = values.to_vec();

    while let Some((best_global_index, obs_stat)) = global_best_split(values, &boundaries) {
        if obs_stat <= 1e-12 {
            break;
        }
        let mut greater_or_equal = 0_usize;
        for _ in 0..permutations {
            scratch.copy_from_slice(values);
            for window in boundaries.windows(2) {
                rng.shuffle(&mut scratch[window[0]..window[1]]);
            }
            if let Some((_, perm_stat)) = global_best_split(&scratch, &boundaries)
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
            }
        })
        .collect()
}

/// Finds the single global split `(global_index, max_stat)` maximizing `Q_hat`
/// across all segments defined by `boundaries`.
fn global_best_split(values: &[f64], boundaries: &[usize]) -> Option<(usize, f64)> {
    let mut best: Option<(usize, f64)> = None;
    for window in boundaries.windows(2) {
        let (start, end) = (window[0], window[1]);
        if let Some((local_tau, stat)) = best_split(&values[start..end])
            && best.is_none_or(|(_, current)| stat > current)
        {
            best = Some((start + local_tau, stat));
        }
    }
    best
}

/// Finds the split index `tau` maximizing the Matteson-James energy-distance
/// statistic `Q_hat(tau)` over `MIN_SEGMENT_LEN..=n - MIN_SEGMENT_LEN`.
fn best_split(segment: &[f64]) -> Option<(usize, f64)> {
    let n = segment.len();
    if n < 2 * MIN_SEGMENT_LEN {
        return None;
    }
    let total_sum = pairwise_abs_sum(segment);
    let mut best_tau = MIN_SEGMENT_LEN;
    let mut best_stat = -1.0_f64;
    for tau in MIN_SEGMENT_LEN..=(n - MIN_SEGMENT_LEN) {
        let stat = energy_statistic(segment, tau, total_sum);
        if stat > best_stat {
            best_stat = stat;
            best_tau = tau;
        }
    }
    (best_stat >= 0.0).then_some((best_tau, best_stat))
}

fn energy_statistic(segment: &[f64], tau: usize, total_sum: f64) -> f64 {
    let left = &segment[..tau];
    let right = &segment[tau..];
    #[expect(
        clippy::cast_precision_loss,
        reason = "segment lengths are far below 2^52"
    )]
    let (left_len, right_len) = (left.len() as f64, right.len() as f64);
    let left_sum = pairwise_abs_sum(left);
    let right_sum = pairwise_abs_sum(right);
    let cross_sum = (total_sum - left_sum - right_sum).max(0.0);
    let cross_mean = cross_sum / (left_len * right_len);
    let left_mean = (2.0 * left_sum) / (left_len * (left_len - 1.0));
    let right_mean = (2.0 * right_sum) / (right_len * (right_len - 1.0));
    let energy = (2.0 * cross_mean - left_mean - right_mean).max(0.0);
    (left_len * right_len / (left_len + right_len)) * energy
}

/// Exact `sum_{i < j} |v[i] - v[j]|` in O(k log k) via sorted weights.
fn pairwise_abs_sum(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let mut sum = 0.0;
    for (i, &v) in sorted.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "series lengths are far below 2^52"
        )]
        let weight = (2 * i) as f64 - (n.saturating_sub(1)) as f64;
        sum += weight * v;
    }
    sum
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

    fn sample_fingerprint() -> HostFingerprint {
        HostFingerprint {
            cpu_model: "AMD EPYC 7763".to_owned(),
            kernel: "Linux 6.8.0".to_owned(),
            rustc_version: "rustc 1.99.0".to_owned(),
            ci_image_digest: "goodfetch-ci:0123456789abcdef".to_owned(),
            ..HostFingerprint::default()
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

    /// D1 (history-only): `default_path` resolves to
    /// `<git-common-dir>/goodfetch-perf/perf-checkpoints.jsonl` and returns the
    /// same canonical path from both the main repo and a linked worktree.
    #[test]
    fn default_path_resolves_to_git_common_dir_goodfetch_perf_across_worktrees() {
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

        let from_main = default_path(&repo);
        let from_wt = default_path(&wt);
        assert_eq!(from_main, from_wt);
        assert!(
            from_main.ends_with(Path::new(DEFAULT_SERIES_SUBDIR).join(DEFAULT_SERIES_FILE)),
            "unexpected checkpoint series path: {}",
            from_main.display()
        );
        assert!(
            !from_main.starts_with(&wt),
            "checkpoint series must live under git-common-dir, not inside worktree: {}",
            from_main.display()
        );
    }
}
