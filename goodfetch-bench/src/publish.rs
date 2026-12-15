//! Benchmark result and comparison report publication (ADRs 0025, 0032, 0094,
//! 0097; tickets #2452 and #179).
//!
//! Copies one validated `goodfetch-bench` run folder into `bench/results/`
//! (versioned `bench/results/<version>/` or inter-version
//! `bench/results/<date>-<commit>/`), enforces version, commit-diff,
//! completeness, named-machine, same-work, lockfile-pin, and 14-day maintainer
//! review hold-back rules, stages redacted raw data / traces / Callgrind
//! release assets linked by SHA-256 digest, and regenerates the docs site's
//! root Benchmarks page (`docs/root/benchmarks.md`).
//!
//! Size: one concern — fail-closed benchmark/comparison publication pipeline
//! (validation, commit-diff and lockfile checks, 14-day review hold-back,
//! trace redaction, digest-linked release asset staging, and Benchmarks docs
//! page generation).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench publish is a synchronous CLI command reading run folders, running git, and writing published artifacts (STYLE.md)"
)]

mod four_level;
mod nutrition;
mod pareto;
mod price_table;

pub use four_level::{
    AxisSymmetry, BenchmarkMappingLevel, FOUR_LEVEL_SCHEMA_VERSION, FourLevelBenchmarkView,
    Level2CapabilityView, Level3EndToEndView, Level3JobAxisSummary, classify_cell_level,
};
pub use nutrition::{
    ACM_REPRODUCIBILITY_BUNDLE_SCHEMA_VERSION, AcmBuildInfo, AcmCalibrationProof, AcmExactCommands,
    AcmRawTrialData, AcmReproducibilityBundle, AcmReproducibilitySummary, AcmReviewWindowRecord,
    BenchmarkNutritionLabel, CRAWL4AI_REPOSITORY_URL, Crawl4AiAttribution,
    NUTRITION_LABEL_SCHEMA_VERSION, NutritionHeldArm, NutritionLabelArmSummary,
    NutritionW8CellSummary, build_crawl4ai_attribution, is_crawl4ai_arm,
};
pub use pareto::{
    InfeasibleArmNote, Level4ParetoScope, Pareto2dPoint, Pareto2dProjection, Pareto6dArmEntry,
    Pareto6dObjectives, Pareto6dReferenceBox, ParetoScoringPolicy, compute_exact_hypervolume_6d,
    pareto_6d_dominates, validate_pareto_scoring_policy,
};
pub use price_table::{
    ComputePriceTable, ComputeUnitPrices, DEFAULT_PRICE_TABLE_REL_PATH, PRICE_TABLE_SCHEMA_VERSION,
    load_builtin_price_table, load_price_table_from_path,
};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::calibration::{
    CalibrationConfig, CalibrationConfigError, MarginConvention, load_builtin_calibrated,
    load_calibrated_from_path,
};
use crate::compare::CompetitiveReport;
use crate::competitor::{
    COMPETITOR_LICENSES_FILE, COMPETITOR_MANIFEST_FILE, CompileAxis, GuaranteeAxis, LifecycleKind,
    competitor_dir_candidates,
};
use crate::identity::HostIdentity;
use crate::stats::{
    ClaimsManifest, MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, PrimaryMetric, StandingComparison,
    StandingVerdict, WilsonInterval, audit_spider_http_claims_primary, compare_campaign_claims,
    wilson_ci95,
};
use crate::trial_schema::{
    Layer3TrialRecord, RedoInvalidationReason, parse_ndjson, serialize_ndjson,
};
use crate::types::{ExcludedRecoveryTool, Metric, ProvenanceAudit};
use crate::views::{
    CellThreePlusOneViews, ComputeRateCard, FeasibilityStatus, audit_trials_provenance, build_views,
};

/// Schema version for `bench/results/<id>/summary.json`.
pub const PUBLISHED_SUMMARY_SCHEMA_VERSION: &str = "goodfetch-bench.published.summary.v1";
/// Schema version for `bench/results/<id>/verdicts.json`.
pub const PUBLISHED_VERDICTS_SCHEMA_VERSION: &str = "goodfetch-bench.published.verdicts.v1";
/// Schema version for `bench/results/<id>/configurations.json`.
pub const PUBLISHED_CONFIGS_SCHEMA_VERSION: &str = "goodfetch-bench.published.configurations.v1";
/// Schema version for `bench/results/<id>/release-assets.json`.
pub const RELEASE_ASSETS_SCHEMA_VERSION: &str = "goodfetch-bench.release-assets.v1";
/// Schema version for `bench/results/<id>/compare/report.json`.
pub const PUBLISHED_COMPARE_SCHEMA_VERSION: &str = "goodfetch-bench.published.compare.v1";
/// Default committed review-window registry path relative to repository root.
pub const REVIEW_WINDOWS_REL_PATH: &str = "bench/review-windows.toml";
/// Default docs Benchmarks page path relative to repository root (ADR 0097).
pub const BENCHMARKS_DOC_REL_PATH: &str = "docs/root/benchmarks.md";
/// Mandatory competitor maintainer review window in calendar days (ADR 0025).
pub const REVIEW_WINDOW_DAYS: i64 = 14;
/// Base URL for GitHub release assets linked by digest (ADR 0032).
pub const DEFAULT_RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/goodfetch/goodfetch/releases/download";
/// Base URL for commit links in harness-correction annotations.
pub const DEFAULT_COMMIT_BASE_URL: &str = "https://github.com/goodfetch/goodfetch/commit";
/// Canonical repository URL for correction submissions.
pub const CORRECTION_ISSUES_URL: &str = "https://github.com/goodfetch/goodfetch/issues/new";

/// Errors returned when a benchmark/comparison run fails publication checks.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PublishError {
    /// Neither `--version` nor `--commit` was provided.
    #[error("publication requires either `--version <x.y.0>` or `--commit <sha>`")]
    MissingTarget,

    /// Both `--version` and `--commit` were provided.
    #[error("specify either `--version` or `--commit`, not both")]
    ConflictingTargets,

    /// Version string is not an eligible minor/major release (refuses patch and nightly).
    #[error("ineligible release version `{version}`: {reason}")]
    InvalidVersion {
        /// Supplied version string.
        version: String,
        /// Why the version was refused.
        reason: String,
    },

    /// Commit SHA is malformed, mismatched, or not on public `main`.
    #[error("invalid publication commit `{commit}`: {reason}")]
    InvalidCommit {
        /// Supplied or recorded commit string.
        commit: String,
        /// Why the commit was refused.
        reason: String,
    },

    /// Run commit differs from the version's commit in non-harness files.
    #[error(
        "run commit `{run_commit}` differs from version commit `{version_commit}` outside harness files: {}",
        disallowed_files.join(", ")
    )]
    DisallowedCommitDiff {
        /// Commit of the released version.
        version_commit: String,
        /// Commit recorded on the benchmark run.
        run_commit: String,
        /// Files changed outside allowed harness directories.
        disallowed_files: Vec<String>,
    },

    /// A required file in the run folder is missing.
    #[error("missing required run artifact `{}`: {reason}", path.display())]
    MissingRunArtifact {
        /// Expected artifact path.
        path: PathBuf,
        /// Explanation (for example missing `report.json` when same-work failed).
        reason: String,
    },

    /// Run JSON/NDJSON/TOML could not be parsed.
    #[error("invalid run data: {reason}")]
    InvalidRunData {
        /// Parse or schema failure detail.
        reason: String,
    },

    /// Required predeclared claims manifest is missing (never infer the plan from returned tools).
    #[error("missing predeclared claims manifest: {reason}")]
    MissingClaimsManifest {
        /// Where the manifest was looked for.
        reason: String,
    },

    /// Predeclared claims manifest or raw trial pairing/coverage failed validation.
    #[error("invalid claims or paired trial evidence: {reason}")]
    InvalidClaimsEvidence {
        /// Specific manifest or pairing rejection detail.
        reason: String,
    },

    /// Required build, cache, sandbox, guarantee, recovery, or version-track provenance failed (`#4790`).
    #[error("missing or invalid provenance: {reason}")]
    InvalidProvenance {
        /// Specific provenance rejection detail.
        reason: String,
    },

    /// Run is marked non-publishable (for example `dev-isolated` or invalidated host).
    #[error("run is not publishable: {reason}")]
    NotPublishable {
        /// Why the run cannot be published.
        reason: String,
    },

    /// Calibration configuration is invalid, unreadable, or uncalibrated (`calibrated = false`).
    #[error(transparent)]
    Calibration(#[from] CalibrationConfigError),

    /// Machine identity in `HostIdentity` is incomplete or unnamed.
    #[error("run machine is not fully named; missing or unknown fields: {}", missing_fields.join(", "))]
    UnnamedMachine {
        /// Missing or placeholder machine identity fields.
        missing_fields: Vec<String>,
    },

    /// Matrix cell has fewer than the required paired blocks/trials.
    #[error(
        "incomplete run: cell `{cell}` has {found_blocks} block(s), requiring at least {required_blocks}"
    )]
    InsufficientTrials {
        /// Cell description.
        cell: String,
        /// Blocks found in the run.
        found_blocks: usize,
        /// Minimum required blocks.
        required_blocks: usize,
    },

    /// Same-work or independent oracle check failed or was invalidated.
    #[error("same-work or oracle validation failed: {reason}")]
    FailedSameWork {
        /// Failure detail.
        reason: String,
    },

    /// Competitor version in the run differs from the committed manifest/lockfile at the run's commit.
    #[error(
        "competitor `{competitor}` version mismatch: run recorded `{run_version}`, committed `{lockfile}` pins `{locked_version}`"
    )]
    LockfileVersionMismatch {
        /// Competitor arm name.
        competitor: String,
        /// Version recorded in the run.
        run_version: String,
        /// Version pinned in the committed manifest/lockfile.
        locked_version: String,
        /// Lockfile or manifest path checked.
        lockfile: String,
    },

    /// Invalid ISO-8601 calendar date (`YYYY-MM-DD`).
    #[error("invalid ISO date `{input}` (expected YYYY-MM-DD)")]
    InvalidDate {
        /// Raw date string.
        input: String,
    },

    /// Git command or repository inspection failed.
    #[error("git inspection failed: {detail}")]
    GitError {
        /// Diagnostic detail.
        detail: String,
    },

    /// Repository working tree has uncommitted or untracked changes.
    #[error(
        "refusing to publish on a dirty git working tree; commit or stash changes first: {}",
        dirty_files.join(", ")
    )]
    DirtyWorkingTree {
        /// Workspace-relative paths reported dirty by `git status --porcelain`.
        dirty_files: Vec<String>,
    },

    /// Linear weighted composite scoring is forbidden for Level 4 multi-objective Pareto reporting.
    #[error(
        "linear weighted composite scoring is rejected under ADR 0025 (#4674); use Level 4 6D Pareto frontier with >= 95% validity floor and Hypervolume"
    )]
    LinearWeightedScoringRejected,

    /// Published benchmark prose or W8 evidence violated ADR 0150 wording rules (#4675).
    #[error(
        "ADR 0150 wording violation [{family}] `{matched}` in `{location}`; published results must record strictly factual outcomes"
    )]
    Adr0150WordingViolation {
        /// ADR 0150 rule family (`forbidden_term`, `block_avoidance`, `defense_defeat`, `vendor_target`).
        family: String,
        /// Matched forbidden phrase.
        matched: String,
        /// Artifact or field location where the violation appeared.
        location: String,
    },

    /// Filesystem I/O failure.
    #[error("I/O error at `{}`: {source}", path.display())]
    Io {
        /// Affected path.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
}

/// Validated release version eligible for publication (`x.y.0`, including `0.y.0` previews).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PublishVersion(String);

impl PublishVersion {
    /// Parses and validates a publishable minor or major version (`x.y.0`).
    ///
    /// Accepts `0.y.0` previews (for example `0.2.0`) and `x.y.0` major/minor
    /// releases (for example `1.0.0`). Refuses patch versions (`z != 0`),
    /// nightlies, pre-release suffixes, and malformed strings.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidVersion`] if the string is not an eligible `x.y.0` version.
    pub fn parse(raw: &str) -> Result<Self, PublishError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: "version must not be empty".to_owned(),
            });
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("nightly") {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: "nightly builds are not eligible for published benchmark results"
                    .to_owned(),
            });
        }
        if trimmed.contains('-') || trimmed.contains('+') {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: "prerelease and build-metadata versions are refused; publish minor/major `x.y.0` releases only".to_owned(),
            });
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() != 3 {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: "expected `major.minor.0` (three numeric components)".to_owned(),
            });
        }
        let major: u64 = parts[0].parse().map_err(|_| PublishError::InvalidVersion {
            version: raw.to_owned(),
            reason: "major component must be a non-negative integer".to_owned(),
        })?;
        let minor: u64 = parts[1].parse().map_err(|_| PublishError::InvalidVersion {
            version: raw.to_owned(),
            reason: "minor component must be a non-negative integer".to_owned(),
        })?;
        let patch: u64 = parts[2].parse().map_err(|_| PublishError::InvalidVersion {
            version: raw.to_owned(),
            reason: "patch component must be a non-negative integer".to_owned(),
        })?;
        if patch != 0 {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: format!(
                    "patch version `{major}.{minor}.{patch}` is refused; only minor/major (`x.y.0`) releases publish results"
                ),
            });
        }
        if major == 0 && minor == 0 {
            return Err(PublishError::InvalidVersion {
                version: raw.to_owned(),
                reason: "`0.0.0` is the unreleased development placeholder".to_owned(),
            });
        }
        Ok(Self(format!("{major}.{minor}.0")))
    }

    /// Returns the canonical `x.y.0` version string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PublishVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated Git commit SHA (`7..=40` ASCII hex characters).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommitSha(String);

impl CommitSha {
    /// Parses and validates a Git commit SHA (`7..=40` hex chars).
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidCommit`] if not a valid hex SHA.
    pub fn parse(raw: &str) -> Result<Self, PublishError> {
        let trimmed = raw.trim();
        if !(7..=40).contains(&trimmed.len()) || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PublishError::InvalidCommit {
                commit: raw.to_owned(),
                reason: "expected 7 to 40 hexadecimal characters".to_owned(),
            });
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    /// Returns the normalized lowercase SHA string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the short 12-character prefix (or full length if shorter).
    #[must_use]
    pub fn short(&self) -> &str {
        let len = self.0.len().min(12);
        &self.0[..len]
    }

    /// Returns `true` if `other` matches this commit (exact or prefix match).
    #[must_use]
    pub fn matches(&self, other: &str) -> bool {
        let other_norm = other.trim().to_ascii_lowercase();
        !other_norm.is_empty()
            && (self.0 == other_norm
                || self.0.starts_with(&other_norm)
                || other_norm.starts_with(&self.0))
    }
}

impl fmt::Display for CommitSha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Publication target: either a minor/major release version or an inter-version commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishTarget {
    /// Minor or major version (`x.y.0`, including `0.y.0` previews).
    Version(PublishVersion),
    /// Owner-requested inter-version run on a commit of public `main`.
    Commit(CommitSha),
}

impl PublishTarget {
    /// Constructs a [`PublishTarget`] from CLI `--version` and `--commit` options.
    ///
    /// # Errors
    ///
    /// Fails closed when neither or both are supplied, or when validation fails.
    pub fn from_options(version: Option<&str>, commit: Option<&str>) -> Result<Self, PublishError> {
        match (version, commit) {
            (None, None) => Err(PublishError::MissingTarget),
            (Some(_), Some(_)) => Err(PublishError::ConflictingTargets),
            (Some(v), None) => Ok(Self::Version(PublishVersion::parse(v)?)),
            (None, Some(c)) => Ok(Self::Commit(CommitSha::parse(c)?)),
        }
    }
}

/// Calendar date (`YYYY-MM-DD`) supporting exact leap-year arithmetic for the
/// 14-day maintainer review window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IsoDate {
    year: i32,
    month: u8,
    day: u8,
}

impl IsoDate {
    /// Parses a strict `YYYY-MM-DD` calendar date.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidDate`] if format or calendar range is invalid.
    pub fn parse(raw: &str) -> Result<Self, PublishError> {
        let trimmed = raw.trim();
        let parts: Vec<&str> = trimmed.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(PublishError::InvalidDate {
                input: raw.to_owned(),
            });
        }
        let year: i32 = parts[0].parse().map_err(|_| PublishError::InvalidDate {
            input: raw.to_owned(),
        })?;
        let month: u8 = parts[1].parse().map_err(|_| PublishError::InvalidDate {
            input: raw.to_owned(),
        })?;
        let day: u8 = parts[2].parse().map_err(|_| PublishError::InvalidDate {
            input: raw.to_owned(),
        })?;
        if !(1..=12).contains(&month) {
            return Err(PublishError::InvalidDate {
                input: raw.to_owned(),
            });
        }
        let max_day = days_in_month(year, month);
        if day == 0 || day > max_day {
            return Err(PublishError::InvalidDate {
                input: raw.to_owned(),
            });
        }
        Ok(Self { year, month, day })
    }

    /// Returns today's UTC calendar date.
    #[must_use]
    pub fn today_utc() -> Self {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let days = i64::try_from(secs / 86_400).unwrap_or(0);
        Self::from_epoch_days(days)
    }

    /// Converts a civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
    #[must_use]
    pub fn to_epoch_days(self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let d = i64::from(self.day);
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Converts days since 1970-01-01 back to a civil date (Howard Hinnant's algorithm).
    #[must_use]
    pub fn from_epoch_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(m <= 2);
        Self {
            year: i32::try_from(year).unwrap_or(1970),
            month: u8::try_from(m).unwrap_or(1),
            day: u8::try_from(d).unwrap_or(1),
        }
    }

    /// Returns a new [`IsoDate`] shifted by `delta_days`.
    #[must_use]
    pub fn add_days(self, delta_days: i64) -> Self {
        Self::from_epoch_days(self.to_epoch_days() + delta_days)
    }
}

const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

const fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

impl fmt::Display for IsoDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl Serialize for IsoDate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for IsoDate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Injectable Git inspection seam so publication rules are tested hermetically
/// without network calls or global repository assumptions.
pub trait GitInspector {
    /// Resolves the commit SHA for a released version (for example tag `v<version>`).
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if the version commit cannot be resolved.
    fn version_commit(
        &self,
        repo_root: &Path,
        version: &PublishVersion,
    ) -> Result<String, PublishError>;

    /// Lists workspace-relative paths changed between `from_commit` and `to_commit`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if diff inspection fails.
    fn diff_files(
        &self,
        repo_root: &Path,
        from_commit: &str,
        to_commit: &str,
    ) -> Result<Vec<String>, PublishError>;

    /// Returns `true` when `commit` is reachable on `main`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if branch ancestry cannot be inspected.
    fn is_on_main(&self, repo_root: &Path, commit: &str) -> Result<bool, PublishError>;

    /// Reads a UTF-8 file at `commit:rel_path`, returning `Ok(None)` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn file_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_path: &str,
    ) -> Result<Option<String>, PublishError>;

    /// Lists workspace-relative file paths under `rel_dir` at `commit`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn list_dir_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_dir: &str,
    ) -> Result<Vec<String>, PublishError>;

    /// Lists workspace-relative paths with uncommitted or untracked changes.
    ///
    /// An empty vector indicates a clean working tree.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn dirty_files(&self, repo_root: &Path) -> Result<Vec<String>, PublishError>;
}

/// Production [`GitInspector`] backed by local `git` commands (zero network calls).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemGitInspector;

impl SystemGitInspector {
    fn run_git(repo_root: &Path, args: &[&str]) -> Result<std::process::Output, PublishError> {
        ProcessCommand::new("git")
            .current_dir(repo_root)
            .args(args)
            .output()
            .map_err(|err| PublishError::GitError {
                detail: format!("failed to invoke git {args:?}: {err}"),
            })
    }
}

