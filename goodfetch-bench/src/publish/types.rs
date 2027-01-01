//! Core validated primitives, error types, product classifiers, and SHA-256
//! digest helper for benchmark publication (ADRs 0025, 0032, 0094, 0097).

use std::fmt::{self, Write as _};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::calibration::CalibrationConfigError;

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
        let (major, minor) = Self::release_numbers(raw)?;
        Ok(Self(format!("{major}.{minor}.0")))
    }

    pub(super) fn release_numbers(raw: &str) -> Result<(u64, u64), PublishError> {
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
        Ok((major, minor))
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

/// A previous release shares its Product identity with the candidate. Keep
/// the original arm for pairing, provenance and comparative rankings.
pub(super) fn measured_product_arm(arm: &str) -> &str {
    arm.strip_suffix("@previous").unwrap_or(arm)
}

/// Canonical Product display name per ADR 0094 and ADR 0097.
#[must_use]
pub fn product_display_name(product_or_arm: &str) -> Option<&'static str> {
    match crate::types::ArmProductKind::from_arm(measured_product_arm(product_or_arm)) {
        crate::types::ArmProductKind::Competitor => None,
        product => Some(product.display_name()),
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
