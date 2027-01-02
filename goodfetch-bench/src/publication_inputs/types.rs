//! Version and failure types shared by the publication input readers.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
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

    pub(crate) fn release_numbers(raw: &str) -> Result<(u64, u64), PublishError> {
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