impl GitInspector for SystemGitInspector {
    fn version_commit(
        &self,
        repo_root: &Path,
        version: &PublishVersion,
    ) -> Result<String, PublishError> {
        let tag = format!("v{version}^{{commit}}");
        let out = Self::run_git(repo_root, &["rev-parse", "--verify", &tag])?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
        }
        Err(PublishError::GitError {
            detail: format!(
                "could not resolve tag `v{version}`: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        })
    }

    fn diff_files(
        &self,
        repo_root: &Path,
        from_commit: &str,
        to_commit: &str,
    ) -> Result<Vec<String>, PublishError> {
        let range = format!("{from_commit}..{to_commit}");
        let out = Self::run_git(repo_root, &["diff", "--name-only", &range])?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git diff `{range}` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn is_on_main(&self, repo_root: &Path, commit: &str) -> Result<bool, PublishError> {
        let mut saw_ref = false;
        for branch in ["origin/main", "main"] {
            let verify = Self::run_git(repo_root, &["rev-parse", "--verify", "--quiet", branch])?;
            if !verify.status.success() {
                continue;
            }
            saw_ref = true;
            let out = Self::run_git(repo_root, &["merge-base", "--is-ancestor", commit, branch])?;
            if out.status.success() {
                return Ok(true);
            }
            if out.status.code() != Some(1) {
                return Err(PublishError::GitError {
                    detail: format!(
                        "git merge-base --is-ancestor `{commit}` `{branch}` failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                });
            }
        }
        if !saw_ref {
            return Err(PublishError::GitError {
                detail: "neither `origin/main` nor `main` ref exists in repository".to_owned(),
            });
        }
        Ok(false)
    }

    fn file_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_path: &str,
    ) -> Result<Option<String>, PublishError> {
        let spec = format!("{commit}:{rel_path}");
        let out = Self::run_git(repo_root, &["show", &spec])?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        let commit_ref = format!("{commit}^{{commit}}");
        let check_commit = Self::run_git(repo_root, &["cat-file", "-e", &commit_ref])?;
        if check_commit.status.success() {
            return Ok(None);
        }
        Err(PublishError::GitError {
            detail: format!(
                "git show `{spec}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        })
    }

    fn list_dir_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_dir: &str,
    ) -> Result<Vec<String>, PublishError> {
        let out = Self::run_git(
            repo_root,
            &["ls-tree", "-r", "--name-only", commit, "--", rel_dir],
        )?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git ls-tree `{commit}` `{rel_dir}` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        files.sort();
        Ok(files)
    }

    fn dirty_files(&self, repo_root: &Path) -> Result<Vec<String>, PublishError> {
        let out = Self::run_git(repo_root, &["status", "--porcelain"])?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git status --porcelain failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let path = if line.len() > 3 && line.is_char_boundary(3) {
                    line[3..].trim()
                } else {
                    line.trim()
                };
                path.to_owned()
            })
            .collect())
    }
}

/// Returns `true` if `path` belongs to the benchmark/comparison harness alone.
#[must_use]
pub fn is_harness_only_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized.starts_with("goodfetch-bench/")
        || normalized.starts_with("xtask/compare-")
        || normalized.starts_with("xtask/src/compare/")
}

/// Returns `true` if `arm` is a first-party Goodfetch Product (`foxhound`, `collie`,
/// or a first-party variant such as `collie-guard-off`).
#[must_use]
pub fn is_first_party_arm(arm: &str) -> bool {
    crate::types::is_first_party_arm_name(arm)
}

/// Canonical Product display name per ADR 0094 and ADR 0097.
#[must_use]
pub fn product_display_name(product_or_arm: &str) -> Option<&'static str> {
    match product_or_arm.trim().to_ascii_lowercase().as_str() {
        "collie"
        | "collie-guard-off"
        | "collie-stealth-engine"
        | "collie-stealth-basic"
        | "collie-stealth-js"
        | "collie-identified"
        | "goodfetch-collie"
        | "goodfetch-collie-guard-off" => Some("Goodfetch Collie"),
        "foxhound"
        | "foxhound-stealth-engine"
        | "foxhound-stealth-basic"
        | "foxhound-stealth-js"
        | "foxhound-identified"
        | "goodfetch-foxhound" => Some("Goodfetch Foxhound"),
        _ => None,
    }
}

/// Maintainer review hold-back status for one competitor configuration (ADR 0025).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HoldStatus {
    /// Eligible for publication (window elapsed or maintainer-corrected).
    Published,
    /// Announced less than 14 days ago; row is named and held until `until`.
    HeldUntil {
        /// Date (`YYYY-MM-DD`) when the 14-day review window closes.
        until: IsoDate,
    },
    /// No announcement entry exists for this competitor configuration digest.
    HeldNotAnnounced,
}

impl HoldStatus {
    /// Returns `true` if the competitor's figures must be withheld.
    #[must_use]
    pub const fn is_held(self) -> bool {
        !matches!(self, Self::Published)
    }

    /// Exact human-readable status text required by #2452 and #179.
    #[must_use]
    pub fn display_label(self) -> String {
        match self {
            Self::Published => "published".to_owned(),
            Self::HeldUntil { until } => format!("held until {until}: maintainers' review"),
            Self::HeldNotAnnounced => "held: not announced".to_owned(),
        }
    }
}

/// One competitor configuration announcement entry in `bench/review-windows.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewWindowEntry {
    /// Competitor identifier (for example `spider`, `crawlee-js`, `scrapy`).
    pub name: String,
    /// SHA-256 digest of the canonicalized crawl program and settings (excluding version bumps).
    pub config_digest: String,
    /// Date (`YYYY-MM-DD`) the owner announced this configuration on the competitor's repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced_date: Option<IsoDate>,
    /// Link to the public announcement issue/discussion on the competitor's repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announcement_url: Option<String>,
    /// True when this configuration was updated at its maintainer's request (not held again).
    #[serde(default)]
    pub maintainer_corrected: bool,
    /// Optional start date of an active 14-day review window inherited by a documented
    /// correction (`#4791`, ADR 0025): a correction inherits the remaining wait rather
    /// than either skipping the active wait or restarting a new 14-day clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_window_start: Option<IsoDate>,
}

/// Committed competitor review-window registry (`bench/review-windows.toml`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewWindowsRegistry {
    /// Date (`YYYY-MM-DD`) the repository became public; the first 14-day window
    /// opens no earlier than this date (ADR 0025; #179).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_public_date: Option<IsoDate>,
    /// Registered competitor configuration announcements.
    #[serde(default, rename = "competitor")]
    pub competitors: Vec<ReviewWindowEntry>,
}

impl ReviewWindowsRegistry {
    /// Loads `bench/review-windows.toml` from `repo_root` (returning an empty
    /// registry if the file does not exist yet).
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::InvalidRunData`] if the TOML is malformed.
    pub fn load(repo_root: &Path) -> Result<Self, PublishError> {
        let path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path).map_err(|source| PublishError::Io {
            path: path.clone(),
            source,
        })?;
        toml::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", path.display()),
        })
    }

    /// Evaluates the 14-day maintainer review hold-back status for `competitor`
    /// with `config_digest` on `publish_date`.
    #[must_use]
    pub fn evaluate(
        &self,
        competitor: &str,
        config_digest: &str,
        publish_date: IsoDate,
    ) -> HoldStatus {
        if is_first_party_arm(competitor) {
            return HoldStatus::Published;
        }
        let candidates = competitor_dir_candidates(competitor);
        let Some(entry) = self
            .competitors
            .iter()
            .find(|e| e.name == competitor && e.config_digest == config_digest)
            .or_else(|| {
                self.competitors.iter().find(|e| {
                    e.config_digest == config_digest
                        && candidates.iter().any(|slug| slug == &e.name)
                })
            })
        else {
            return HoldStatus::HeldNotAnnounced;
        };
        if entry.maintainer_corrected {
            let mut wait_until: Option<IsoDate> = None;
            if let Some(public_date) = self.repository_public_date {
                let initial_end = public_date.add_days(REVIEW_WINDOW_DAYS);
                wait_until = Some(wait_until.map_or(initial_end, |cur| cur.max(initial_end)));
            }
            if let Some(inherited_start) = entry.inherited_window_start {
                let inherited_end = inherited_start.add_days(REVIEW_WINDOW_DAYS);
                wait_until = Some(wait_until.map_or(inherited_end, |cur| cur.max(inherited_end)));
            }
            return match wait_until {
                Some(until) if publish_date < until => HoldStatus::HeldUntil { until },
                _ => HoldStatus::Published,
            };
        }
        let Some(announced_date) = entry.announced_date else {
            return HoldStatus::HeldNotAnnounced;
        };
        let window_start = match self.repository_public_date {
            Some(public_date) if public_date > announced_date => public_date,
            _ => announced_date,
        };
        let release_date = window_start.add_days(REVIEW_WINDOW_DAYS);
        if publish_date < release_date {
            HoldStatus::HeldUntil {
                until: release_date,
            }
        } else {
            HoldStatus::Published
        }
    }
}

/// Computes a lowercase `sha256:<64-hex>` digest of arbitrary bytes.
#[must_use]
pub fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity("sha256:".len() + 64);
    hex.push_str("sha256:");
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Computes the canonical configuration digest (`sha256:<hex>`) for a competitor
/// from its `competitor.toml` text and sorted crawl program files.
///
/// Strips `version`, `lockfile`, and `profiles.*.notes` from `competitor.toml`
/// and strips pinned version numbers from `Cargo.toml`, `package.json`, and
/// `pyproject.toml` (preserving dependency names, features/extras, and crawl
/// program sources) so a version bump alone never changes the digest (`#2452`, `#179`).
///
/// # Errors
///
/// Returns [`PublishError::InvalidRunData`] if `manifest_toml` is not valid TOML.
pub fn compute_config_digest_from_parts(
    manifest_toml: &str,
    program_files: &BTreeMap<String, Vec<u8>>,
) -> Result<String, PublishError> {
    let mut value: toml::Value =
        toml::from_str(manifest_toml).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing competitor manifest for config digest: {err}"),
        })?;
    if let Some(table) = value.as_table_mut() {
        table.remove("version");
        table.remove("lockfile");
        if let Some(profiles) = table
            .get_mut("profiles")
            .and_then(toml::Value::as_table_mut)
        {
            for (_, profile) in profiles.iter_mut() {
                if let Some(profile_tbl) = profile.as_table_mut() {
                    profile_tbl.remove("notes");
                }
            }
        }
    }
    let canonical_manifest =
        toml::to_string(&value).map_err(|err| PublishError::InvalidRunData {
            reason: format!("serializing canonical competitor manifest: {err}"),
        })?;

    let mut payload = Vec::new();
    payload.extend_from_slice(b"competitor.toml\0");
    payload.extend_from_slice(canonical_manifest.as_bytes());
    payload.push(0);
    for (rel_path, contents) in program_files {
        if is_ignored_digest_path(rel_path) {
            continue;
        }
        let normalized = canonicalize_program_file(rel_path, contents);
        payload.extend_from_slice(rel_path.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&normalized);
        payload.push(0);
    }
    Ok(sha256_prefixed(&payload))
}

fn is_ignored_digest_path(rel_path: &str) -> bool {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(rel_path);
    matches!(
        file_name,
        "competitor.toml"
            | "Cargo.lock"
            | "pnpm-lock.yaml"
            | "package-lock.json"
            | "uv.lock"
            | "go.sum"
    )
}

fn canonicalize_program_file(rel_path: &str, contents: &[u8]) -> Vec<u8> {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(rel_path);
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    match file_name {
        "Cargo.toml" => {
            canonicalize_cargo_toml(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        "package.json" => {
            canonicalize_package_json(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        "pyproject.toml" => {
            canonicalize_pyproject_toml(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        _ => contents.to_vec(),
    }
}

fn canonicalize_cargo_toml(text: &str) -> Option<String> {
    let mut val: toml::Value = toml::from_str(text).ok()?;
    let root = val.as_table_mut()?;
    if let Some(pkg) = root.get_mut("package").and_then(toml::Value::as_table_mut) {
        pkg.remove("version");
    }
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(deps) = root.get_mut(section).and_then(toml::Value::as_table_mut) {
            for (_, dep) in deps.iter_mut() {
                match dep {
                    toml::Value::String(ver) => "*".clone_into(ver),
                    toml::Value::Table(tbl) => {
                        tbl.remove("version");
                    }
                    _ => {}
                }
            }
        }
    }
    toml::to_string(&val).ok()
}

fn canonicalize_package_json(text: &str) -> Option<String> {
    let mut val: serde_json::Value = serde_json::from_str(text).ok()?;
    let root = val.as_object_mut()?;
    root.remove("version");
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        if let Some(deps) = root
            .get_mut(section)
            .and_then(serde_json::Value::as_object_mut)
        {
            for ver in deps.values_mut() {
                if ver.is_string() {
                    *ver = serde_json::Value::String("*".to_owned());
                }
            }
        }
    }
    serde_json::to_string(&val).ok()
}

fn canonicalize_pyproject_toml(text: &str) -> Option<String> {
    let mut val: toml::Value = toml::from_str(text).ok()?;
    let root = val.as_table_mut()?;
    if let Some(project) = root.get_mut("project").and_then(toml::Value::as_table_mut) {
        project.remove("version");
        if let Some(deps) = project
            .get_mut("dependencies")
            .and_then(toml::Value::as_array_mut)
        {
            for dep in deps.iter_mut() {
                if let toml::Value::String(spec) = dep {
                    *spec = strip_python_dep_version(spec);
                }
            }
        }
    }
    toml::to_string(&val).ok()
}

fn strip_python_dep_version(spec: &str) -> String {
    let cut = spec
        .find(['=', '<', '>', '~', '!', ';'])
        .unwrap_or(spec.len());
    spec[..cut].trim().to_owned()
}

/// Computes the canonical configuration digest for a competitor directory on disk.
///
/// Includes `competitor.toml` (excluding `version` and `lockfile`) and all crawl
/// program source files (excluding lockfiles, `node_modules`, `.venv`, `target`).
///
/// # Errors
///
/// Returns [`PublishError`] if `competitor.toml` cannot be read or parsed.
pub fn compute_competitor_config_digest(competitor_dir: &Path) -> Result<String, PublishError> {
    let manifest_path = competitor_dir.join("competitor.toml");
    let manifest_toml =
        std::fs::read_to_string(&manifest_path).map_err(|source| PublishError::Io {
            path: manifest_path,
            source,
        })?;
    let mut files = BTreeMap::new();
    collect_program_files(competitor_dir, competitor_dir, &mut files)?;
    compute_config_digest_from_parts(&manifest_toml, &files)
}

fn collect_program_files(
    base_dir: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), PublishError> {
    let entries = std::fs::read_dir(dir).map_err(|source| PublishError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PublishError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(
            name,
            "competitor.toml"
                | "Cargo.lock"
                | "pnpm-lock.yaml"
                | "package-lock.json"
                | "uv.lock"
                | "go.sum"
                | "node_modules"
                | ".venv"
                | "target"
                | "__pycache__"
                | ".git"
        ) {
            continue;
        }
        if path.is_dir() {
            collect_program_files(base_dir, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path).map_err(|source| PublishError::Io {
                path: path.clone(),
                source,
            })?;
            out.insert(rel, bytes);
        }
    }
    Ok(())
}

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

/// Optional harness-only correction metadata attached when a version's run
/// commit differs from the version's commit strictly in harness files (`#2452`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCorrection {
    /// Original version commit SHA.
    pub version_commit: String,
    /// Corrected harness run commit SHA.
    pub run_commit: String,
    /// Date (`YYYY-MM-DD`) of the harness correction publication.
    pub date: IsoDate,
    /// Public link to the harness correction commit or pull request.
    pub link: String,
    /// Harness files changed between `version_commit` and `run_commit`.
    pub changed_files: Vec<String>,
    /// Prior dated report folder preserved unmodified when this correction was written
    /// as a separate dated edition (`#4791`, ADR 0025).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_edition_folder: Option<String>,
}

/// Publication status of a multi-arm conclusion (best-rival ranking or Pareto frontier)
/// that may depend on competitor rows under 14-day maintainer review (`#4791`, ADR 0025).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DependentConclusionStatus {
    /// Every arm participating in this scope is disclosed; the conclusion is published.
    Published,
    /// One or more arms participating in this scope are held under maintainer review;
    /// dependent conclusions are deferred until disclosure while preserving the full Holm family.
    Deferred {
        /// Held arm identifier(s) whose withheld evidence defers this conclusion.
        held_arms: Vec<String>,
        /// Human-readable deferral explanation.
        reason: String,
    },
    /// Required price-table unit price or verified delivery count is absent; rank is unavailable.
    Unavailable {
        /// Human-readable unavailability explanation.
        reason: String,
    },
}

/// Best-rival comparative conclusion for one full cell scope (`#4791`, ADR 0025).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BestRivalConclusion {
    /// Family / scenario name.
    pub family: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Deterministic workload configuration digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Active concurrency.
    pub concurrency: u32,
    /// Network latency profile for this scope.
    #[serde(default)]
    pub network_profile: crate::types::NetworkLatencyProfile,
    /// Primary metric ranked across eligible rivals.
    pub primary_metric: PrimaryMetric,
    /// Published vs deferred status.
    pub status: DependentConclusionStatus,
    /// Winning eligible rival arm identifier (`None` when deferred or no eligible rival exists).
    /// Includes `[allocator]` suffix when an allocator is declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_rival_arm: Option<String>,
    /// Winning eligible rival allocator (`None` when deferred, no eligible rival, or no allocator declared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_rival_allocator: Option<String>,
    /// Winning rival absolute primary metric value (`None` when deferred or unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_rival_value: Option<f64>,
    /// Eligible non-held rival arms evaluated (`empty` when deferred).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eligible_rivals: Vec<String>,
    /// Rival arms excluded because completion fell below the 95% feasibility floor, recovery capability lacked, or invalidation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ineligible_rivals: Vec<String>,
}

/// Non-dominated Pareto frontier conclusion over feasible (`>= 95%` verified completion)
/// arms for one full cell scope (`#4791`, ADR 0025).
// ADR 0025 (#4791): flat JSON schema fields mirror `BestRivalConclusion` directly so
// downstream summary/report consumers keep stable top-level scope keys without `flatten`.
// jscpd:ignore-start
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParetoFrontierConclusion {
    /// Family / scenario name.
    pub family: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Deterministic workload configuration digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Active concurrency.
    pub concurrency: u32,
    /// Network latency profile for this scope.
    #[serde(default)]
    pub network_profile: crate::types::NetworkLatencyProfile,
    /// Published vs deferred status.
    pub status: DependentConclusionStatus,
    /// Non-dominated feasible arms on the Pareto frontier (`empty` when deferred).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontier_arms: Vec<String>,
    /// Arms excluded from the frontier because completion fell below the 95% feasibility floor or recovery capability lacked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub infeasible_arms: Vec<String>,
}
// jscpd:ignore-end

/// Declared favorable direction of a performance claim (`story:2-22`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimDirection {
    /// Higher numerical value is better (for example verified pages/sec).
    HigherIsBetter,
    /// Lower numerical value is better (for example wall ms/verified or $/1k).
    LowerIsBetter,
}

/// Kind of digest-linked release asset (ADR 0032).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseAssetKind {
    /// Redacted raw NDJSON trial ledger (with held competitors withheld).
    RawTrials,
    /// Redacted trace log file.
    RedactedTrace,
    /// Redacted Callgrind profile output.
    Callgrind,
}

impl ReleaseAssetKind {
    /// Stable `snake_case` label for Markdown tables.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RawTrials => "raw_trials",
            Self::RedactedTrace => "redacted_trace",
            Self::Callgrind => "callgrind",
        }
    }
}

/// Typed Product/competitor classification for an arm (ADR 0094).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArmProductKind {
    /// First-party Goodfetch Collie Product.
    Collie,
    /// First-party Goodfetch Foxhound Product.
    Foxhound,
    /// External compared competitor.
    Competitor,
}

impl ArmProductKind {
    /// Classifies an arm identifier into its canonical [`ArmProductKind`].
    #[must_use]
    pub fn from_arm(arm: &str) -> Self {
        match product_display_name(arm) {
            Some("Goodfetch Collie") => Self::Collie,
            Some("Goodfetch Foxhound") => Self::Foxhound,
            _ => Self::Competitor,
        }
    }

    /// Human-readable Product display name or `"competitor"`.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Collie => "Goodfetch Collie",
            Self::Foxhound => "Goodfetch Foxhound",
            Self::Competitor => "competitor",
        }
    }
}

/// A declared performance claim attached to published results (`story:2-22`, `#4787`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedClaim {
    /// Stable claim identifier (for example `foxhound-vs-spider-raw-peak-matched-c16`).
    pub id: String,
    /// Goodfetch Product named by this claim (ADR 0094).
    pub product: String,
    /// Candidate arm identifier (`foxhound`, `collie`, etc.).
    #[serde(default)]
    pub candidate_arm: String,
    /// Family / scenario name.
    pub family: String,
    /// Compile axis (`base` or `peak`).
    #[serde(default = "default_peak_compile_axis")]
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    #[serde(default = "default_matched_guarantee_axis")]
    pub guarantee_axis: GuaranteeAxis,
    /// Active worker concurrency.
    #[serde(default)]
    pub concurrency: u32,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<LifecycleKind>,
    /// Deterministic workload digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_digest: Option<String>,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_hard_hash: Option<String>,
    /// Candidate allocation strategy (`mimalloc`, `system`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Rival allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Candidate build identifier (commit SHA or release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Rival build identifier (commit SHA or pinned release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
    /// Primary metric evaluated.
    pub metric: PrimaryMetric,
    /// Rival comparator arm.
    pub comparator: String,
    /// Declared favorable direction (`higher_is_better` or `lower_is_better`).
    pub direction: ClaimDirection,
    /// Minimum relative effect margin `m` (for example `0.05` for 5%).
    pub minimum_effect_delta: f64,
    /// Margin convention applied to this claim (`literal_reference_relative` for current reports;
    /// defaults to `legacy_symmetric_log_delta` when deserializing historical reports).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Verdict (or `None` while competitor is held under 14-day review).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<StandingVerdict>,
    /// Hold status for the comparator row.
    pub hold_status: HoldStatus,
}

const fn default_peak_compile_axis() -> CompileAxis {
    CompileAxis::Peak
}

const fn default_matched_guarantee_axis() -> GuaranteeAxis {
    GuaranteeAxis::Matched
}

/// One release asset entry linked by SHA-256 digest (ADR 0032).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetEntry {
    /// Asset filename attached to the GitHub Release.
    pub name: String,
    /// Typed asset kind (`raw_trials`, `redacted_trace`, or `callgrind`).
    pub kind: ReleaseAssetKind,
    /// SHA-256 digest (`sha256:<64-lowercase-hex>`).
    pub sha256: String,
    /// Byte length of the staged asset file.
    pub bytes: u64,
    /// Public download URL on the GitHub Release.
    pub url: String,
    /// Whether trace redaction was applied before staging.
    pub redacted: bool,
}

