//! Validated publication targets, review dates and Product classifications.

use std::fmt;

use serde::{Deserialize, Serialize};

pub use crate::publication_inputs::{PublishError, PublishVersion, sha256_prefixed};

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
