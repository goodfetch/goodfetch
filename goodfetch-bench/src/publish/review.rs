//! Competitor 14-day maintainer review hold-back registry and status
//! evaluation (ADR 0025; tickets #2452, #179, #4791).

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::types::{IsoDate, PublishError, is_first_party_arm, measured_product_arm};
use super::{REVIEW_WINDOW_DAYS, REVIEW_WINDOWS_REL_PATH};
use crate::competitor::competitor_dir_candidates;

/// Repository or competitor review status (ADR 0025).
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
    /// The repository has no public date or the configuration has no announcement.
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

    /// No figure can be staged before the initial review, even with a date override.
    pub(super) fn require_initial_review(
        &self,
        publish_date: IsoDate,
        today: IsoDate,
    ) -> Result<(), PublishError> {
        if publish_date > today {
            return Err(PublishError::NotPublishable {
                reason: format!(
                    "publication date {publish_date} is in the future (today UTC is {today})"
                ),
            });
        }
        match self.window_status(None, publish_date) {
            HoldStatus::Published => Ok(()),
            HoldStatus::HeldNotAnnounced => Err(PublishError::NotPublishable {
                reason: format!("missing `repository_public_date` in {REVIEW_WINDOWS_REL_PATH}"),
            }),
            HoldStatus::HeldUntil { until } => Err(PublishError::NotPublishable {
                reason: format!("initial maintainer review holds the entire report until {until}"),
            }),
        }
    }

    fn window_status(&self, renewal: Option<IsoDate>, publish_date: IsoDate) -> HoldStatus {
        let Some(public_date) = self.repository_public_date else {
            return HoldStatus::HeldNotAnnounced;
        };
        let start = renewal.map_or(public_date, |date| date.max(public_date));
        let until = start.add_days(REVIEW_WINDOW_DAYS);
        if publish_date < until {
            HoldStatus::HeldUntil { until }
        } else {
            HoldStatus::Published
        }
    }

    /// Applies the initial review to every arm and any later review to its configuration.
    #[must_use]
    pub fn evaluate(
        &self,
        competitor: &str,
        config_digest: &str,
        publish_date: IsoDate,
    ) -> HoldStatus {
        if is_first_party_arm(measured_product_arm(competitor)) {
            return self.window_status(None, publish_date);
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
        let Some(announced_date) = entry.announced_date else {
            return HoldStatus::HeldNotAnnounced;
        };
        if entry.maintainer_corrected {
            if announced_date > publish_date {
                return HoldStatus::HeldNotAnnounced;
            }
            return self.window_status(entry.inherited_window_start, publish_date);
        }
        self.window_status(Some(announced_date), publish_date)
    }
}