/// Manifest of release assets linked by SHA-256 digest (`release-assets.json`, ADR 0032).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetManifest {
    /// Schema version (`goodfetch-bench.release-assets.v1`).
    pub schema_version: String,
    /// GitHub Release tag holding the attached assets.
    pub release_tag: String,
    /// Date (`YYYY-MM-DD`) of publication.
    pub published_date: IsoDate,
    /// Ordered list of digest-linked release assets.
    pub assets: Vec<ReleaseAssetEntry>,
}

/// Configuration record for one arm in `configurations.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedArmConfiguration {
    /// Arm identifier (`foxhound`, `collie`, `collie-guard-off`, `spider`, etc.).
    pub arm: String,
    /// Typed Product classification (`collie`, `foxhound`, or `competitor`).
    pub product: ArmProductKind,
    /// Pinned release version recorded in the run and verified against lockfile.
    pub version: String,
    /// Canonical SHA-256 digest of crawl program + settings (excluding version bumps).
    pub config_digest: String,
    /// Resolved workspace-relative `competitor.toml` manifest path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Resolved workspace-relative `licenses.toml` path when present for this competitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licenses_path: Option<String>,
    /// Hold-back evaluation status on the publication date.
    pub hold_status: HoldStatus,
    /// Human-readable hold label (`"published"`, `"held until <date>: maintainers' review"`, or `"held: not announced"`).
    pub hold_label: String,
}

/// Standalone `configurations.json` written to `bench/results/<id>/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedConfigurations {
    /// Schema version (`goodfetch-bench.published.configurations.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Version or inter-version commit label.
    pub target_label: String,
    /// Proving ground seed recorded for reproducibility (`story:2-26`).
    pub proving_ground_seed: u64,
    /// All arms in the run (Products and competitors).
    pub arms: Vec<PublishedArmConfiguration>,
}

/// Published cell view entry: either full ADR 0025 3+1 views or a named held row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedCellRow {
    /// Campaign identifier.
    pub campaign: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Family / scenario name.
    pub family: String,
    /// Named Product (`Goodfetch Collie` / `Goodfetch Foxhound`) or competitor arm label (ADR 0094).
    pub product: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default = "default_warm_lifecycle")]
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocator: Option<String>,
    /// Active worker concurrency.
    pub concurrency: u32,
    /// Arm identifier.
    pub arm: String,
    /// Maintainer review hold status.
    pub hold_status: HoldStatus,
    /// Exact human-readable status label.
    pub hold_label: String,
    /// Full ADR 0025 3+1 views (`None` while the competitor row is held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<CellThreePlusOneViews>,
    /// Wilson 95% score confidence interval for unconditional completion rate (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_ci95: Option<WilsonInterval>,
}

/// Published standing row: every verdict (including losses and inconclusive),
/// or named with hold status while the rival is in review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedStandingRow {
    /// Named Goodfetch Product (`Goodfetch Collie` or `Goodfetch Foxhound`, ADR 0094).
    pub product: String,
    /// Family / scenario name.
    pub family: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default = "default_warm_lifecycle")]
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis.
    pub compile_axis: CompileAxis,
    /// Guarantee axis.
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Active concurrency.
    pub concurrency: u32,
    /// Candidate arm identifier.
    pub candidate_arm: String,
    /// Rival arm identifier.
    pub rival_arm: String,
    /// Candidate allocation strategy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Rival allocation strategy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Candidate build identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Rival build identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
    /// Maintainer review hold status for `rival_arm`.
    pub hold_status: HoldStatus,
    /// Exact human-readable status label.
    pub hold_label: String,
    /// Full statistical Standing (`None` while `rival_arm` is held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<StandingComparison>,
    /// `Some(true)` when any paired block failed `same_work_ok` / qualification and
    /// Lachin ordinal worst-rank / reliability accounting applied (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal_worst_rank_applied: Option<bool>,
}

/// Standalone `verdicts.json` written to `bench/results/<id>/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedVerdicts {
    /// Schema version (`goodfetch-bench.published.verdicts.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Target version or inter-version commit label.
    pub target_label: String,
    /// Products reached by this run (`Goodfetch Collie`, `Goodfetch Foxhound`).
    pub products: Vec<String>,
    /// Margin convention applied (`literal_reference_relative` for current reports;
    /// historical reports without this field deserialize as `legacy_symmetric_log_delta`).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Total number of pre-registered claims evaluated in the single unified
    /// Holm-Bonferroni family (preserved unchanged across 14-day holds and disclosures; `#4791`).
    #[serde(default)]
    pub holm_family_size: usize,
    /// All paired Standings (losses and inconclusive included; held rivals named).
    pub standings: Vec<PublishedStandingRow>,
    /// Declared claims linked to published verdicts (`story:2-22`).
    pub claims: Vec<PublishedClaim>,
}

/// Summary of non-destructive interleaved `--redo` retries recorded in raw `trials.ndjson`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedoDisclosure {
    /// Total number of interleaved block re-executions (`redo_generation > 0`).
    pub total_redo_blocks: usize,
    /// Total number of trial records produced with `redo_generation > 0`.
    pub total_redo_trials: usize,
    /// Total number of superseded original trial records archived by `--redo`.
    pub archived_trials: usize,
    /// Maximum `redo_generation` observed across the ledger (`0` when no redos occurred).
    pub max_redo_generation: u32,
    /// Count of redone blocks grouped by mandatory typed [`RedoInvalidationReason`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<RedoInvalidationReason, usize>,
}

/// Top-level `summary.json` written to `bench/results/<id>/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedSummary {
    /// Schema version (`goodfetch-bench.published.summary.v1`).
    pub schema_version: String,
    /// Target release version (`Some("0.2.0")`) for versioned runs, `None` for inter-version commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Run Git commit SHA.
    pub commit: String,
    /// Publication folder name under `bench/results/` (`<version>` or `<date>-<short_commit>`).
    pub folder_name: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Products reached by this run (`Goodfetch Collie`, `Goodfetch Foxhound`, ADR 0094/0097).
    pub products: Vec<String>,
    /// Margin convention applied (`literal_reference_relative` for current reports;
    /// historical reports without this field deserialize as `legacy_symmetric_log_delta`).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Named machine identity card.
    pub host: HostIdentity,
    /// Optional harness-only correction annotation (`#2452`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_correction: Option<HarnessCorrection>,
    /// Summary of non-destructive interleaved `--redo` retries and typed invalidation reasons.
    pub redo_disclosure: RedoDisclosure,
    /// Proving ground seed recorded for standalone reproduction (`story:2-26`).
    pub proving_ground_seed: u64,
    /// Whole-run published cells (every cell, held rows named).
    pub cells: Vec<PublishedCellRow>,
    /// Whole-run published Standings (losses & inconclusive included, held rows named).
    pub standings: Vec<PublishedStandingRow>,
    /// Declared claims.
    pub claims: Vec<PublishedClaim>,
    /// Total number of pre-registered claims in the single unified Holm-Bonferroni family (`#4791`).
    #[serde(default)]
    pub holm_family_size: usize,
    /// Best-rival comparative conclusions per scope (deferred when any rival in scope is held; `#4791`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub best_rival_conclusions: Vec<BestRivalConclusion>,
    /// Feasible Pareto frontier conclusions per scope (deferred when any arm in scope is held; `#4791`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pareto_frontier_conclusions: Vec<ParetoFrontierConclusion>,
    /// Rival tools transparently excluded from comparative ranking because they lack required recovery (`#4790`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_recovery_tools: Vec<ExcludedRecoveryTool>,
    /// Relative path to the comparison Markdown report from repo root.
    pub compare_report_path: String,
    /// Relative path to `release-assets.json` from repo root.
    pub release_assets_path: String,
    /// Relative path to `nutrition-label.json` from repo root (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nutrition_label_path: Option<String>,
    /// Relative path to `reproducibility-bundle.json` from repo root (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducibility_bundle_path: Option<String>,
    // ADR 0025 (#4674): flat JSON schema fields mirror `PublishedSummary` directly so
    // downstream summary/report consumers keep stable top-level keys without `flatten`.
    // jscpd:ignore-start
    /// Versioned compute Price table applied to all cost views (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_table: Option<ComputePriceTable>,
    /// Structured 4-Level Benchmark Mapping (`Level 1`–`Level 4` 6D Pareto + Hypervolume; `#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub four_level: Option<FourLevelBenchmarkView>,
    /// Structured Benchmark Nutrition Label (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nutrition_label: Option<BenchmarkNutritionLabel>,
    /// Compact ACM reproducibility summary referencing `reproducibility-bundle.json` (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducibility_bundle: Option<AcmReproducibilitySummary>,
    /// Mandatory prominent `Crawl4AI` attribution whenever `crawl4ai` trials appear (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crawl4ai_attribution: Option<Crawl4AiAttribution>,
    // jscpd:ignore-end
}

/// Published comparison report JSON (`bench/results/<id>/compare/report.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedCompareReport {
    /// Schema version (`goodfetch-bench.published.compare.v1`).
    pub schema_version: String,
    /// Target release version (when versioned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Run commit SHA.
    pub commit: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Products reached by this comparison report.
    pub products: Vec<String>,
    /// Margin convention applied (`literal_reference_relative` for current reports;
    /// historical reports without this field deserialize as `legacy_symmetric_log_delta`).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Named machine identity card.
    pub host: HostIdentity,
    /// Optional harness-only correction annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_correction: Option<HarnessCorrection>,
    /// Summary of non-destructive interleaved `--redo` retries and typed invalidation reasons.
    pub redo_disclosure: RedoDisclosure,
    /// Whole-run cells (every cell; held rows named with figures suppressed).
    pub cells: Vec<PublishedCellRow>,
    /// Whole-run Standings (every verdict; held rivals named with figures suppressed).
    pub standings: Vec<PublishedStandingRow>,
    /// Total number of pre-registered claims in the single unified Holm-Bonferroni family (`#4791`).
    #[serde(default)]
    pub holm_family_size: usize,
    /// Best-rival comparative conclusions per scope (deferred when any rival in scope is held; `#4791`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub best_rival_conclusions: Vec<BestRivalConclusion>,
    /// Feasible Pareto frontier conclusions per scope (deferred when any arm in scope is held; `#4791`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pareto_frontier_conclusions: Vec<ParetoFrontierConclusion>,
    /// Rival tools transparently excluded from comparative ranking because they lack required recovery (`#4790`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_recovery_tools: Vec<ExcludedRecoveryTool>,
    /// Digest-linked release assets (raw data, redacted traces, Callgrind outputs).
    pub release_assets: Vec<ReleaseAssetEntry>,
    // ADR 0025 (#4674): flat JSON schema fields mirror `PublishedSummary` directly so
    // downstream summary/report consumers keep stable top-level keys without `flatten`.
    // jscpd:ignore-start
    /// Versioned compute Price table applied to all cost views (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_table: Option<ComputePriceTable>,
    /// Structured 4-Level Benchmark Mapping (`Level 1`–`Level 4` 6D Pareto + Hypervolume; `#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub four_level: Option<FourLevelBenchmarkView>,
    /// Structured Benchmark Nutrition Label (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nutrition_label: Option<BenchmarkNutritionLabel>,
    /// Compact ACM reproducibility summary referencing `reproducibility-bundle.json` (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducibility_bundle: Option<AcmReproducibilitySummary>,
    /// Mandatory prominent `Crawl4AI` attribution whenever `crawl4ai` trials appear (`#4674`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crawl4ai_attribution: Option<Crawl4AiAttribution>,
    // jscpd:ignore-end
}

/// Redacted trial record entry committed in `compare/trials.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedTrialSummary {
    /// Active trial count in the raw run.
    pub total_active_trials: usize,
    /// Trials included verbatim (first-party + non-held competitors).
    pub published_trials: Vec<Layer3TrialRecord>,
    /// Count of trials withheld per held competitor arm (row named, figures withheld).
    pub held_competitors: BTreeMap<String, String>,
}

/// Request parameters for [`publish_run`] and [`publish_run_with_git`].
///
/// Intentionally carries NO cell-selection or competitor-filtering option:
/// every published run is written whole (`#2452`, ADR 0025).
#[derive(Clone, Debug)]
pub struct PublishRequest {
    /// Directory containing the benchmark/comparison run (`report.json`, `trials.ndjson`, etc.).
    pub run_dir: PathBuf,
    /// Repository root where `bench/results/`, `bench/review-windows.toml`, and `docs/root/benchmarks.md` live.
    pub repo_root: PathBuf,
    /// Target minor/major release version (`x.y.0`, including `0.y.0` previews).
    pub version: Option<String>,
    /// Target commit SHA for an owner-requested inter-version run on public `main`.
    pub commit: Option<String>,
    /// Optional publication date override (`YYYY-MM-DD`; defaults to today UTC).
    pub publish_date: Option<IsoDate>,
    /// Optional GitHub Release tag for digest-linked release asset URLs.
    pub release_tag: Option<String>,
    /// Optional staging directory for redacted release assets (defaults to `<repo_root>/target/bench-release-assets/<folder>`).
    pub assets_out_dir: Option<PathBuf>,
    /// Optional link to the harness-correction commit or PR when the run commit differs only in harness files.
    pub correction_link: Option<String>,
    /// Minimum required paired blocks per matrix cell (defaults to [`MIN_EXPLORATORY_BLOCKS`]).
    pub min_blocks: usize,
    /// Proving ground seed recorded for standalone reproduction (`story:2-26`).
    pub proving_ground_seed: u64,
    /// Optional explicit calibrated `calibration.toml` path (when omitted, checks
    /// `<run_dir>/calibration.toml`, `<repo_root>/goodfetch-bench/calibration.toml`,
    /// and the built-in config via [`load_builtin_calibrated`]).
    pub calibration_config: Option<PathBuf>,
    /// Optional inline predeclared [`ClaimsManifest`] shared with `release-gate` (`#4787`).
    pub claims_manifest: Option<ClaimsManifest>,
    /// Optional explicit path to `claims-manifest.json` (`#4787`).
    pub claims_manifest_path: Option<PathBuf>,
    /// Optional explicit path to a versioned compute `price-table.toml` (`#4674`).
    pub price_table_path: Option<PathBuf>,
    /// Level 4 multi-objective scoring policy (`Pareto6dHypervolume`; linear weights rejected fail-closed; `#4674`).
    pub pareto_scoring_policy: ParetoScoringPolicy,
}

const fn default_warm_lifecycle() -> LifecycleKind {
    LifecycleKind::Warm
}

impl PublishRequest {
    /// Creates a request with standard defaults (`min_blocks = 5`, default seed `4144`).
    #[must_use]
    pub fn new(run_dir: PathBuf, repo_root: PathBuf) -> Self {
        Self {
            run_dir,
            repo_root,
            version: None,
            commit: None,
            publish_date: None,
            release_tag: None,
            assets_out_dir: None,
            correction_link: None,
            min_blocks: MIN_EXPLORATORY_BLOCKS,
            proving_ground_seed: crate::compare::DEFAULT_COMPARE_SEED,
            calibration_config: None,
            claims_manifest: None,
            claims_manifest_path: None,
            price_table_path: None,
            pareto_scoring_policy: ParetoScoringPolicy::Pareto6dHypervolume,
        }
    }
}

/// Paths and metadata produced by a successful publication.
#[derive(Clone, Debug)]
pub struct PublishOutcome {
    /// Published result directory (`bench/results/<version>` or `bench/results/<date>-<commit>`).
    pub result_dir: PathBuf,
    /// Comparison report directory (`<result_dir>/compare`).
    pub compare_dir: PathBuf,
    /// Regenerated Benchmarks docs page (`docs/root/benchmarks.md`).
    pub benchmarks_doc_path: PathBuf,
    /// Staging directory holding redacted release assets ready to attach to the GitHub Release.
    pub assets_staging_dir: PathBuf,
    /// Summary written to `<result_dir>/summary.json`.
    pub summary: PublishedSummary,
    /// Release asset manifest written to `<result_dir>/release-assets.json`.
    pub release_assets: ReleaseAssetManifest,
    /// Benchmark Nutrition Label written to `<result_dir>/nutrition-label.json` (`#4674`).
    pub nutrition_label: BenchmarkNutritionLabel,
    /// Self-contained ACM reproducibility bundle written to `<result_dir>/reproducibility-bundle.json` (`#4674`).
    pub reproducibility_bundle: AcmReproducibilityBundle,
}

/// Publishes one benchmark/comparison run folder using the local system `git` binary.
///
/// # Errors
///
/// Returns [`PublishError`] and writes nothing to `bench/results/` or
/// `docs/root/benchmarks.md` if any publication rule fails.
pub fn publish_run(req: &PublishRequest) -> Result<PublishOutcome, PublishError> {
    publish_run_with_git(req, &SystemGitInspector)
}

/// Publishes one benchmark/comparison run folder using an injected [`GitInspector`].
///
/// Validates every requirement before writing any file into `repo_root` so a
/// refused run leaves the repository untouched.
///
/// # Errors
///
/// Returns [`PublishError`] on any version, commit, diff, completeness,
/// machine-identity, same-work, or lockfile-pin failure.
#[expect(
    clippy::too_many_lines,
    reason = "fail-closed publication pipeline validates all invariants before atomically writing result files, release assets, and docs page"
)]
pub fn publish_run_with_git(
    req: &PublishRequest,
    git: &dyn GitInspector,
) -> Result<PublishOutcome, PublishError> {
    // 1. Validate target (--version vs --commit), scoring policy, and completeness floor (B >= MIN_EXPLORATORY_BLOCKS).
    validate_pareto_scoring_policy(req.pareto_scoring_policy)?;
    if req.min_blocks < MIN_EXPLORATORY_BLOCKS {
        return Err(PublishError::InvalidRunData {
            reason: format!(
                "`min_blocks` ({}) cannot be lower than ADR 0025's minimum paired-block floor ({MIN_EXPLORATORY_BLOCKS})",
                req.min_blocks
            ),
        });
    }
    let target = PublishTarget::from_options(req.version.as_deref(), req.commit.as_deref())?;
    let publish_date = req.publish_date.unwrap_or_else(IsoDate::today_utc);

    // 1b. Fail closed on a dirty git working tree before loading or writing anything.
    let dirty_files = git.dirty_files(&req.repo_root)?;
    if !dirty_files.is_empty() {
        return Err(PublishError::DirtyWorkingTree { dirty_files });
    }

    // 2. Load report.json (host/commit/rate_card metadata) and raw trials.ndjson.
    let (report, trials) = load_run_artifacts(&req.run_dir)?;

    // 3. Enforce calibrated configuration validity fail-closed (#4456), load the
    //    versioned compute Price table (#4674), recompute every derived view
    //    directly from raw trials.ndjson (ignoring pre-baked report.views/report.standings),
    //    and validate publishability + block floor.
    let calibration = require_publish_calibration(req)?;
    let price_table = resolve_publish_price_table(req, &report)?;
    let effective_rate_card = price_table.to_rate_card();
    let effective_min_blocks = req
        .min_blocks
        .max(usize::try_from(calibration.blocks).unwrap_or(MIN_EXPLORATORY_BLOCKS));
    let recomputed_views =
        build_views(&trials, &effective_rate_card).map_err(|err| PublishError::InvalidRunData {
            reason: format!("recomputing derived views from raw trials: {err}"),
        })?;
    let redo_disclosure = summarize_redo_disclosure(&trials)?;
    let provenance_audit =
        validate_report_and_trials(&report, &trials, &recomputed_views, effective_min_blocks)?;

    // 4. Validate commit, active trial commit consistency, and harness-only diff rule.
    let run_commit_sha = CommitSha::parse(&report.commit)?;
    for trial in trials.iter().filter(|t| t.is_active()) {
        if !run_commit_sha.matches(&trial.key.commit) {
            return Err(PublishError::InvalidCommit {
                commit: trial.key.commit.clone(),
                reason: format!(
                    "trial `{}` recorded commit `{}`, which does not match report commit `{}`",
                    trial.key.attempt_id, trial.key.commit, report.commit
                ),
            });
        }
    }
    let (version_str, folder_name, release_tag, harness_correction) = match &target {
        PublishTarget::Version(version) => {
            let version_commit = git.version_commit(&req.repo_root, version)?;
            let run_commit = run_commit_sha;
            let prior_summary_path = req
                .repo_root
                .join("bench")
                .join("results")
                .join(version.as_str())
                .join("summary.json");
            let prior_edition_exists = prior_summary_path.is_file();
            let prior_published_date = if prior_edition_exists {
                std::fs::read_to_string(&prior_summary_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<PublishedSummary>(&raw).ok())
                    .map(|summary| summary.published_date)
            } else {
                None
            };
            let mut correction = if run_commit.matches(&version_commit) {
                req.correction_link.clone().map(|link| HarnessCorrection {
                    version_commit,
                    run_commit: run_commit.as_str().to_owned(),
                    date: publish_date,
                    link,
                    changed_files: Vec::new(),
                    prior_edition_folder: None,
                })
            } else {
                let changed =
                    git.diff_files(&req.repo_root, &version_commit, run_commit.as_str())?;
                let disallowed: Vec<String> = changed
                    .iter()
                    .filter(|p| !is_harness_only_path(p))
                    .cloned()
                    .collect();
                if !disallowed.is_empty() || changed.is_empty() {
                    return Err(PublishError::DisallowedCommitDiff {
                        version_commit,
                        run_commit: run_commit.as_str().to_owned(),
                        disallowed_files: if disallowed.is_empty() {
                            vec!["<empty diff between distinct commits>".to_owned()]
                        } else {
                            disallowed
                        },
                    });
                }
                let link = req.correction_link.clone().unwrap_or_else(|| {
                    format!("{DEFAULT_COMMIT_BASE_URL}/{}", run_commit.as_str())
                });
                Some(HarnessCorrection {
                    version_commit,
                    run_commit: run_commit.as_str().to_owned(),
                    date: publish_date,
                    link,
                    changed_files: changed,
                    prior_edition_folder: None,
                })
            };
            // Retain BOTH dated reports whenever a correction OR a later-date post-disclosure
            // recomputation is published after an earlier dated edition of the same version
            // already exists (`#4791`, ADR 0025).
            let is_correction_edition = correction.is_some() || req.correction_link.is_some();
            let is_later_date_recomputation =
                prior_published_date.is_some_and(|prior_date| prior_date != publish_date);
            let folder_name =
                if prior_edition_exists && (is_correction_edition || is_later_date_recomputation) {
                    if let Some(corr) = correction.as_mut() {
                        corr.prior_edition_folder = Some(version.as_str().to_owned());
                    }
                    let base = if is_correction_edition {
                        format!("{version}-correction-{publish_date}")
                    } else {
                        format!("{version}-edition-{publish_date}")
                    };
                    let base_summary = req
                        .repo_root
                        .join("bench")
                        .join("results")
                        .join(&base)
                        .join("summary.json");
                    if base_summary.is_file() {
                        format!("{base}-{}", run_commit.short())
                    } else {
                        base
                    }
                } else {
                    version.as_str().to_owned()
                };
            let tag = req
                .release_tag
                .clone()
                .unwrap_or_else(|| format!("v{version}"));
            (
                Some(version.as_str().to_owned()),
                folder_name,
                tag,
                correction,
            )
        }
        PublishTarget::Commit(commit) => {
            if !commit.matches(&report.commit) {
                return Err(PublishError::InvalidCommit {
                    commit: commit.as_str().to_owned(),
                    reason: format!(
                        "run report recorded commit `{}`, which does not match `--commit {}`",
                        report.commit, commit
                    ),
                });
            }
            if !git.is_on_main(&req.repo_root, commit.as_str())? {
                return Err(PublishError::InvalidCommit {
                    commit: commit.as_str().to_owned(),
                    reason: "commit is not on public `main`".to_owned(),
                });
            }
            let folder = format!("{publish_date}-{}", commit.short());
            let tag = req
                .release_tag
                .clone()
                .unwrap_or_else(|| format!("bench-{folder}"));
            (None, folder, tag, None)
        }
    };

    // 4b. Require the predeclared ClaimsManifest (never infer the plan from
    //     whichever tools returned) and recompute every Standing exclusively
    //     from raw trials.ndjson in one unified Holm-Bonferroni pass (#4787).
    let claims_manifest = resolve_claims_manifest(req, &report)?;
    let spider_primary_violations = audit_spider_http_claims_primary(&claims_manifest);
    if !spider_primary_violations.is_empty() {
        let reasons: Vec<String> = spider_primary_violations
            .iter()
            .map(|v| format!("[{}] {}", v.kind.label(), v.message))
            .collect();
        return Err(PublishError::InvalidProvenance {
            reason: reasons.join("; "),
        });
    }
    let mut stats_cfg = PairedStatsConfig::confirmatory("foxhound")
        .with_execution_class(report.execution_class)
        .with_rate_card(effective_rate_card)
        .with_rope_delta(calibration.rope_delta);
    stats_cfg.alpha = calibration.alpha;
    let recomputed_standings = compare_campaign_claims(&trials, &claims_manifest, &stats_cfg)
        .map_err(|err| PublishError::InvalidClaimsEvidence {
            reason: err.to_string(),
        })?;

    // 5. Verify competitor versions match committed manifests and lockfiles at the run's commit,
    //    and compute each arm's canonical config digest (excluding version bumps).
    let arm_configs = verify_competitor_locks_and_digests(
        &req.repo_root,
        &report.commit,
        &report.host,
        &recomputed_views,
        &recomputed_standings,
        &trials,
        git,
    )?;

    // 6. Load 14-day maintainer review hold-back registry and evaluate every arm.
    let review_registry = ReviewWindowsRegistry::load(&req.repo_root)?;
    let mut arm_holds: BTreeMap<String, HoldStatus> = BTreeMap::new();
    let mut published_arm_configs: Vec<PublishedArmConfiguration> = Vec::new();
    for (arm, info) in &arm_configs {
        let hold_status = review_registry.evaluate(arm, &info.config_digest, publish_date);
        arm_holds.insert(arm.clone(), hold_status);
        published_arm_configs.push(PublishedArmConfiguration {
            arm: arm.clone(),
            product: ArmProductKind::from_arm(arm),
            version: info.version.clone(),
            config_digest: info.config_digest.clone(),
            manifest_path: info.manifest_path.clone(),
            licenses_path: info.licenses_path.clone(),
            hold_status,
            hold_label: hold_status.display_label(),
        });
    }

    // 7. Determine Products reached (ADR 0094 / ADR 0097) from recomputed views/standings.
    let products = collect_products_reached(&recomputed_views, &recomputed_standings);

    // 8. Build whole-run cells, standings, claims, and dependent multi-arm conclusions
    //    (applying hold-back to held competitors while preserving full Holm family `m`).
    let holm_family_size = claims_manifest.claims.len();
    let excluded_recovery_tools = provenance_audit.excluded_tools;
    let publishable_standings: Vec<StandingComparison> = recomputed_standings
        .iter()
        .filter(|st| !is_recovery_excluded(&excluded_recovery_tools, &st.rival_arm, &st.family))
        .cloned()
        .collect();
    let ineligible_rival_cells = collect_ineligible_rival_cells(&trials);
    let cells = build_published_cells(&recomputed_views, &arm_holds);
    let standings = build_published_standings(&publishable_standings, &arm_holds);
    let claims = build_published_claims(&req.run_dir, &publishable_standings, &arm_holds)?;
    let best_rival_conclusions = build_best_rival_conclusions(
        &recomputed_views,
        &recomputed_standings,
        &arm_holds,
        &excluded_recovery_tools,
        &ineligible_rival_cells,
    );
    let level4_pareto_6d = pareto::build_level4_pareto_scopes(
        &recomputed_views,
        &arm_holds,
        &excluded_recovery_tools,
        &ineligible_rival_cells,
        req.pareto_scoring_policy,
    )?;
    let pareto_frontier_conclusions: Vec<ParetoFrontierConclusion> = level4_pareto_6d
        .iter()
        .map(Level4ParetoScope::to_conclusion)
        .collect();
    let four_level = four_level::build_four_level_view(&cells, level4_pareto_6d);
    let crawl4ai_attribution = build_crawl4ai_attribution(&trials, &published_arm_configs);
    let nutrition_label = nutrition::build_nutrition_label(&nutrition::NutritionLabelInputs {
        published_date: publish_date,
        target_label: &folder_name,
        commit: &report.commit,
        products: &products,
        host: &report.host,
        execution_class: report.execution_class,
        calibration: &calibration,
        min_blocks: effective_min_blocks,
        holm_family_size,
        price_table: &price_table,
        redo_disclosure: &redo_disclosure,
        arm_configs: &published_arm_configs,
        cells: &cells,
        best_rival_conclusions: &best_rival_conclusions,
        level4_pareto_6d: &four_level.level4_pareto_6d,
    });

    // 9. Stage redacted release assets (raw trials with held competitors withheld, traces, Callgrind)
    //    and compute SHA-256 digests.
    let assets_staging_dir = req.assets_out_dir.clone().unwrap_or_else(|| {
        req.repo_root
            .join("target")
            .join("bench-release-assets")
            .join(&folder_name)
    });
    let release_assets = stage_release_assets(
        &req.run_dir,
        &assets_staging_dir,
        &trials,
        &arm_holds,
        &release_tag,
        publish_date,
    )?;

    // 10. Prepare committed artifacts under bench/results/<folder_name>/ and compare/.
    let compare_report_rel = format!("bench/results/{folder_name}/compare/report.md");
    let release_assets_rel = format!("bench/results/{folder_name}/release-assets.json");
    let nutrition_label_rel = format!("bench/results/{folder_name}/nutrition-label.json");
    let reproducibility_bundle_rel =
        format!("bench/results/{folder_name}/reproducibility-bundle.json");

    let trial_summary = build_published_trial_summary(&trials, &arm_holds);
    let trials_asset = release_assets
        .assets
        .iter()
        .find(|a| a.kind == ReleaseAssetKind::RawTrials)
        .ok_or_else(|| PublishError::InvalidRunData {
            reason: "staged release assets missing raw trials archive".to_owned(),
        })?;
    let reproducibility_bundle =
        nutrition::build_acm_reproducibility_bundle(&nutrition::AcmBundleInputs {
            published_date: publish_date,
            version: version_str.as_deref(),
            commit: &report.commit,
            folder_name: &folder_name,
            proving_ground_seed: req.proving_ground_seed,
            host: &report.host,
            calibration: &calibration,
            price_table: &price_table,
            redo_disclosure: &redo_disclosure,
            claims_manifest: &claims_manifest,
            arm_configs: &published_arm_configs,
            trial_summary: &trial_summary,
            trials_asset,
        });
    let bundle_json_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&reproducibility_bundle).map_err(|err| {
            PublishError::InvalidRunData {
                reason: format!("serializing ACM reproducibility bundle: {err}"),
            }
        })?
    );
    let bundle_sha256 = sha256_prefixed(bundle_json_text.as_bytes());
    let reproducibility_summary = nutrition::summarize_acm_bundle(
        &reproducibility_bundle,
        &reproducibility_bundle_rel,
        bundle_sha256,
    );

    let summary = PublishedSummary {
        schema_version: PUBLISHED_SUMMARY_SCHEMA_VERSION.to_owned(),
        version: version_str.clone(),
        commit: report.commit.clone(),
        folder_name: folder_name.clone(),
        published_date: publish_date,
        products: products.clone(),
        margin_convention: MarginConvention::current(),
        host: report.host.clone(),
        harness_correction: harness_correction.clone(),
        redo_disclosure: redo_disclosure.clone(),
        proving_ground_seed: req.proving_ground_seed,
        cells: cells.clone(),
        standings: standings.clone(),
        claims: claims.clone(),
        holm_family_size,
        best_rival_conclusions: best_rival_conclusions.clone(),
        pareto_frontier_conclusions: pareto_frontier_conclusions.clone(),
        excluded_recovery_tools: excluded_recovery_tools.clone(),
        compare_report_path: compare_report_rel,
        release_assets_path: release_assets_rel,
        nutrition_label_path: Some(nutrition_label_rel),
        reproducibility_bundle_path: Some(reproducibility_bundle_rel),
        price_table: Some(price_table.clone()),
        four_level: Some(four_level.clone()),
        nutrition_label: Some(nutrition_label.clone()),
        reproducibility_bundle: Some(reproducibility_summary.clone()),
        crawl4ai_attribution: crawl4ai_attribution.clone(),
    };

    let verdicts = PublishedVerdicts {
        schema_version: PUBLISHED_VERDICTS_SCHEMA_VERSION.to_owned(),
        published_date: publish_date,
        target_label: folder_name.clone(),
        products: products.clone(),
        margin_convention: MarginConvention::current(),
        holm_family_size,
        standings: standings.clone(),
        claims,
    };

    let configurations = PublishedConfigurations {
        schema_version: PUBLISHED_CONFIGS_SCHEMA_VERSION.to_owned(),
        published_date: publish_date,
        target_label: folder_name.clone(),
        proving_ground_seed: req.proving_ground_seed,
        arms: published_arm_configs,
    };

    let compare_report = PublishedCompareReport {
        schema_version: PUBLISHED_COMPARE_SCHEMA_VERSION.to_owned(),
        version: version_str,
        commit: report.commit.clone(),
        published_date: publish_date,
        products,
        margin_convention: MarginConvention::current(),
        host: report.host.clone(),
        harness_correction,
        redo_disclosure,
        cells,
        standings,
        holm_family_size,
        best_rival_conclusions,
        pareto_frontier_conclusions,
        excluded_recovery_tools,
        release_assets: release_assets.assets.clone(),
        price_table: Some(price_table),
        four_level: Some(four_level),
        nutrition_label: Some(nutrition_label.clone()),
        reproducibility_bundle: Some(reproducibility_summary),
        crawl4ai_attribution,
    };

    let report_markdown = render_compare_report_markdown(&compare_report);
    if let Some(violation) =
        crate::antibot_w8::validate_adr0150_wording(&report_markdown, "compare/report.md")
            .into_iter()
            .next()
    {
        return Err(PublishError::Adr0150WordingViolation {
            family: violation.family,
            matched: violation.matched,
            location: violation.location,
        });
    }

    let result_dir = req
        .repo_root
        .join("bench")
        .join("results")
        .join(&folder_name);
    let compare_dir = result_dir.join("compare");
    std::fs::create_dir_all(&compare_dir).map_err(|source| PublishError::Io {
        path: compare_dir.clone(),
        source,
    })?;

    write_json_file(&result_dir.join("summary.json"), &summary)?;
    write_json_file(&result_dir.join("verdicts.json"), &verdicts)?;
    write_json_file(&result_dir.join("configurations.json"), &configurations)?;
    write_json_file(&result_dir.join("release-assets.json"), &release_assets)?;
    write_json_file(&result_dir.join("nutrition-label.json"), &nutrition_label)?;
    write_text_file(
        &result_dir.join("reproducibility-bundle.json"),
        &bundle_json_text,
    )?;
    write_json_file(&compare_dir.join("report.json"), &compare_report)?;
    write_json_file(&compare_dir.join("trials.json"), &trial_summary)?;
    write_text_file(&compare_dir.join("report.md"), &report_markdown)?;

    // 11. Regenerate the docs site's root Benchmarks page (docs/root/benchmarks.md, ADR 0097).
    let benchmarks_doc_path = regenerate_benchmarks_page(&req.repo_root)?;

    Ok(PublishOutcome {
        result_dir,
        compare_dir,
        benchmarks_doc_path,
        assets_staging_dir,
        summary,
        release_assets,
        nutrition_label,
        reproducibility_bundle,
    })
}

fn load_run_artifacts(
    run_dir: &Path,
) -> Result<(CompetitiveReport, Vec<Layer3TrialRecord>), PublishError> {
    let report_path = run_dir.join("report.json");
    if !report_path.is_file() {
        return Err(PublishError::MissingRunArtifact {
            path: report_path,
            reason: "report.json is absent (run incomplete or same-work check failed)".to_owned(),
        });
    }
    let report_text = std::fs::read_to_string(&report_path).map_err(|source| PublishError::Io {
        path: report_path.clone(),
        source,
    })?;
    let report: CompetitiveReport =
        serde_json::from_str(&report_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", report_path.display()),
        })?;

    let ndjson_path = run_dir.join("trials.ndjson");
    let json_path = run_dir.join("trials.json");
    let (trials_path, raw_bytes) = if ndjson_path.is_file() {
        let bytes = std::fs::read(&ndjson_path).map_err(|source| PublishError::Io {
            path: ndjson_path.clone(),
            source,
        })?;
        (ndjson_path, bytes)
    } else if json_path.is_file() {
        let bytes = std::fs::read(&json_path).map_err(|source| PublishError::Io {
            path: json_path.clone(),
            source,
        })?;
        (json_path, bytes)
    } else {
        return Err(PublishError::MissingRunArtifact {
            path: ndjson_path,
            reason: "expected `trials.ndjson` or `trials.json` in run folder".to_owned(),
        });
    };

    let raw_text = String::from_utf8(raw_bytes).map_err(|err| PublishError::InvalidRunData {
        reason: format!(
            "trials file `{}` is not valid UTF-8: {err}",
            trials_path.display()
        ),
    })?;
    let trials: Vec<Layer3TrialRecord> = if trials_path.extension().is_some_and(|ext| ext == "json")
    {
        serde_json::from_str(&raw_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", trials_path.display()),
        })?
    } else {
        parse_ndjson(&raw_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", trials_path.display()),
        })?
    };

    Ok((report, trials))
}

fn require_publish_calibration(req: &PublishRequest) -> Result<CalibrationConfig, PublishError> {
    if let Some(path) = req.calibration_config.as_deref() {
        return Ok(load_calibrated_from_path(path)?);
    }
    let run_cal = req.run_dir.join("calibration.toml");
    if run_cal.is_file() {
        return Ok(load_calibrated_from_path(&run_cal)?);
    }
    let repo_cal = req.repo_root.join("goodfetch-bench/calibration.toml");
    if repo_cal.is_file() {
        return Ok(load_calibrated_from_path(&repo_cal)?);
    }
    Ok(load_builtin_calibrated()?)
}

fn resolve_publish_price_table(
    req: &PublishRequest,
    report: &CompetitiveReport,
) -> Result<ComputePriceTable, PublishError> {
    if let Some(path) = req.price_table_path.as_deref() {
        return load_price_table_from_path(path);
    }
    let run_price_table = req.run_dir.join("price-table.toml");
    if run_price_table.is_file() {
        return load_price_table_from_path(&run_price_table);
    }
    if report.rate_card != ComputeRateCard::default_public() {
        return Ok(ComputePriceTable::from_rate_card(&report.rate_card));
    }
    let repo_price_table = req.repo_root.join(DEFAULT_PRICE_TABLE_REL_PATH);
    if repo_price_table.is_file() {
        return load_price_table_from_path(&repo_price_table);
    }
    load_builtin_price_table()
}

fn resolve_claims_manifest(
    req: &PublishRequest,
    report: &CompetitiveReport,
) -> Result<ClaimsManifest, PublishError> {
    if let Some(manifest) = &req.claims_manifest {
        return Ok(manifest.clone());
    }
    if let Some(path) = req.claims_manifest_path.as_deref() {
        let raw = std::fs::read_to_string(path).map_err(|source| PublishError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        return serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", path.display()),
        });
    }
    let manifest_path = req.run_dir.join("claims-manifest.json");
    if manifest_path.is_file() {
        let raw = std::fs::read_to_string(&manifest_path).map_err(|source| PublishError::Io {
            path: manifest_path.clone(),
            source,
        })?;
        return serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", manifest_path.display()),
        });
    }
    if let Some(manifest) = &report.claims_manifest {
        return Ok(manifest.clone());
    }
    Err(PublishError::MissingClaimsManifest {
        reason: format!(
            "no predeclared claims manifest found (checked PublishRequest::claims_manifest, `{}` and report.claims_manifest); publication never infers the plan from whichever tools returned",
            manifest_path.display()
        ),
    })
}

type RedoBlockScope<'a> = (
    &'a str,
    &'a str,
    &'a str,
    LifecycleKind,
    &'a str,
    Option<u64>,
    CompileAxis,
    GuaranteeAxis,
    Option<&'a str>,
    u32,
    u32,
);

fn redo_scope(rec: &Layer3TrialRecord) -> RedoBlockScope<'_> {
    (
        rec.key.campaign.as_str(),
        rec.family.as_str(),
        rec.key.host_id.as_str(),
        rec.lifecycle,
        rec.key.workload_digest.as_str(),
        rec.key.workload_size,
        rec.key.compile_axis,
        rec.key.guarantee_axis,
        rec.key.settings_profile.as_deref(),
        rec.key.concurrency,
        rec.key.block,
    )
}

fn summarize_redo_disclosure(trials: &[Layer3TrialRecord]) -> Result<RedoDisclosure, PublishError> {
    let mut archived_reasons: BTreeMap<(RedoBlockScope<'_>, u32), RedoInvalidationReason> =
        BTreeMap::new();
    let mut redo_events: BTreeMap<(RedoBlockScope<'_>, u32), RedoInvalidationReason> =
        BTreeMap::new();
    let mut archived_trials = 0usize;
    let mut total_redo_trials = 0usize;
    let mut max_redo_generation = 0u32;

    for rec in trials {
        if rec.redo_generation > 0 && rec.redo_reason.is_none() {
            return Err(PublishError::InvalidRunData {
                reason: format!(
                    "trial `{}` has redo_generation={} without a typed redo_reason",
                    rec.key.attempt_id, rec.redo_generation
                ),
            });
        }
        if rec.archived {
            archived_trials += 1;
            if let Some(reason) = rec.redo_reason {
                archived_reasons.insert((redo_scope(rec), rec.redo_generation), reason);
            }
        }
        if rec.redo_generation > 0 {
            total_redo_trials += 1;
            max_redo_generation = max_redo_generation.max(rec.redo_generation);
            if let Some(reason) = rec.redo_reason {
                redo_events
                    .entry((redo_scope(rec), rec.redo_generation))
                    .or_insert(reason);
            }
        }
    }

    let mut reasons: BTreeMap<RedoInvalidationReason, usize> = BTreeMap::new();
    for (&(scope, gen_num), &fallback_reason) in &redo_events {
        // When a block is redone multiple times, `apply_interleaved_redo` records
        // each transition `g -> g+1` on the archived generation `g` block; prefer
        // that archived transition reason when present so chained redos preserve
        // every distinct invalidation reason accurately.
        let reason = gen_num
            .checked_sub(1)
            .and_then(|prev_gen| archived_reasons.get(&(scope, prev_gen)).copied())
            .unwrap_or(fallback_reason);
        *reasons.entry(reason).or_insert(0) += 1;
    }

    Ok(RedoDisclosure {
        total_redo_blocks: redo_events.len(),
        total_redo_trials,
        archived_trials,
        max_redo_generation,
        reasons,
    })
}

fn validate_report_and_trials(
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
    recomputed_views: &[CellThreePlusOneViews],
    min_blocks: usize,
) -> Result<ProvenanceAudit, PublishError> {
    if !report.publishable || !report.host.is_publishable() {
        return Err(PublishError::NotPublishable {
            reason: format!(
                "execution_class=`{}`, report.publishable={}, host.is_publishable={}",
                report.execution_class.label(),
                report.publishable,
                report.host.is_publishable()
            ),
        });
    }

    validate_named_machine(&report.host)?;

    let active_trials: Vec<&Layer3TrialRecord> = trials
        .iter()
        .filter(|t| t.is_active() && !t.is_descriptive_site_ledger())
        .collect();
    if active_trials.is_empty() {
        return Err(PublishError::InsufficientTrials {
            cell: "all".to_owned(),
            found_blocks: 0,
            required_blocks: min_blocks,
        });
    }

    if recomputed_views.is_empty() {
        return Err(PublishError::FailedSameWork {
            reason: "recomputed views contain zero cells".to_owned(),
        });
    }

    for trial in trials {
        validate_w8_trial_wording_for_publish(trial)?;
    }

    let trial_blocks_by_cell = validate_active_trials(&active_trials)?;
    validate_view_cells(recomputed_views, &trial_blocks_by_cell, min_blocks)?;

    let provenance_audit = audit_trials_provenance(trials, report.execution_class);
    if !provenance_audit.claim_eligible {
        let reasons: Vec<String> = provenance_audit
            .violations
            .iter()
            .map(|v| format!("[{}] {}", v.kind.label(), v.message))
            .collect();
        return Err(PublishError::InvalidProvenance {
            reason: reasons.join("; "),
        });
    }
    Ok(provenance_audit)
}

type CellBlockKey<'a> = (
    &'a str,
    LifecycleKind,
    &'a str,
    Option<u64>,
    CompileAxis,
    GuaranteeAxis,
    Option<&'a str>,
    Option<&'a str>,
    u32,
    &'a str,
);

fn validate_active_trials<'a>(
    active_trials: &[&'a Layer3TrialRecord],
) -> Result<BTreeMap<CellBlockKey<'a>, BTreeSet<u32>>, PublishError> {
    let mut trial_blocks_by_cell: BTreeMap<CellBlockKey<'a>, BTreeSet<u32>> = BTreeMap::new();
    for trial in active_trials {
        if !trial.invalidation.is_valid() {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "trial `{}` ({}/{}) is invalidated: {}",
                    trial.key.attempt_id,
                    trial.family,
                    trial.key.arm,
                    trial.invalidation.label()
                ),
            });
        }
        let first_party = is_first_party_arm(&trial.key.arm);
        if let Some(verdict) = trial.action_witness.as_ref() {
            if verdict.totals.invalid_observation > 0 || !verdict.totals.reconciles_to_plan() {
                return Err(PublishError::FailedSameWork {
                    reason: format!(
                        "trial `{}` ({}/{}) recorded invalid action witness observation(s) (invalid={}, accounted {}/{})",
                        trial.key.attempt_id,
                        trial.family,
                        trial.key.arm,
                        verdict.totals.invalid_observation,
                        verdict.totals.accounted_tasks(),
                        verdict.totals.planned_tasks
                    ),
                });
            }
            if first_party
                && (!verdict.forced_dispatch_contract_ok
                    || verdict.totals.reported_success_contradicted_by_site > 0
                    || verdict.totals.tool_failed > 0)
            {
                return Err(PublishError::FailedSameWork {
                    reason: format!(
                        "first-party trial `{}` ({}/{}) failed action witness verification (forced_dispatch_ok={}, contradicted={}, tool_failed={})",
                        trial.key.attempt_id,
                        trial.family,
                        trial.key.arm,
                        verdict.forced_dispatch_contract_ok,
                        verdict.totals.reported_success_contradicted_by_site,
                        verdict.totals.tool_failed
                    ),
                });
            }
        }
        let w8_rung2_inconclusive_publishable = validate_w8_trial_for_publish(trial, first_party)?;
        if first_party
            && ((!trial.oracle_ok && !w8_rung2_inconclusive_publishable)
                || trial.false_success_count > 0
                || !trial.witness_eligibility.is_eligible()
                || trial.surviving_children > 0)
        {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "first-party trial `{}` ({}/{}) failed product correctness verification (oracle_ok={}, false_success={}, witness_eligible={}, surviving_children={})",
                    trial.key.attempt_id,
                    trial.family,
                    trial.key.arm,
                    trial.oracle_ok,
                    trial.false_success_count,
                    trial.witness_eligibility.is_eligible(),
                    trial.surviving_children
                ),
            });
        }
        // Trials with `!trial.same_work_ok` (while host/network/oracle invalidation is
        // still `Valid` and first-party oracle/correctness checks pass) flow into
        // unconditional completion-rate (with Wilson 95% CI) and Lachin ordinal
        // worst-rank Standing views (#4731); rival-only failures become ineligible
        // without aborting publication (#4791).
        trial_blocks_by_cell
            .entry((
                trial.family.as_str(),
                trial.lifecycle,
                trial.key.workload_digest.as_str(),
                trial.key.workload_size,
                trial.key.compile_axis,
                trial.key.guarantee_axis,
                trial.key.settings_profile.as_deref(),
                trial.key.allocator.as_deref(),
                trial.key.concurrency,
                trial.key.arm.as_str(),
            ))
            .or_default()
            .insert(trial.key.block);
    }
    Ok(trial_blocks_by_cell)
}

fn validate_w8_trial_wording_for_publish(trial: &Layer3TrialRecord) -> Result<(), PublishError> {
    let context = format!(
        "{} ({}/{})",
        trial.key.attempt_id, trial.family, trial.key.arm
    );
    if let Some(w8) = trial.antibot_w8.as_ref() {
        if let Some(violation) = crate::antibot_w8::validate_w8_trial_wording(
            w8,
            trial.failed_reason.as_deref(),
            &context,
        )
        .into_iter()
        .next()
        {
            return Err(PublishError::Adr0150WordingViolation {
                family: violation.family,
                matched: violation.matched,
                location: violation.location,
            });
        }
    } else if crate::antibot_w8::is_w8_scenario(&trial.family)
        && let Some(reason) = trial.failed_reason.as_deref()
        && let Some(violation) =
            crate::antibot_w8::validate_adr0150_wording(reason, &format!("{context}:failed_reason"))
                .into_iter()
                .next()
    {
        return Err(PublishError::Adr0150WordingViolation {
            family: violation.family,
            matched: violation.matched,
            location: violation.location,
        });
    }
    Ok(())
}

fn validate_w8_trial_for_publish(
    trial: &Layer3TrialRecord,
    first_party: bool,
) -> Result<bool, PublishError> {
    validate_w8_trial_wording_for_publish(trial)?;
    let Some(w8) = trial.antibot_w8.as_ref() else {
        return Ok(false);
    };
    let w8_invariants_ok = !trial.timed_out
        && w8.rung1_verified == w8.rung1_total
        && w8.tasks_inconclusive == w8.rung2_inconclusive
        && w8.tasks_refuted == 0
        && trial.same_work_ok
        && trial.false_success_count == 0
        && trial.witness_eligibility.is_eligible()
        && trial.surviving_children == 0;
    // Enforce W8 invariants unconditionally on every first-party W8 trial AND
    // on any W8 trial claiming `oracle_ok = true`, so timed-out trials, partial
    // Rung 1 verification, or refuted W8 tasks can never slip past publication.
    if (first_party || trial.oracle_ok) && !w8_invariants_ok {
        return Err(PublishError::FailedSameWork {
            reason: format!(
                "W8 trial `{}` ({}/{}) failed W8 publish verification (timed_out={}, oracle_ok={}, same_work_ok={}, rung1={}/{}, tasks_refuted={}, tasks_inconclusive={}, rung2_inconclusive={}, false_success={}, surviving_children={})",
                trial.key.attempt_id,
                trial.family,
                trial.key.arm,
                trial.timed_out,
                trial.oracle_ok,
                trial.same_work_ok,
                w8.rung1_verified,
                w8.rung1_total,
                w8.tasks_refuted,
                w8.tasks_inconclusive,
                w8.rung2_inconclusive,
                trial.false_success_count,
                trial.surviving_children
            ),
        });
    }
    Ok(w8_invariants_ok && w8.rung2_inconclusive > 0)
}

fn validate_view_cells(
    views: &[CellThreePlusOneViews],
    trial_blocks_by_cell: &BTreeMap<CellBlockKey<'_>, BTreeSet<u32>>,
    min_blocks: usize,
) -> Result<(), PublishError> {
    for cell in views {
        if !cell.invalidation.is_valid() {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "cell `{}/{}` is invalidated: {}",
                    cell.family,
                    cell.arm,
                    cell.invalidation.label()
                ),
            });
        }
        let cell_label = format!(
            "{}/{}/{}/{}/c{}",
            cell.family,
            cell.arm,
            cell.compile_axis.label(),
            cell.guarantee_axis.label(),
            cell.concurrency
        );
        if cell.blocks_total < min_blocks {
            return Err(PublishError::InsufficientTrials {
                cell: cell_label,
                found_blocks: cell.blocks_total,
                required_blocks: min_blocks,
            });
        }
        let observed_blocks = trial_blocks_by_cell
            .get(&(
                cell.family.as_str(),
                cell.lifecycle,
                cell.workload_digest.as_str(),
                cell.workload_size,
                cell.compile_axis,
                cell.guarantee_axis,
                cell.settings_profile.as_deref(),
                cell.allocator.as_deref(),
                cell.concurrency,
                cell.arm.as_str(),
            ))
            .map_or(0, BTreeSet::len);
        if observed_blocks < min_blocks {
            return Err(PublishError::InsufficientTrials {
                cell: cell_label,
                found_blocks: observed_blocks,
                required_blocks: min_blocks,
            });
        }
    }
    Ok(())
}

fn validate_named_machine(host: &HostIdentity) -> Result<(), PublishError> {
    let missing = host.missing_named_machine_fields();
    if !missing.is_empty() {
        return Err(PublishError::UnnamedMachine {
            missing_fields: missing,
        });
    }
    Ok(())
}

struct VerifiedArmInfo {
    version: String,
    config_digest: String,
    manifest_path: Option<String>,
    licenses_path: Option<String>,
}

struct ResolvedCommitArm {
    competitor_dir: String,
    manifest_rel: String,
    manifest_text: String,
    licenses_rel: Option<String>,
}

#[derive(Deserialize)]
struct MinimalCompetitorManifest {
    version: String,
    #[serde(default)]
    lockfile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MinimalLicensesFile {
    #[serde(default)]
    package: Vec<MinimalLicenseException>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MinimalLicenseException {
    ecosystem: String,
    name: String,
    version: String,
    license: String,
    reason: String,
}

fn validate_licenses_toml(rel_path: &str, raw: &str) -> Result<(), PublishError> {
    let parsed: MinimalLicensesFile =
        toml::from_str(raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{rel_path}`: {err}"),
        })?;
    for (idx, pkg) in parsed.package.iter().enumerate() {
        if pkg.ecosystem.trim().is_empty()
            || pkg.name.trim().is_empty()
            || pkg.version.trim().is_empty()
            || pkg.license.trim().is_empty()
            || pkg.reason.trim().is_empty()
        {
            return Err(PublishError::InvalidRunData {
                reason: format!(
                    "`{rel_path}` package entry #{idx} has an empty required field (ecosystem/name/version/license/reason)"
                ),
            });
        }
    }
    Ok(())
}

fn resolve_arm_at_commit(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    git: &dyn GitInspector,
) -> Result<Option<ResolvedCommitArm>, PublishError> {
    for slug in competitor_dir_candidates(arm) {
        let manifest_rel = format!("goodfetch-bench/competitors/{slug}/{COMPETITOR_MANIFEST_FILE}");
        if let Some(manifest_text) = git.file_at_commit(repo_root, commit, &manifest_rel)? {
            let licenses_rel_candidate =
                format!("goodfetch-bench/competitors/{slug}/{COMPETITOR_LICENSES_FILE}");
            let licenses_rel = if let Some(licenses_text) =
                git.file_at_commit(repo_root, commit, &licenses_rel_candidate)?
            {
                validate_licenses_toml(&licenses_rel_candidate, &licenses_text)?;
                Some(licenses_rel_candidate)
            } else {
                None
            };
            return Ok(Some(ResolvedCommitArm {
                competitor_dir: slug,
                manifest_rel,
                manifest_text,
                licenses_rel,
            }));
        }
    }
    Ok(None)
}

fn verify_competitor_locks_and_digests(
    repo_root: &Path,
    commit: &str,
    host: &HostIdentity,
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
    trials: &[Layer3TrialRecord],
    git: &dyn GitInspector,
) -> Result<BTreeMap<String, VerifiedArmInfo>, PublishError> {
    let mut arms: BTreeSet<String> = BTreeSet::new();
    for cell in views {
        arms.insert(cell.arm.clone());
    }
    for standing in standings {
        arms.insert(standing.candidate_arm.clone());
        arms.insert(standing.rival_arm.clone());
    }

    let mut trial_versions_by_arm: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for trial in trials.iter().filter(|t| t.is_active()) {
        trial_versions_by_arm
            .entry(trial.key.arm.clone())
            .or_default()
            .insert(trial.key.product_version.clone());
    }

    let mut result = BTreeMap::new();
    for arm in arms {
        let host_version = host.pinned_version(&arm);
        let trial_versions = trial_versions_by_arm.get(&arm);

        let info = if is_first_party_arm(&arm) {
            let version = host_version
                .map(str::to_owned)
                .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
                .unwrap_or_else(|| "0.0.0".to_owned());
            verify_first_party_arm(repo_root, commit, &arm, version, git)?
        } else {
            verify_external_competitor_arm(repo_root, commit, &arm, host, trial_versions, git)?
        };
        result.insert(arm, info);
    }

    Ok(result)
}

fn verify_first_party_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    run_version: String,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let (config_digest, manifest_path, licenses_path) =
        if let Some(resolved) = resolve_arm_at_commit(repo_root, commit, arm, git)? {
            let digest = compute_commit_config_digest(
                repo_root,
                commit,
                &resolved.competitor_dir,
                &resolved.manifest_text,
                git,
            )?;
            (digest, Some(resolved.manifest_rel), resolved.licenses_rel)
        } else {
            (sha256_prefixed(arm.as_bytes()), None, None)
        };
    Ok(VerifiedArmInfo {
        version: if run_version.is_empty() {
            "0.0.0".to_owned()
        } else {
            run_version
        },
        config_digest,
        manifest_path,
        licenses_path,
    })
}

/// Lexically normalizes a repository-relative Git path (collapsing `.` and
/// `..` segments), failing closed on absolute paths, backslashes, empty
/// results, or `..` traversals that escape above the repository root.
///
/// # Errors
///
/// Returns [`PublishError::InvalidRunData`] when `raw` is empty, starts with a
/// path separator, contains backslashes, or escapes above the repository root.
pub fn normalize_git_rel_path(raw: &str) -> Result<String, PublishError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PublishError::InvalidRunData {
            reason: "repository-relative git path must not be empty".to_owned(),
        });
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') {
        return Err(PublishError::InvalidRunData {
            reason: format!(
                "repository-relative git path `{raw}` must be relative and use `/` separators"
            ),
        });
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(PublishError::InvalidRunData {
                        reason: format!(
                            "repository-relative git path `{raw}` escapes above repository root"
                        ),
                    });
                }
            }
            normal => parts.push(normal),
        }
    }
    if parts.is_empty() {
        return Err(PublishError::InvalidRunData {
            reason: format!("repository-relative git path `{raw}` resolves to repository root"),
        });
    }
    Ok(parts.join("/"))
}

#[expect(
    clippy::too_many_lines,
    reason = "external competitor arm verification checks manifest, host/trial version pins, lockfile pin, licenses.toml, and config digest cohesively"
)]
fn verify_external_competitor_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    host: &HostIdentity,
    trial_versions: Option<&BTreeSet<String>>,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let primary_candidate = competitor_dir_candidates(arm)
        .into_iter()
        .next()
        .unwrap_or_else(|| arm.to_owned());
    let fallback_manifest_rel =
        format!("goodfetch-bench/competitors/{primary_candidate}/{COMPETITOR_MANIFEST_FILE}");
    let display_run_ver = host
        .pinned_version(arm)
        .map(str::to_owned)
        .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
        .unwrap_or_default();

    let resolved = resolve_arm_at_commit(repo_root, commit, arm, git)?.ok_or_else(|| {
        PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: display_run_ver.clone(),
            locked_version: "<missing manifest>".to_owned(),
            lockfile: fallback_manifest_rel,
        }
    })?;
    let manifest: MinimalCompetitorManifest =
        toml::from_str(&resolved.manifest_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", resolved.manifest_rel),
        })?;

    let host_version = host
        .pinned_version(arm)
        .or_else(|| host.pinned_version(&resolved.competitor_dir));

    // Read lockfile upfront when declared so separated shared-manifest arms
    // (such as `stagehand` under `puppeteer-stagehand`) can verify their exact
    // package version directly against the committed lockfile.
    let lock_info: Option<(String, String, String)> = if let Some(lockfile_name) =
        manifest.lockfile.as_deref()
        && !lockfile_name.trim().is_empty()
        && lockfile_name != "stdlib"
        && !lockfile_name.contains("{workspace}")
    {
        let raw_lock_rel = format!(
            "goodfetch-bench/competitors/{}/{lockfile_name}",
            resolved.competitor_dir
        );
        let lock_rel = normalize_git_rel_path(&raw_lock_rel)?;
        let lock_text = git
            .file_at_commit(repo_root, commit, &lock_rel)?
            .ok_or_else(|| PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: manifest.version.clone(),
                locked_version: "<missing lockfile>".to_owned(),
                lockfile: lock_rel.clone(),
            })?;
        Some((lockfile_name.to_owned(), lock_rel, lock_text))
    } else {
        None
    };

    let arm_norm = arm.trim().to_ascii_lowercase();
    let is_shared_stagehand =
        arm_norm == "stagehand" && resolved.competitor_dir == "puppeteer-stagehand";

    // Validate host pinned_versions (if recorded) AND every active trial's product_version.
    let mut verified_versions: BTreeSet<String> = BTreeSet::new();
    let mut check_version = |ver: &str| -> Result<(), PublishError> {
        if ver == manifest.version {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        if is_shared_stagehand
            && let Some((lockfile_name, _, lock_text)) = lock_info.as_ref()
            && lockfile_pins_packages(
                &["@browserbasehq/stagehand", "stagehand"],
                lockfile_name,
                lock_text,
                ver,
            )
        {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: ver.to_owned(),
            locked_version: manifest.version.clone(),
            lockfile: resolved.manifest_rel.clone(),
        })
    };

    if let Some(ver) = host_version {
        check_version(ver)?;
    }
    if let Some(versions) = trial_versions {
        for ver in versions {
            check_version(ver)?;
        }
    }
    if verified_versions.is_empty() {
        return Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: "<missing>".to_owned(),
            locked_version: manifest.version,
            lockfile: resolved.manifest_rel,
        });
    }

    let resolved_version = verified_versions
        .iter()
        .find(|v| *v != &manifest.version)
        .or_else(|| verified_versions.iter().next())
        .cloned()
        .unwrap_or_else(|| manifest.version.clone());

    if let Some((lockfile_name, lock_rel, lock_text)) = lock_info.as_ref() {
        let packages = competitor_lock_packages(arm, &resolved.competitor_dir);
        if !lockfile_pins_packages(&packages, lockfile_name, lock_text, &resolved_version) {
            return Err(PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: resolved_version.clone(),
                locked_version: format!(
                    "<package `{arm}` at version `{resolved_version}` absent in lockfile>"
                ),
                lockfile: lock_rel.clone(),
            });
        }
    }

    let config_digest = compute_commit_config_digest(
        repo_root,
        commit,
        &resolved.competitor_dir,
        &resolved.manifest_text,
        git,
    )?;

    Ok(VerifiedArmInfo {
        version: resolved_version,
        config_digest,
        manifest_path: Some(resolved.manifest_rel),
        licenses_path: resolved.licenses_rel,
    })
}

fn compute_commit_config_digest(
    repo_root: &Path,
    commit: &str,
    competitor_dir: &str,
    manifest_text: &str,
    git: &dyn GitInspector,
) -> Result<String, PublishError> {
    let prefix = format!("goodfetch-bench/competitors/{competitor_dir}");
    let prefix_slash = format!("{prefix}/");
    let paths = git.list_dir_at_commit(repo_root, commit, &prefix)?;
    let mut files = BTreeMap::new();
    for full_rel in paths {
        let Some(rel) = full_rel.strip_prefix(&prefix_slash) else {
            continue;
        };
        if is_ignored_digest_path(rel) {
            continue;
        }
        if let Some(contents) = git.file_at_commit(repo_root, commit, &full_rel)? {
            files.insert(rel.to_owned(), contents.into_bytes());
        }
    }
    compute_config_digest_from_parts(manifest_text, &files)
}

fn competitor_lock_packages<'a>(arm: &'a str, resolved_dir: &'a str) -> Vec<&'a str> {
    match arm {
        "playwright" | "playwright-guard-off" => vec!["playwright", "playwright-core"],
        "puppeteer" | "puppeteer-guard-off" => vec!["puppeteer", "puppeteer-core"],
        "stagehand" | "stagehand-guard-off" if resolved_dir == "puppeteer-stagehand" => {
            vec![
                "@browserbasehq/stagehand",
                "stagehand",
                "puppeteer",
                "puppeteer-core",
            ]
        }
        "stagehand" | "stagehand-guard-off" => vec!["@browserbasehq/stagehand", "stagehand"],
        _ => match resolved_dir {
            "spider" => vec!["spider"],
            "crawlee-js" => vec![
                "@crawlee/cheerio",
                "@crawlee/playwright",
                "@crawlee/core",
                "crawlee",
            ],
            "crawlee-py" => vec!["crawlee"],
            "scrapy" => vec!["scrapy"],
            "playwright" => vec!["playwright", "playwright-core"],
            "puppeteer-stagehand" => {
                vec!["@browserbasehq/stagehand", "puppeteer", "puppeteer-core"]
            }
            "colly" => vec!["github.com/gocolly/colly/v2"],
            "playwright-mcp" => vec!["@playwright/mcp", "playwright-mcp"],
            "playwright-cli" => vec!["@playwright/cli", "playwright-cli"],
            other => vec![other],
        },
    }
}

fn lockfile_pins_packages(
    packages: &[&str],
    lockfile_name: &str,
    lockfile_contents: &str,
    version: &str,
) -> bool {
    let basename = lockfile_name.rsplit('/').next().unwrap_or(lockfile_name);
    match basename {
        "Cargo.lock" | "uv.lock" => toml_lock_pins_package(packages, lockfile_contents, version),
        "pnpm-lock.yaml" => pnpm_lock_pins_package(packages, lockfile_contents, version),
        "go.sum" | "go.mod" => go_lock_pins_package(packages, lockfile_contents, version),
        _ => {
            toml_lock_pins_package(packages, lockfile_contents, version)
                || pnpm_lock_pins_package(packages, lockfile_contents, version)
                || go_lock_pins_package(packages, lockfile_contents, version)
        }
    }
}

fn go_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let v_prefixed = if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    };
    lockfile_contents.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let (Some(module), Some(ver)) = (parts.next(), parts.next()) else {
            return false;
        };
        let clean_ver = ver.strip_suffix("/go.mod").unwrap_or(ver);
        packages.contains(&module) && (clean_ver == version || clean_ver == v_prefixed)
    })
}

fn toml_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let Ok(val) = toml::from_str::<toml::Value>(lockfile_contents) else {
        return false;
    };
    let Some(entries) = val.get("package").and_then(toml::Value::as_array) else {
        return false;
    };
    entries.iter().any(|entry| {
        let name = entry.get("name").and_then(toml::Value::as_str);
        let ver = entry.get("version").and_then(toml::Value::as_str);
        matches!((name, ver), (Some(n), Some(v)) if packages.contains(&n) && v == version)
    })
}

fn pnpm_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let lines: Vec<&str> = lockfile_contents.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        for pkg in packages {
            // Pattern 1: `'@crawlee/cheerio@3.18.2':` or `@crawlee/cheerio@3.18.2:` or `pkg@3.18.2(...)`
            let key_with_at = format!("{pkg}@{version}");
            if let Some(pos) = trimmed.find(&key_with_at) {
                let before_ok =
                    pos == 0 || matches!(trimmed.as_bytes()[pos - 1], b'\'' | b'"' | b'/' | b' ');
                let after_idx = pos + key_with_at.len();
                let after_ok = after_idx == trimmed.len()
                    || matches!(
                        trimmed.as_bytes()[after_idx],
                        b'\'' | b'"' | b':' | b'(' | b' ' | b'\t'
                    );
                if before_ok && after_ok {
                    return true;
                }
            }
            // Pattern 2: dependency key `pkg:` followed by `version: 3.18.2` (exact boundary).
            let key_colon = format!("{pkg}:");
            let quoted_colon = format!("'{pkg}':");
            if trimmed == key_colon || trimmed == quoted_colon {
                for next in lines.iter().skip(idx + 1).take(4) {
                    let next_trimmed = next.trim();
                    if let Some(rest) = next_trimmed.strip_prefix("version:") {
                        let candidate = rest.trim().trim_matches(|c| c == '\'' || c == '"');
                        let base = candidate.split('(').next().unwrap_or(candidate);
                        if base == version {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn collect_products_reached(
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
) -> Vec<String> {
    let mut products = BTreeSet::new();
    for cell in views {
        if let Some(name) =
            product_display_name(&cell.product).or_else(|| product_display_name(&cell.arm))
        {
            products.insert(name.to_owned());
        }
    }
    for standing in standings {
        if let Some(name) = product_display_name(&standing.candidate_arm) {
            products.insert(name.to_owned());
        }
    }
    products.into_iter().collect()
}

fn build_published_cells(
    views: &[CellThreePlusOneViews],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Vec<PublishedCellRow> {
    views
        .iter()
        .map(|cell| {
            let hold_status = arm_holds
                .get(&cell.arm)
                .copied()
                .unwrap_or(HoldStatus::Published);
            let product = product_display_name(&cell.product)
                .or_else(|| product_display_name(&cell.arm))
                .map_or_else(|| cell.product.clone(), str::to_owned);
            PublishedCellRow {
                campaign: cell.campaign.clone(),
                host_hard_hash: cell.host_hard_hash.clone(),
                family: cell.family.clone(),
                product,
                lifecycle: cell.lifecycle,
                workload_digest: cell.workload_digest.clone(),
                workload_size: cell.workload_size,
                compile_axis: cell.compile_axis,
                guarantee_axis: cell.guarantee_axis,
                settings_profile: cell.settings_profile.clone(),
                allocator: cell.allocator.clone(),
                concurrency: cell.concurrency,
                arm: cell.arm.clone(),
                hold_status,
                hold_label: hold_status.display_label(),
                views: (!hold_status.is_held()).then(|| cell.clone()),
                completion_ci95: (!hold_status.is_held())
                    .then(|| wilson_ci95(cell.blocks_completed, cell.blocks_total))
                    .flatten(),
            }
        })
        .collect()
}

fn build_published_standings(
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Vec<PublishedStandingRow> {
    standings
        .iter()
        .map(|st| {
            let hold_status = arm_holds
                .get(&st.rival_arm)
                .copied()
                .unwrap_or(HoldStatus::Published);
            let product = product_display_name(&st.candidate_arm)
                .unwrap_or(&st.candidate_arm)
                .to_owned();
            PublishedStandingRow {
                product,
                family: st.family.clone(),
                lifecycle: st.lifecycle,
                workload_digest: st.workload_digest.clone(),
                workload_size: st.workload_size,
                compile_axis: st.compile_axis,
                guarantee_axis: st.guarantee_axis,
                settings_profile: st.settings_profile.clone(),
                host_hard_hash: st.host_hard_hash.clone(),
                concurrency: st.concurrency,
                candidate_arm: st.candidate_arm.clone(),
                rival_arm: st.rival_arm.clone(),
                candidate_allocator: st.candidate_allocator.clone(),
                rival_allocator: st.rival_allocator.clone(),
                candidate_build: st.candidate_build.clone(),
                rival_build: st.rival_build.clone(),
                hold_status,
                hold_label: hold_status.display_label(),
                standing: (!hold_status.is_held()).then(|| st.clone()),
                ordinal_worst_rank_applied: (!hold_status.is_held()).then_some(
                    st.candidate_blocks_ok < st.blocks_total
                        || st.rival_blocks_ok < st.blocks_total,
                ),
            }
        })
        .collect()
}

fn published_claim_matches_standing(claim: &PublishedClaim, st: &StandingComparison) -> bool {
    let product = product_display_name(&st.candidate_arm).unwrap_or(&st.candidate_arm);
    let arm_ok = claim.candidate_arm.is_empty() || claim.candidate_arm == st.candidate_arm;
    let concurrency_ok = claim.concurrency == 0 || claim.concurrency == st.concurrency;
    let id_ok = st
        .claim_id
        .as_deref()
        .is_none_or(|st_id| claim.id.is_empty() || claim.id == st_id);
    st.family == claim.family
        && st.rival_arm == claim.comparator
        && st.primary_metric == claim.metric
        && product == claim.product
        && arm_ok
        && st.compile_axis == claim.compile_axis
        && st.guarantee_axis == claim.guarantee_axis
        && concurrency_ok
        && claim.lifecycle.is_none_or(|lc| st.lifecycle == lc)
        && claim
            .workload_digest
            .as_deref()
            .is_none_or(|d| st.workload_digest == d)
        && claim
            .workload_size
            .is_none_or(|sz| st.workload_size == Some(sz))
        && claim
            .settings_profile
            .as_deref()
            .is_none_or(|sp| st.settings_profile.as_deref() == Some(sp))
        && claim
            .host_hard_hash
            .as_deref()
            .is_none_or(|h| st.host_hard_hash == h)
        && claim
            .candidate_allocator
            .as_deref()
            .is_none_or(|a| st.candidate_allocator.as_deref() == Some(a))
        && claim
            .rival_allocator
            .as_deref()
            .is_none_or(|a| st.rival_allocator.as_deref() == Some(a))
        && claim
            .candidate_build
            .as_deref()
            .is_none_or(|b| st.candidate_build.as_deref() == Some(b))
        && claim
            .rival_build
            .as_deref()
            .is_none_or(|b| st.rival_build.as_deref() == Some(b))
        && id_ok
}

fn published_claim_from_standing(
    st: &StandingComparison,
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> PublishedClaim {
    let hold_status = arm_holds
        .get(&st.rival_arm)
        .copied()
        .unwrap_or(HoldStatus::Published);
    let product = product_display_name(&st.candidate_arm)
        .unwrap_or(&st.candidate_arm)
        .to_owned();
    let id = st.claim_id.clone().unwrap_or_else(|| {
        format!(
            "{}-vs-{}-{}-{}-{}-c{}",
            st.candidate_arm,
            st.rival_arm,
            st.family,
            st.compile_axis.label(),
            st.guarantee_axis.label(),
            st.concurrency
        )
    });
    PublishedClaim {
        id,
        product,
        candidate_arm: st.candidate_arm.clone(),
        family: st.family.clone(),
        compile_axis: st.compile_axis,
        guarantee_axis: st.guarantee_axis,
        concurrency: st.concurrency,
        lifecycle: Some(st.lifecycle),
        workload_digest: Some(st.workload_digest.clone()),
        workload_size: st.workload_size,
        settings_profile: st.settings_profile.clone(),
        host_hard_hash: Some(st.host_hard_hash.clone()),
        candidate_allocator: st.candidate_allocator.clone(),
        rival_allocator: st.rival_allocator.clone(),
        candidate_build: st.candidate_build.clone(),
        rival_build: st.rival_build.clone(),
        metric: st.primary_metric,
        comparator: st.rival_arm.clone(),
        direction: if st.primary_metric.higher_is_better() {
            ClaimDirection::HigherIsBetter
        } else {
            ClaimDirection::LowerIsBetter
        },
        minimum_effect_delta: st.rope_delta,
        margin_convention: st.margin_convention,
        verdict: (!hold_status.is_held()).then_some(st.verdict),
        hold_status,
    }
}

fn build_published_claims(
    run_dir: &Path,
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Result<Vec<PublishedClaim>, PublishError> {
    let claims_path = run_dir.join("claims.json");
    if claims_path.is_file() {
        let raw = std::fs::read_to_string(&claims_path).map_err(|source| PublishError::Io {
            path: claims_path.clone(),
            source,
        })?;
        let loaded: Vec<PublishedClaim> =
            serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
                reason: format!("parsing `{}`: {err}", claims_path.display()),
            })?;
        // Every entry in claims.json must uniquely resolve to a predeclared
        // standing recomputed from raw trials (rejecting undeclared or
        // ambiguous entries and never trusting pre-baked verdicts; #4787).
        let mut matched_indices: BTreeSet<usize> = BTreeSet::new();
        for claim in &loaded {
            let matches: Vec<usize> = standings
                .iter()
                .enumerate()
                .filter(|(_, st)| published_claim_matches_standing(claim, st))
                .map(|(idx, _)| idx)
                .collect();
            match matches.as_slice() {
                [idx] => {
                    if !matched_indices.insert(*idx) {
                        return Err(PublishError::InvalidClaimsEvidence {
                            reason: format!(
                                "claims.json contains duplicate entry matching claim `{}`",
                                claim.id
                            ),
                        });
                    }
                }
                [] => {
                    return Err(PublishError::InvalidClaimsEvidence {
                        reason: format!(
                            "claims.json declares claim `{}` ({}/{} vs {}) absent from predeclared claims manifest",
                            claim.id, claim.product, claim.family, claim.comparator
                        ),
                    });
                }
                _ => {
                    return Err(PublishError::InvalidClaimsEvidence {
                        reason: format!(
                            "claims.json entry `{}` ambiguously matches {} recomputed standings; full claim identity is required",
                            claim.id,
                            matches.len()
                        ),
                    });
                }
            }
        }
        if matched_indices.len() != standings.len() {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!(
                    "claims.json covers {} of {} predeclared standings; every planned claim must be accounted for",
                    matched_indices.len(),
                    standings.len()
                ),
            });
        }
    }

    Ok(standings
        .iter()
        .map(|st| published_claim_from_standing(st, arm_holds))
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ConclusionScopeKey {
    family: String,
    host_hard_hash: String,
    lifecycle: LifecycleKind,
    workload_digest: String,
    workload_size: Option<u64>,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    settings_profile: Option<String>,
    concurrency: u32,
}

impl ConclusionScopeKey {
    fn from_standing(st: &StandingComparison) -> Self {
        Self {
            family: st.family.clone(),
            host_hard_hash: st.host_hard_hash.clone(),
            lifecycle: st.lifecycle,
            workload_digest: st.workload_digest.clone(),
            workload_size: st.workload_size,
            compile_axis: st.compile_axis,
            guarantee_axis: st.guarantee_axis,
            settings_profile: st.settings_profile.clone(),
            concurrency: st.concurrency,
        }
    }

    fn from_cell(cell: &CellThreePlusOneViews) -> Self {
        Self {
            family: cell.family.clone(),
            host_hard_hash: cell.host_hard_hash.clone(),
            lifecycle: cell.lifecycle,
            workload_digest: cell.workload_digest.clone(),
            workload_size: cell.workload_size,
            compile_axis: cell.compile_axis,
            guarantee_axis: cell.guarantee_axis,
            settings_profile: cell.settings_profile.clone(),
            concurrency: cell.concurrency,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CellEligibilityKey {
    family: String,
    host_hard_hash: String,
    lifecycle: LifecycleKind,
    workload_digest: String,
    workload_size: Option<u64>,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    settings_profile: Option<String>,
    concurrency: u32,
    network_profile: crate::types::NetworkLatencyProfile,
    arm: String,
    allocator: Option<String>,
}

impl CellEligibilityKey {
    fn from_trial(trial: &Layer3TrialRecord) -> Self {
        Self {
            family: trial.family.clone(),
            host_hard_hash: trial.key.host_id.clone(),
            lifecycle: trial.lifecycle,
            workload_digest: trial.key.workload_digest.clone(),
            workload_size: trial.key.workload_size,
            compile_axis: trial.key.compile_axis,
            guarantee_axis: trial.key.guarantee_axis,
            settings_profile: trial.key.settings_profile.clone(),
            concurrency: trial.key.concurrency,
            network_profile: trial.network_profile,
            arm: trial.key.arm.clone(),
            allocator: trial.key.allocator.clone(),
        }
    }

    fn from_cell(cell: &CellThreePlusOneViews) -> Self {
        Self {
            family: cell.family.clone(),
            host_hard_hash: cell.host_hard_hash.clone(),
            lifecycle: cell.lifecycle,
            workload_digest: cell.workload_digest.clone(),
            workload_size: cell.workload_size,
            compile_axis: cell.compile_axis,
            guarantee_axis: cell.guarantee_axis,
            settings_profile: cell.settings_profile.clone(),
            concurrency: cell.concurrency,
            network_profile: cell.network_profile,
            arm: cell.arm.clone(),
            allocator: cell.allocator.clone(),
        }
    }
}

fn collect_ineligible_rival_cells(trials: &[Layer3TrialRecord]) -> BTreeSet<CellEligibilityKey> {
    let mut ineligible = BTreeSet::new();
    for trial in trials {
        if !trial.is_active()
            || trial.is_descriptive_site_ledger()
            || is_first_party_arm(&trial.key.arm)
            || trial.key.arm.ends_with("@previous")
        {
            continue;
        }
        let action_failed = trial.action_witness.as_ref().is_some_and(|v| {
            !v.forced_dispatch_contract_ok
                || v.totals.reported_success_contradicted_by_site > 0
                || v.totals.tool_failed > 0
        });
        let correctness_failed = !trial.oracle_ok
            || trial.false_success_count > 0
            || !trial.witness_eligibility.is_eligible()
            || trial.surviving_children > 0
            || action_failed;
        if correctness_failed {
            ineligible.insert(CellEligibilityKey::from_trial(trial));
        }
    }
    ineligible
}

fn arm_variant_label(arm: &str, allocator: Option<&str>) -> String {
    match allocator.map(str::trim).filter(|a| !a.is_empty()) {
        Some(alloc) => format!("{arm}[{alloc}]"),
        None => arm.to_owned(),
    }
}

fn is_recovery_excluded(excluded_tools: &[ExcludedRecoveryTool], arm: &str, family: &str) -> bool {
    excluded_tools
        .iter()
        .any(|excl| excl.arm == arm && excl.family == family)
}

fn cell_metric_value(cell: &CellThreePlusOneViews, metric: PrimaryMetric) -> Option<f64> {
    let val = match metric {
        PrimaryMetric::ThroughputVerifiedPerSec => Some(cell.view1_raw.throughput_verified_per_sec),
        PrimaryMetric::WallMsPerVerified => cell.view2_per_verified.wall_ms_per_verified,
        PrimaryMetric::ComputeDensityUsdPer1k => {
            cell.view4_compute_density.usd_per_1k_verified.as_usd()
        }
        PrimaryMetric::DedicatedUsdPer1k => cell.view3_dedicated_host.usd_per_1k_verified.as_usd(),
        PrimaryMetric::PeakMemoryBytes => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "byte counts fit well within f64 for ranking comparison"
            )]
            let pss = match cell.view2_per_verified.peak_sum_pss_bytes {
                Metric::Measured(b) => Some(b as f64),
                _ => None,
            };
            pss
        }
    };
    val.filter(|v| v.is_finite() && *v > 0.0)
}

fn build_best_rival_conclusions(
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
    excluded_tools: &[ExcludedRecoveryTool],
    ineligible_rival_cells: &BTreeSet<CellEligibilityKey>,
) -> Vec<BestRivalConclusion> {
    let mut metrics_by_scope: BTreeMap<ConclusionScopeKey, BTreeSet<PrimaryMetric>> =
        BTreeMap::new();
    for st in standings {
        if st.rival_arm.ends_with("@previous") {
            continue;
        }
        let scope = ConclusionScopeKey::from_standing(st);
        metrics_by_scope
            .entry(scope)
            .or_default()
            .insert(st.primary_metric);
    }

    let mut rival_cells_by_scope: BTreeMap<
        ConclusionScopeKey,
        BTreeMap<crate::types::NetworkLatencyProfile, Vec<&CellThreePlusOneViews>>,
    > = BTreeMap::new();
    for cell in views {
        if is_first_party_arm(&cell.arm) || cell.arm.ends_with("@previous") {
            continue;
        }
        let scope = ConclusionScopeKey::from_cell(cell);
        rival_cells_by_scope
            .entry(scope)
            .or_default()
            .entry(cell.network_profile)
            .or_default()
            .push(cell);
    }

    let mut out = Vec::new();
    for (scope, metrics) in metrics_by_scope {
        let Some(by_network) = rival_cells_by_scope.get(&scope) else {
            continue;
        };
        for (&network_profile, rival_cells) in by_network {
            let held_arms: Vec<String> = rival_cells
                .iter()
                .filter(|cell| arm_holds.get(&cell.arm).is_some_and(|h| h.is_held()))
                .map(|cell| cell.arm.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for &primary_metric in &metrics {
                out.push(evaluate_best_rival_for_scope(
                    &scope,
                    network_profile,
                    primary_metric,
                    rival_cells,
                    &held_arms,
                    excluded_tools,
                    ineligible_rival_cells,
                ));
            }
        }
    }
    out
}

#[expect(
    clippy::too_many_lines,
    reason = "best-rival scope evaluator keeps hold deferral, feasibility filtering, missing-price unavailability, and completion-ordered ranking cohesive"
)]
fn evaluate_best_rival_for_scope(
    scope: &ConclusionScopeKey,
    network_profile: crate::types::NetworkLatencyProfile,
    primary_metric: PrimaryMetric,
    rival_cells: &[&CellThreePlusOneViews],
    held_arms: &[String],
    excluded_tools: &[ExcludedRecoveryTool],
    ineligible_rival_cells: &BTreeSet<CellEligibilityKey>,
) -> BestRivalConclusion {
    if !held_arms.is_empty() {
        let reason = format!(
            "deferred best-rival conclusion for `{}` ({}) while rival(s) {} remain under 14-day maintainer review",
            scope.family,
            primary_metric.label(),
            held_arms.join(", ")
        );
        return BestRivalConclusion {
            family: scope.family.clone(),
            host_hard_hash: scope.host_hard_hash.clone(),
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest.clone(),
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile.clone(),
            concurrency: scope.concurrency,
            network_profile,
            primary_metric,
            status: DependentConclusionStatus::Deferred {
                held_arms: held_arms.to_vec(),
                reason,
            },
            best_rival_arm: None,
            best_rival_allocator: None,
            best_rival_value: None,
            eligible_rivals: Vec::new(),
            ineligible_rivals: Vec::new(),
        };
    }

    let mut eligible: Vec<(String, Option<String>, usize, usize, f64)> = Vec::new();
    let mut ineligible: BTreeSet<String> = BTreeSet::new();
    let mut feasible_missing_price = false;
    let mut any_verified_delivery = false;
    for &cell in rival_cells {
        if cell.view1_raw.verified_results > 0 {
            any_verified_delivery = true;
        }
        let label = arm_variant_label(&cell.arm, cell.allocator.as_deref());
        let is_feasible = cell.invalidation.is_valid()
            && cell.feasibility == FeasibilityStatus::MeetsFloor
            && cell.view1_raw.verified_results > 0
            && cell.view1_raw.false_success_count == 0
            && !is_recovery_excluded(excluded_tools, &cell.arm, &cell.family)
            && !ineligible_rival_cells.contains(&CellEligibilityKey::from_cell(cell));
        if !is_feasible {
            ineligible.insert(label);
            continue;
        }
        if let Some(val) = cell_metric_value(cell, primary_metric) {
            eligible.push((
                label,
                cell.allocator.clone(),
                cell.blocks_completed,
                cell.blocks_total,
                val,
            ));
        } else {
            if matches!(
                primary_metric,
                PrimaryMetric::ComputeDensityUsdPer1k | PrimaryMetric::DedicatedUsdPer1k
            ) {
                feasible_missing_price = true;
            }
            ineligible.insert(label);
        }
    }

    if matches!(
        primary_metric,
        PrimaryMetric::ComputeDensityUsdPer1k | PrimaryMetric::DedicatedUsdPer1k
    ) && (feasible_missing_price || !any_verified_delivery)
    {
        let reason = if any_verified_delivery {
            format!(
                "best-rival rank unavailable for `{}` ({}): missing required compute Price table unit rate",
                scope.family,
                primary_metric.label()
            )
        } else {
            format!(
                "best-rival rank unavailable for `{}` ({}): zero verified deliveries",
                scope.family,
                primary_metric.label()
            )
        };
        return BestRivalConclusion {
            family: scope.family.clone(),
            host_hard_hash: scope.host_hard_hash.clone(),
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest.clone(),
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile.clone(),
            concurrency: scope.concurrency,
            network_profile,
            primary_metric,
            status: DependentConclusionStatus::Unavailable { reason },
            best_rival_arm: None,
            best_rival_allocator: None,
            best_rival_value: None,
            eligible_rivals: Vec::new(),
            ineligible_rivals: ineligible.into_iter().collect(),
        };
    }

    let higher = primary_metric.higher_is_better();
    // Enforce ADR 0025 (#4674): a faster arm with worse completion (e.g. 98/100)
    // cannot outrank a rival with strictly higher verified completion (e.g. 99/100).
    eligible.sort_by(|a, b| {
        let completion_ord = (b.2 as u128 * a.3 as u128).cmp(&(a.2 as u128 * b.3 as u128));
        let metric_ord = if higher {
            b.4.total_cmp(&a.4)
        } else {
            a.4.total_cmp(&b.4)
        };
        completion_ord.then(metric_ord).then_with(|| a.0.cmp(&b.0))
    });
    let (best_rival_arm, best_rival_allocator, best_rival_value) = eligible
        .first()
        .map_or((None, None, None), |(label, alloc, _, _, val)| {
            (Some(label.clone()), alloc.clone(), Some(*val))
        });
    BestRivalConclusion {
        family: scope.family.clone(),
        host_hard_hash: scope.host_hard_hash.clone(),
        lifecycle: scope.lifecycle,
        workload_digest: scope.workload_digest.clone(),
        workload_size: scope.workload_size,
        compile_axis: scope.compile_axis,
        guarantee_axis: scope.guarantee_axis,
        settings_profile: scope.settings_profile.clone(),
        concurrency: scope.concurrency,
        network_profile,
        primary_metric,
        status: DependentConclusionStatus::Published,
        best_rival_arm,
        best_rival_allocator,
        best_rival_value,
        eligible_rivals: eligible
            .into_iter()
            .map(|(label, _, _, _, _)| label)
            .collect(),
        ineligible_rivals: ineligible.into_iter().collect(),
    }
}

fn build_published_trial_summary(
    trials: &[Layer3TrialRecord],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> PublishedTrialSummary {
    let active: Vec<&Layer3TrialRecord> = trials.iter().filter(|t| t.is_active()).collect();
    let mut published_trials = Vec::new();
    let mut held_competitors = BTreeMap::new();
    for trial in &active {
        let hold = arm_holds
            .get(&trial.key.arm)
            .copied()
            .unwrap_or(HoldStatus::Published);
        if hold.is_held() {
            held_competitors
                .entry(trial.key.arm.clone())
                .or_insert_with(|| hold.display_label());
        } else {
            published_trials.push((*trial).clone());
        }
    }
    PublishedTrialSummary {
        total_active_trials: active.len(),
        published_trials,
        held_competitors,
    }
}

fn stage_release_assets(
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
    let traces_dir = run_dir.join("traces");
    if traces_dir.is_dir() {
        for trace_path in sorted_files_in_dir(&traces_dir)? {
            let Some(file_name) = trace_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if file_mentions_held_arm(file_name, &held_arms) {
                continue;
            }
            let raw = std::fs::read_to_string(&trace_path).map_err(|source| PublishError::Io {
                path: trace_path.clone(),
                source,
            })?;
            let redacted = redact_trace_content(&raw);
            let asset_name = format!("trace-redacted-{file_name}");
            let out_path = staging_dir.join(&asset_name);
            write_text_file(&out_path, &redacted)?;
            assets.push(ReleaseAssetEntry {
                name: asset_name.clone(),
                kind: ReleaseAssetKind::RedactedTrace,
                sha256: sha256_prefixed(redacted.as_bytes()),
                bytes: u64::try_from(redacted.len()).unwrap_or(0),
                url: format!("{DEFAULT_RELEASE_DOWNLOAD_BASE}/{release_tag}/{asset_name}"),
                redacted: true,
            });
        }
    }

    // 3. Callgrind outputs under run_dir/callgrind/ (withholding any file named for a held arm).
    let callgrind_dir = run_dir.join("callgrind");
    if callgrind_dir.is_dir() {
        for cg_path in sorted_files_in_dir(&callgrind_dir)? {
            let Some(file_name) = cg_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if file_mentions_held_arm(file_name, &held_arms) {
                continue;
            }
            let raw = std::fs::read_to_string(&cg_path).map_err(|source| PublishError::Io {
                path: cg_path.clone(),
                source,
            })?;
            let redacted = redact_trace_content(&raw);
            let asset_name = format!("callgrind-{file_name}");
            let out_path = staging_dir.join(&asset_name);
            write_text_file(&out_path, &redacted)?;
            assets.push(ReleaseAssetEntry {
                name: asset_name.clone(),
                kind: ReleaseAssetKind::Callgrind,
                sha256: sha256_prefixed(redacted.as_bytes()),
                bytes: u64::try_from(redacted.len()).unwrap_or(0),
                url: format!("{DEFAULT_RELEASE_DOWNLOAD_BASE}/{release_tag}/{asset_name}"),
                redacted: true,
            });
        }
    }

    Ok(ReleaseAssetManifest {
        schema_version: RELEASE_ASSETS_SCHEMA_VERSION.to_owned(),
        release_tag: release_tag.to_owned(),
        published_date: publish_date,
        assets,
    })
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

fn render_compare_report_markdown(report: &PublishedCompareReport) -> String {
    let mut md = String::new();
    render_report_header(&mut md, report);
    if let Some(four_level) = &report.four_level {
        nutrition::render_four_level_markdown(&mut md, four_level);
    }
    render_report_cells_table(&mut md, &report.cells);
    render_report_standings_table(&mut md, &report.standings);
    render_report_dependent_conclusions(&mut md, report);
    if let Some(label) = &report.nutrition_label {
        nutrition::render_nutrition_label_markdown(&mut md, label);
    }
    if let Some(bundle) = &report.reproducibility_bundle {
        nutrition::render_acm_bundle_markdown(&mut md, bundle);
    }
    nutrition::render_crawl4ai_attribution_markdown(&mut md, report.crawl4ai_attribution.as_ref());
    render_report_assets_table(&mut md, &report.release_assets);
    md
}

fn render_report_header(md: &mut String, report: &PublishedCompareReport) {
    let title = report.version.as_deref().map_or_else(
        || format!("Comparison Report — Commit `{}`", report.commit),
        |v| format!("Comparison Report — Version `{v}`"),
    );
    let _ = writeln!(md, "# {title}\n");
    let _ = writeln!(md, "- **Date:** {}", report.published_date);
    let _ = writeln!(md, "- **Commit:** `{}`", report.commit);
    if let Some(version) = &report.version {
        let _ = writeln!(md, "- **Version:** `{version}`");
    }
    let products_str = if report.products.is_empty() {
        "Goodfetch Collie, Goodfetch Foxhound".to_owned()
    } else {
        report.products.join(", ")
    };
    let _ = writeln!(md, "- **Products:** {products_str}");
    let _ = writeln!(
        md,
        "- **Machine:** {} ({}, {}, {} logical CPUs)",
        report.host.soft.hardware,
        report.host.hard.cpu_model,
        report.host.hard.os,
        report.host.hard.logical_cpus
    );
    let _ = writeln!(
        md,
        "- **Rerun command:** `{}`",
        report.host.reproduction_command()
    );
    let _ = writeln!(
        md,
        "- **Margin convention:** `{}` — {}",
        report.margin_convention.label(),
        report.margin_convention.disclosure()
    );
    if report.redo_disclosure.total_redo_blocks == 0 {
        let _ = writeln!(md, "- **Interleaved --redo retries:** 0\n");
    } else {
        let _ = writeln!(
            md,
            "- **Interleaved --redo retries:** {} block(s) ({} redo trial(s), {} archived, max generation {})\n",
            report.redo_disclosure.total_redo_blocks,
            report.redo_disclosure.total_redo_trials,
            report.redo_disclosure.archived_trials,
            report.redo_disclosure.max_redo_generation
        );
        let _ = writeln!(md, "## Interleaved --redo disclosure\n");
        let _ = writeln!(md, "| Invalidation reason | Redone blocks |");
        let _ = writeln!(md, "|---|---:|");
        for (reason, count) in &report.redo_disclosure.reasons {
            let _ = writeln!(md, "| `{}` | {count} |", reason.label());
        }
        let _ = writeln!(md);
    }

    if let Some(correction) = &report.harness_correction {
        let _ = writeln!(md, "## Harness correction\n");
        let _ = writeln!(
            md,
            "This report was produced from a harness-only correction on **{}** ([commit/PR link]({})).",
            correction.date, correction.link
        );
        let _ = writeln!(
            md,
            "Product code matches version commit `{}`; changed harness files: `{}`.\n",
            correction.version_commit,
            correction.changed_files.join("`, `")
        );
    }
}

fn format_completion_with_ci(
    completed: usize,
    total: usize,
    rate: f64,
    ci95: Option<WilsonInterval>,
) -> String {
    let pct = rate * 100.0;
    match ci95 {
        Some(ci) => format!(
            "{pct:.1}% [{:.1}%, {:.1}%] ({completed}/{total})",
            ci.low * 100.0,
            ci.high * 100.0
        ),
        None => format!("{pct:.1}% ({completed}/{total})"),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "memory byte values formatted in MiB fit well within f64 display precision"
)]
fn format_memory_metric_mib(metric: &Metric<u64>) -> String {
    match metric {
        Metric::Measured(bytes) => format!("{:.1} MiB", *bytes as f64 / (1024.0 * 1024.0)),
        Metric::Partial { value, .. } => {
            format!("{:.1} MiB (partial)", *value as f64 / (1024.0 * 1024.0))
        }
        Metric::NotApplicable => "n/a".to_owned(),
        Metric::Unsupported => "unsupported".to_owned(),
        Metric::Denied => "denied".to_owned(),
        Metric::Missing(_) => "missing".to_owned(),
    }
}

fn format_feasibility_label(status: FeasibilityStatus) -> &'static str {
    match status {
        FeasibilityStatus::MeetsFloor => "meets >=95%",
        FeasibilityStatus::BelowFloor => "below 95%",
        FeasibilityStatus::Unavailable => "unavailable",
    }
}

fn format_size_label(size: Option<u64>) -> String {
    size.map_or_else(|| "—".to_owned(), |s| s.to_string())
}

fn render_report_cells_table(md: &mut String, cells: &[PublishedCellRow]) {
    let _ = writeln!(md, "## Results (whole run — ADR 0025 3+1 views)\n");
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Product / Arm | Axes | Settings | Allocator | Concurrency | Completion (Wilson 95% CI) | Feasibility | Raw verified/s | Verified | False successes | Wall ms/verified | Peak sum(PSS) | Cgroup peak | Dedicated $/1k | Compute $/1k | External $/1k | Status |"
    );
    let _ = writeln!(
        md,
        "|---|---|---|---:|---|---|---|---|---|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );
    for cell in cells {
        let size_col = format_size_label(cell.workload_size);
        let lifecycle_col = cell.lifecycle.label();
        let axes = format!(
            "{} x {}",
            cell.compile_axis.label(),
            cell.guarantee_axis.label()
        );
        let settings_col = cell.settings_profile.as_deref().unwrap_or("—");
        let alloc_col = cell.allocator.as_deref().unwrap_or("—");
        let label = if cell.product == cell.arm {
            cell.arm.clone()
        } else {
            format!("{} (`{}`)", cell.product, cell.arm)
        };
        if let Some(views) = &cell.views {
            let completion = format_completion_with_ci(
                views.blocks_completed,
                views.blocks_total,
                views.completion_rate,
                cell.completion_ci95,
            );
            let feasibility = format_feasibility_label(views.feasibility);
            let rate = format!("{:.2}", views.view1_raw.throughput_verified_per_sec);
            let wall_ms = views
                .view2_per_verified
                .wall_ms_per_verified
                .map_or_else(|| "n/a".to_owned(), |w| format!("{w:.3}"));
            let pss_col = format_memory_metric_mib(&views.view2_per_verified.peak_sum_pss_bytes);
            let cgroup_col = format_memory_metric_mib(&views.view2_per_verified.cgroup_peak_bytes);
            let dedicated_cost = views
                .view3_dedicated_host
                .usd_per_1k_verified
                .format_markdown();
            let comp_cost = views
                .view4_compute_density
                .usd_per_1k_verified
                .format_markdown();
            let ext_cost = if views.external_service_charges.applicable {
                views
                    .external_service_charges
                    .usd_per_1k_verified
                    .format_markdown()
            } else {
                "n/a".to_owned()
            };
            let _ = writeln!(
                md,
                "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                cell.family,
                cell.host_hard_hash,
                cell.workload_digest,
                size_col,
                lifecycle_col,
                label,
                axes,
                settings_col,
                alloc_col,
                cell.concurrency,
                completion,
                feasibility,
                rate,
                views.view1_raw.verified_results,
                views.view1_raw.false_success_count,
                wall_ms,
                pss_col,
                cgroup_col,
                dedicated_cost,
                comp_cost,
                ext_cost,
                cell.hold_label
            );
        } else {
            let _ = writeln!(
                md,
                "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} | — | — | — | — | — | — | — | — | — | — | — | {} |",
                cell.family,
                cell.host_hard_hash,
                cell.workload_digest,
                size_col,
                lifecycle_col,
                label,
                axes,
                settings_col,
                alloc_col,
                cell.concurrency,
                cell.hold_label
            );
        }
    }
}

fn render_report_standings_table(md: &mut String, standings: &[PublishedStandingRow]) {
    let _ = writeln!(md, "\n## Standings and verdicts\n");
    let _ = writeln!(
        md,
        "| Product | Family | Host | Workload digest | Size | Lifecycle | Rival | Axes | Settings | Concurrency | Builds / Allocators | Metric | Completion (Wilson 95% CI) | Verdict / Review Status |"
    );
    let _ = writeln!(
        md,
        "|---|---|---|---|---:|---|---|---|---|---:|---|---|---|---|"
    );
    for st in standings {
        let size_col = format_size_label(st.workload_size);
        let lifecycle_col = st.lifecycle.label();
        let axes = format!(
            "{} x {}",
            st.compile_axis.label(),
            st.guarantee_axis.label()
        );
        let settings_col = st.settings_profile.as_deref().unwrap_or("—");
        let cand_desc = format!(
            "{}/{}",
            st.candidate_build.as_deref().unwrap_or("—"),
            st.candidate_allocator.as_deref().unwrap_or("—")
        );
        let rival_desc = format!(
            "{}/{}",
            st.rival_build.as_deref().unwrap_or("—"),
            st.rival_allocator.as_deref().unwrap_or("—")
        );
        let builds_col = format!("{cand_desc} vs {rival_desc}");
        if let Some(comp) = &st.standing {
            let cand_completion = format_completion_with_ci(
                comp.candidate_blocks_ok,
                comp.blocks_total,
                comp.candidate_completion_rate,
                comp.candidate_completion_ci95,
            );
            let rival_completion = format_completion_with_ci(
                comp.rival_blocks_ok,
                comp.blocks_total,
                comp.rival_completion_rate,
                comp.rival_completion_ci95,
            );
            let completion_cell = format!("cand: {cand_completion}; rival: {rival_completion}");
            let base_verdict = format!("{:?}", comp.verdict).to_ascii_lowercase();
            let verdict_str = if st.ordinal_worst_rank_applied == Some(true) {
                format!("{base_verdict} (ordinal worst-rank)")
            } else {
                base_verdict
            };
            let _ = writeln!(
                md,
                "| {} | {} | `{}` | `{}` | {} | {} | `{}` | {} | {} | {} | {} | `{}` | {} | {} |",
                st.product,
                st.family,
                st.host_hard_hash,
                st.workload_digest,
                size_col,
                lifecycle_col,
                st.rival_arm,
                axes,
                settings_col,
                st.concurrency,
                builds_col,
                comp.primary_metric.label(),
                completion_cell,
                verdict_str
            );
        } else {
            let _ = writeln!(
                md,
                "| {} | {} | `{}` | `{}` | {} | {} | `{}` | {} | {} | {} | {} | — | — | {} |",
                st.product,
                st.family,
                st.host_hard_hash,
                st.workload_digest,
                size_col,
                lifecycle_col,
                st.rival_arm,
                axes,
                settings_col,
                st.concurrency,
                builds_col,
                st.hold_label
            );
        }
    }
}

fn render_report_dependent_conclusions(md: &mut String, report: &PublishedCompareReport) {
    if report.best_rival_conclusions.is_empty()
        && report.pareto_frontier_conclusions.is_empty()
        && report.excluded_recovery_tools.is_empty()
    {
        return;
    }
    let _ = writeln!(
        md,
        "\n## Dependent rankings and Pareto frontiers (Holm family size `m = {}`)\n",
        report.holm_family_size
    );
    if !report.best_rival_conclusions.is_empty() {
        render_best_rival_conclusions_table(md, &report.best_rival_conclusions);
    }
    if !report.pareto_frontier_conclusions.is_empty() {
        render_pareto_frontier_table(md, &report.pareto_frontier_conclusions);
    }
    if !report.excluded_recovery_tools.is_empty() {
        render_excluded_recovery_table(md, &report.excluded_recovery_tools);
    }
}

fn render_best_rival_conclusions_table(md: &mut String, items: &[BestRivalConclusion]) {
    let _ = writeln!(md, "### Best-rival conclusions\n");
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Axes | Settings | Concurrency | Metric | Best rival | Status |"
    );
    let _ = writeln!(md, "|---|---|---|---:|---|---|---|---:|---|---|---|");
    for item in items {
        let size_col = format_size_label(item.workload_size);
        let axes = format!(
            "{} x {}",
            item.compile_axis.label(),
            item.guarantee_axis.label()
        );
        let settings_col = item.settings_profile.as_deref().unwrap_or("—");
        let (best_col, status_col) = match &item.status {
            DependentConclusionStatus::Published => (
                item.best_rival_arm
                    .as_deref()
                    .map_or_else(|| "none eligible".to_owned(), |a| format!("`{a}`")),
                "published".to_owned(),
            ),
            DependentConclusionStatus::Deferred { held_arms, .. } => (
                "—".to_owned(),
                format!("deferred (held: {})", held_arms.join(", ")),
            ),
            DependentConclusionStatus::Unavailable { reason } => {
                ("—".to_owned(), format!("unavailable ({reason})"))
            }
        };
        let _ = writeln!(
            md,
            "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | `{}` | {} | {} |",
            item.family,
            item.host_hard_hash,
            item.workload_digest,
            size_col,
            item.lifecycle.label(),
            axes,
            settings_col,
            item.concurrency,
            item.primary_metric.label(),
            best_col,
            status_col
        );
    }
    let _ = writeln!(md);
}

fn render_pareto_frontier_table(md: &mut String, items: &[ParetoFrontierConclusion]) {
    let _ = writeln!(md, "### Feasible Pareto frontiers (>= 95% completion)\n");
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Axes | Settings | Concurrency | Frontier arms | Status |"
    );
    let _ = writeln!(md, "|---|---|---|---:|---|---|---|---:|---|---|");
    for item in items {
        let size_col = format_size_label(item.workload_size);
        let axes = format!(
            "{} x {}",
            item.compile_axis.label(),
            item.guarantee_axis.label()
        );
        let settings_col = item.settings_profile.as_deref().unwrap_or("—");
        let (arms_col, status_col) = match &item.status {
            DependentConclusionStatus::Published => (
                if item.frontier_arms.is_empty() {
                    "none feasible".to_owned()
                } else {
                    item.frontier_arms.join(", ")
                },
                "published".to_owned(),
            ),
            DependentConclusionStatus::Deferred { held_arms, .. } => (
                "—".to_owned(),
                format!("deferred (held: {})", held_arms.join(", ")),
            ),
            DependentConclusionStatus::Unavailable { reason } => {
                ("—".to_owned(), format!("unavailable ({reason})"))
            }
        };
        let _ = writeln!(
            md,
            "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} |",
            item.family,
            item.host_hard_hash,
            item.workload_digest,
            size_col,
            item.lifecycle.label(),
            axes,
            settings_col,
            item.concurrency,
            arms_col,
            status_col
        );
    }
}

fn render_excluded_recovery_table(md: &mut String, excluded: &[ExcludedRecoveryTool]) {
    let _ = writeln!(md, "\n### Excluded tools lacking required recovery\n");
    let _ = writeln!(md, "| Arm | Family | Required recovery | Reason |");
    let _ = writeln!(md, "|---|---|---|---|");
    for excl in excluded {
        let _ = writeln!(
            md,
            "| `{}` | {} | `{}` | {} |",
            excl.arm, excl.family, excl.required, excl.reason
        );
    }
}

fn render_report_assets_table(md: &mut String, release_assets: &[ReleaseAssetEntry]) {
    let _ = writeln!(
        md,
        "\n## Release assets (linked by SHA-256 digest — ADR 0032)\n"
    );
    let _ = writeln!(md, "| Asset | Kind | Bytes | SHA-256 Digest | Redacted |");
    let _ = writeln!(md, "|---|---|---:|---|---|");
    for asset in release_assets {
        let _ = writeln!(
            md,
            "| [{}]({}) | `{}` | {} | `{}` | {} |",
            asset.name,
            asset.url,
            asset.kind.label(),
            asset.bytes,
            asset.sha256,
            asset.redacted
        );
    }
}

/// Regenerates `docs/root/benchmarks.md` (served at `goodfetch.dev/docs/benchmarks`,
/// ADR 0097) from all published runs under `bench/results/`.
///
/// # Errors
///
/// Returns [`PublishError`] on I/O or JSON parse errors.
pub fn regenerate_benchmarks_page(repo_root: &Path) -> Result<PathBuf, PublishError> {
    let results_root = repo_root.join("bench").join("results");
    let mut entries: Vec<PublishedSummary> = Vec::new();

    if results_root.is_dir() {
        let read_dir = std::fs::read_dir(&results_root).map_err(|source| PublishError::Io {
            path: results_root.clone(),
            source,
        })?;
        for entry in read_dir {
            let entry = entry.map_err(|source| PublishError::Io {
                path: results_root.clone(),
                source,
            })?;
            let summary_path = entry.path().join("summary.json");
            if summary_path.is_file() {
                let raw =
                    std::fs::read_to_string(&summary_path).map_err(|source| PublishError::Io {
                        path: summary_path.clone(),
                        source,
                    })?;
                let summary: PublishedSummary =
                    serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
                        reason: format!("parsing `{}`: {err}", summary_path.display()),
                    })?;
                entries.push(summary);
            }
        }
    }

    // Sort newest-first by published_date, then folder_name descending for determinism.
    entries.sort_by(|a, b| {
        b.published_date
            .cmp(&a.published_date)
            .then_with(|| b.folder_name.cmp(&a.folder_name))
    });

    let mut md = String::new();
    let _ = writeln!(md, "---");
    let _ = writeln!(md, "title: Benchmarks");
    let _ = writeln!(
        md,
        "description: Published benchmark results and comparison reports for Goodfetch Collie and Goodfetch Foxhound."
    );
    let _ = writeln!(md, "---\n");
    let _ = writeln!(md, "# Benchmarks\n");
    let _ = writeln!(
        md,
        "Goodfetch publishes benchmark results and comparison reports for [Goodfetch Collie](collie/index.md) and [Goodfetch Foxhound](foxhound/index.md) on the Proving ground (ADR 0025). Every published run is shown whole — losses and inconclusive verdicts included — with raw rates paired alongside verified and false-success counts, and raw data, redacted traces, and Callgrind outputs attached as GitHub Release assets linked by SHA-256 digest (ADR 0032).\n"
    );

    let _ = writeln!(md, "## Published results and comparison reports\n");
    render_benchmarks_entries_table(&mut md, &entries);

    let _ = writeln!(md, "## Reproducing a run\n");
    let _ = writeln!(
        md,
        "The Proving ground is published as source and as a standalone release binary with its deterministic seed so any evaluator or competitor maintainer can repeat a run locally without the full repository. Every published comparison report prints its exact rerun command and machine specification.\n"
    );

    let _ = writeln!(md, "## How to send a correction\n");
    let _ = writeln!(
        md,
        "Competitor configurations are announced on each competitor's repository and held for 14 days for maintainers' review before figures appear. If you maintain a compared tool or spot a configuration or harness error after publication, [open an issue or pull request]({CORRECTION_ISSUES_URL}) referencing the report's version or commit and the tool's documented configuration. Documented corrections requested by a competitor's maintainer are applied and published as a dated harness correction without starting a new 14-day hold."
    );

    if let Some(attr) = entries.iter().find_map(|e| e.crawl4ai_attribution.as_ref()) {
        nutrition::render_crawl4ai_attribution_markdown(&mut md, Some(attr));
    }

    let doc_path = repo_root.join(BENCHMARKS_DOC_REL_PATH);
    write_text_file(&doc_path, &md)?;
    Ok(doc_path)
}

fn render_benchmarks_entries_table(md: &mut String, entries: &[PublishedSummary]) {
    if entries.is_empty() {
        let _ = writeln!(
            md,
            "No benchmark results or comparison reports are published yet. The first report publishes after the 14-day maintainer review window closes.\n"
        );
        return;
    }
    let _ = writeln!(
        md,
        "| Version / Commit | Date | Products reached | Machine | Margin convention | Comparison report | Summary |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|---|");
    for item in entries {
        let label = item.version.as_deref().map_or_else(
            || format!("`{}`", item.folder_name),
            |v| {
                if item.folder_name == v {
                    format!("`{v}`")
                } else {
                    format!("`{v}` (`{}`)", item.folder_name)
                }
            },
        );
        let products = if item.products.is_empty() {
            "Goodfetch Collie, Goodfetch Foxhound".to_owned()
        } else {
            item.products.join(", ")
        };
        let machine = format!("{} ({})", item.host.soft.hardware, item.host.hard.os);
        let convention = format!("`{}`", item.margin_convention.label());
        let report_url = format!(
            "https://github.com/goodfetch/goodfetch/blob/main/{}",
            item.compare_report_path
        );
        let summary_url = format!(
            "https://github.com/goodfetch/goodfetch/blob/main/bench/results/{}/summary.json",
            item.folder_name
        );
        let _ = writeln!(
            md,
            "| {label} | {} | {products} | {machine} | {convention} | [Comparison report]({report_url}) | [Summary JSON]({summary_url}) |",
            item.published_date
        );
    }
    let _ = writeln!(
        md,
        "\n> Margin convention note: reports marked `literal_reference_relative` classify against exact reference-relative boundaries `[1 - m, 1 + m]` (reversed for lower-is-better metrics). Historical reports marked `legacy_symmetric_log_delta` remain preserved unmodified under their original symmetric log-ratio `±Δ` convention.\n"
    );
}

fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), PublishError> {
    let text = serde_json::to_string_pretty(value).map_err(|err| PublishError::InvalidRunData {
        reason: format!("serializing `{}`: {err}", path.display()),
    })?;
    write_text_file(path, &format!("{text}\n"))
}

fn write_text_file(path: &Path, text: &str) -> Result<(), PublishError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| PublishError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(path, text).map_err(|source| PublishError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_git_rel_path_collapses_parent_segments_and_fails_closed_on_escape() {
        assert_eq!(
            normalize_git_rel_path(
                "goodfetch-bench/competitors/puppeteer/../puppeteer-stagehand/pnpm-lock.yaml"
            )
            .expect("valid relative path"),
            "goodfetch-bench/competitors/puppeteer-stagehand/pnpm-lock.yaml"
        );
        assert_eq!(
            normalize_git_rel_path("a/./b//c/../d.toml").expect("collapse dot and parent"),
            "a/b/d.toml"
        );
        for bad in [
            "",
            "/etc/passwd",
            "a/../../outside",
            "../escape",
            "a\\b\\c",
            "./.",
        ] {
            assert!(
                normalize_git_rel_path(bad).is_err(),
                "expected `{bad}` to fail closed"
            );
        }
    }

    #[test]
    fn product_display_name_and_kind_cover_all_w8_first_party_arms() {
        for collie_arm in [
            "collie",
            "collie-guard-off",
            "collie-stealth-engine",
            "collie-stealth-basic",
            "collie-stealth-js",
            "collie-identified",
        ] {
            assert!(is_first_party_arm(collie_arm));
            assert_eq!(product_display_name(collie_arm), Some("Goodfetch Collie"));
            assert_eq!(ArmProductKind::from_arm(collie_arm), ArmProductKind::Collie);
        }
        for foxhound_arm in [
            "foxhound",
            "foxhound-stealth-engine",
            "foxhound-stealth-basic",
            "foxhound-stealth-js",
            "foxhound-identified",
        ] {
            assert!(is_first_party_arm(foxhound_arm));
            assert_eq!(
                product_display_name(foxhound_arm),
                Some("Goodfetch Foxhound")
            );
            assert_eq!(
                ArmProductKind::from_arm(foxhound_arm),
                ArmProductKind::Foxhound
            );
        }
        assert_eq!(product_display_name("patchright"), None);
        assert_eq!(
            ArmProductKind::from_arm("patchright"),
            ArmProductKind::Competitor
        );
    }

    fn sample_w8_trial(
        outcome: crate::antibot_w8::W8VerificationOutcome,
        reason: &str,
        oracle_ok: bool,
    ) -> Layer3TrialRecord {
        use crate::antibot_w8::{
            AccessMode, AntibotW8TrialEvidence, BrowserEngine, ChallengeRung, FingerprintMethod,
            W8AccessDimensions, W8TaskOutcome,
        };
        use crate::trial_schema::{InvalidationState, PairingKey};
        use crate::types::{NetworkLatencyProfile, ProcessTreeUsage, WitnessEligibility};

        let dims = W8AccessDimensions::new(
            FingerprintMethod::Engine,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            159,
            None,
        );
        let evidence = AntibotW8TrialEvidence::from_task_outcomes(
            dims,
            vec![W8TaskOutcome {
                task_id: "challenges/1".to_owned(),
                rung: ChallengeRung::Rung2Online,
                vendor: Some("turnstile".to_owned()),
                detector: None,
                outcome,
                oracle_outcome: Some(outcome.label().to_owned()),
                vendor_verdict_outcome: Some(outcome.label().to_owned()),
                reason: Some(reason.to_owned()),
                findings: Vec::new(),
            }],
        );
        Layer3TrialRecord {
            schema_version: crate::trial_schema::LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "c".to_owned(),
                product_version: "0.2.0".to_owned(),
                commit: "1111111111111111111111111111111111111111".to_owned(),
                run_id: "run-1".to_owned(),
                host_id: "sha256:host".to_owned(),
                workload_digest: "sha256:w8".to_owned(),
                workload_size: Some(1),
                allocator: None,
                settings_profile: None,
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Default,
                concurrency: 1,
                block: 0,
                task: "w8-antibot".to_owned(),
                arm: "collie-stealth-engine".to_owned(),
                attempt_id: "w8-b0".to_owned(),
            },
            family: "w8-antibot".to_owned(),
            product: "collie-stealth-engine".to_owned(),
            lifecycle: LifecycleKind::Warm,
            network_profile: NetworkLatencyProfile::None,
            window_ms: 100.0,
            wall_ms: 100.0,
            verified_results: 0,
            false_success_count: 0,
            same_work_ok: true,
            oracle_ok,
            timed_out: false,
            failed_reason: None,
            usage: ProcessTreeUsage::default(),
            client_usage: None,
            external_service_charge_usd: None,
            surviving_children: 0,
            open_loop: None,
            latency_histogram: None,
            invalidation: InvalidationState::Valid,
            archived: false,
            archived_at_utc: None,
            redo_generation: 0,
            redo_seed: None,
            redo_reason: None,
            extraction_f1: None,
            extraction_rouge_lsum: None,
            collie_actions: None,
            delivery_timing: None,
            witness_eligibility: WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
            antibot_w8: Some(evidence),
        }
    }

    #[test]
    fn validate_active_trials_handles_w8_rung2_inconclusive_and_adr0150_wording() {
        use crate::antibot_w8::{
            AntibotW8TrialEvidence, ChallengeRung, W8TaskOutcome, W8VerificationOutcome,
        };

        // 1. Inconclusive Rung 2 vendor (zero refutations) is allowed to publish as inconclusive.
        let inconclusive =
            sample_w8_trial(W8VerificationOutcome::Inconclusive, "out_of_quota", false);
        assert!(validate_active_trials(&[&inconclusive]).is_ok());

        // 2. Refuted task with oracle_ok=false still fails closed with FailedSameWork.
        let refuted = sample_w8_trial(W8VerificationOutcome::Refuted, "challenge_failed", false);
        assert!(matches!(
            validate_active_trials(&[&refuted]),
            Err(PublishError::FailedSameWork { .. })
        ));

        // 3. Forbidden ADR 0150 wording inside W8 reason fails closed with Adr0150WordingViolation.
        let bad_wording = sample_w8_trial(
            W8VerificationOutcome::Inconclusive,
            "attempts to bypass bot detection",
            false,
        );
        assert!(matches!(
            validate_active_trials(&[&bad_wording]),
            Err(PublishError::Adr0150WordingViolation { .. })
        ));

        // 4. Timed-out W8 trial must NOT publish even when Rung 2 is inconclusive.
        let mut timed_out =
            sample_w8_trial(W8VerificationOutcome::Inconclusive, "out_of_quota", false);
        timed_out.timed_out = true;
        assert!(matches!(
            validate_active_trials(&[&timed_out]),
            Err(PublishError::FailedSameWork { .. })
        ));

        // 5. Rung 2 inconclusive must NEVER mask unverified Rung 1 tasks (e.g. Unavailable or Inconclusive).
        let mut mixed_r1_unavail =
            sample_w8_trial(W8VerificationOutcome::Inconclusive, "out_of_quota", false);
        let dims = mixed_r1_unavail
            .antibot_w8
            .as_ref()
            .unwrap()
            .dimensions
            .clone();
        mixed_r1_unavail.antibot_w8 = Some(AntibotW8TrialEvidence::from_task_outcomes(
            dims,
            vec![
                W8TaskOutcome {
                    task_id: "access/2".to_owned(),
                    rung: ChallengeRung::Rung1Local,
                    vendor: None,
                    detector: Some("probe".to_owned()),
                    outcome: W8VerificationOutcome::Unavailable,
                    oracle_outcome: None,
                    vendor_verdict_outcome: None,
                    reason: Some("probe_unavailable".to_owned()),
                    findings: Vec::new(),
                },
                W8TaskOutcome {
                    task_id: "challenges/1".to_owned(),
                    rung: ChallengeRung::Rung2Online,
                    vendor: Some("turnstile".to_owned()),
                    detector: None,
                    outcome: W8VerificationOutcome::Inconclusive,
                    oracle_outcome: Some("failed".to_owned()),
                    vendor_verdict_outcome: Some("inconclusive".to_owned()),
                    reason: Some("out_of_quota".to_owned()),
                    findings: Vec::new(),
                },
            ],
        ));
        assert!(matches!(
            validate_active_trials(&[&mixed_r1_unavail]),
            Err(PublishError::FailedSameWork { .. })
        ));

        // 6. ADR 0150 wording violations in failed_reason, vendor, detector, oracle_outcome,
        //    or vendor_verdict_outcome must all fail closed.
        let mut bad_failed_reason =
            sample_w8_trial(W8VerificationOutcome::Inconclusive, "out_of_quota", false);
        bad_failed_reason.failed_reason = Some("unblocker proxy refused".to_owned());
        assert!(matches!(
            validate_active_trials(&[&bad_failed_reason]),
            Err(PublishError::Adr0150WordingViolation { .. })
        ));

        for field_case in [
            "vendor",
            "detector",
            "oracle_outcome",
            "vendor_verdict_outcome",
        ] {
            let mut bad_field =
                sample_w8_trial(W8VerificationOutcome::Inconclusive, "out_of_quota", false);
            let task = &mut bad_field.antibot_w8.as_mut().unwrap().task_outcomes[0];
            match field_case {
                "vendor" => task.vendor = Some("undetectable-vendor".to_owned()),
                "detector" => task.detector = Some("bypass-antibot-detector".to_owned()),
                "oracle_outcome" => task.oracle_outcome = Some("evade bot detection".to_owned()),
                "vendor_verdict_outcome" => {
                    task.vendor_verdict_outcome = Some("bypassed cloudflare".to_owned());
                }
                _ => unreachable!(),
            }
            assert!(
                matches!(
                    validate_active_trials(&[&bad_field]),
                    Err(PublishError::Adr0150WordingViolation { .. })
                ),
                "expected Adr0150WordingViolation for field `{field_case}`"
            );
        }
    }

    #[test]
    fn validate_active_trials_rejects_timed_out_partial_rung1_and_refuted_w8_even_when_oracle_ok() {
        use crate::antibot_w8::{
            AntibotW8TrialEvidence, ChallengeRung, W8TaskOutcome, W8VerificationOutcome,
        };

        // 1. Timed-out W8 trial with oracle_ok=true must fail closed.
        let mut timed_out_ok = sample_w8_trial(W8VerificationOutcome::Verified, "ok", true);
        timed_out_ok.timed_out = true;
        assert!(matches!(
            validate_active_trials(&[&timed_out_ok]),
            Err(PublishError::FailedSameWork { .. })
        ));

        // 2. Partial Rung 1 (1/2 verified + 1/2 unavailable) with oracle_ok=true must fail closed.
        let mut partial_r1 = sample_w8_trial(W8VerificationOutcome::Verified, "ok", true);
        let dims = partial_r1.antibot_w8.as_ref().unwrap().dimensions.clone();
        partial_r1.antibot_w8 = Some(AntibotW8TrialEvidence::from_task_outcomes(
            dims.clone(),
            vec![
                W8TaskOutcome {
                    task_id: "access/2".to_owned(),
                    rung: ChallengeRung::Rung1Local,
                    vendor: None,
                    detector: Some("probe".to_owned()),
                    outcome: W8VerificationOutcome::Verified,
                    oracle_outcome: Some("verified".to_owned()),
                    vendor_verdict_outcome: None,
                    reason: None,
                    findings: Vec::new(),
                },
                W8TaskOutcome {
                    task_id: "access/3".to_owned(),
                    rung: ChallengeRung::Rung1Local,
                    vendor: None,
                    detector: Some("cdp".to_owned()),
                    outcome: W8VerificationOutcome::Unavailable,
                    oracle_outcome: None,
                    vendor_verdict_outcome: None,
                    reason: Some("probe_unavailable".to_owned()),
                    findings: Vec::new(),
                },
            ],
        ));
        assert!(matches!(
            validate_active_trials(&[&partial_r1]),
            Err(PublishError::FailedSameWork { .. })
        ));

        // 3. Refuted W8 task (tasks_refuted > 0) with oracle_ok=true must fail closed.
        let mut refuted_ok = sample_w8_trial(W8VerificationOutcome::Refuted, "detected", true);
        refuted_ok.antibot_w8 = Some(AntibotW8TrialEvidence::from_task_outcomes(
            dims,
            vec![
                W8TaskOutcome {
                    task_id: "access/2".to_owned(),
                    rung: ChallengeRung::Rung1Local,
                    vendor: None,
                    detector: Some("probe".to_owned()),
                    outcome: W8VerificationOutcome::Verified,
                    oracle_outcome: Some("verified".to_owned()),
                    vendor_verdict_outcome: None,
                    reason: None,
                    findings: Vec::new(),
                },
                W8TaskOutcome {
                    task_id: "challenges/1".to_owned(),
                    rung: ChallengeRung::Rung2Online,
                    vendor: Some("turnstile".to_owned()),
                    detector: None,
                    outcome: W8VerificationOutcome::Refuted,
                    oracle_outcome: Some("failed".to_owned()),
                    vendor_verdict_outcome: Some("failed".to_owned()),
                    reason: Some("challenge_rejected".to_owned()),
                    findings: vec!["vendor_verdict".to_owned()],
                },
            ],
        ));
        assert!(matches!(
            validate_active_trials(&[&refuted_ok]),
            Err(PublishError::FailedSameWork { .. })
        ));
    }

    #[test]
    fn regenerate_benchmarks_page_empty_matches_committed_doc_without_stale_public_repo_gate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let generated_path =
            regenerate_benchmarks_page(tmp.path()).expect("regenerate empty benchmarks page");
        let generated = std::fs::read_to_string(&generated_path).expect("read generated page");

        assert!(
            generated.contains(
                "No benchmark results or comparison reports are published yet. The first report publishes after the 14-day maintainer review window closes."
            ),
            "empty benchmarks page must state the 14-day review window condition"
        );
        assert!(
            !generated.contains("after the repository is public"),
            "repository is already public; empty benchmarks page must not claim otherwise"
        );
        assert!(
            generated.ends_with('\n') && !generated.ends_with("\n\n"),
            "generated benchmarks page must end with a single trailing newline"
        );

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        if !repo_root.join("bench").join("results").is_dir() {
            let committed = std::fs::read_to_string(repo_root.join(BENCHMARKS_DOC_REL_PATH))
                .expect("read committed docs/root/benchmarks.md");
            assert_eq!(
                generated, committed,
                "regenerate_benchmarks_page on an empty repo must reproduce docs/root/benchmarks.md byte-for-byte"
            );
        }
    }
}
