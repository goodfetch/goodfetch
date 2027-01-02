//! Source identity for interleaved candidate and previous-release blocks.
//! External rivals still run from the campaign's harness commit.

use std::borrow::Cow;
use std::collections::BTreeMap;

use super::CellEligibilityKey;
use super::types::{
    CommitSha, PublishError, PublishVersion, is_first_party_arm, measured_product_arm,
};
use crate::compare::{CompetitiveReport, ShippedBinariesMetadata};
use crate::stats::ClaimsManifest;
use crate::trial_schema::Layer3TrialRecord;

/// A host card may carry one executable per axis. If present, these are
/// the exact files the bundle will disclose, even for descriptive sessions.
/// The previous release has its own card and its own per-trial build proof.
pub(super) fn verified_disclosures(
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
) -> Result<ShippedBinariesMetadata, PublishError> {
    let invalid = |reason: &str| PublishError::InvalidRunData {
        reason: format!("shipped binary disclosure: {reason}"),
    };
    let shipped = report
        .shipped_binaries()
        .map_err(|e| invalid(&e.to_string()))?;
    let mut expected = report.host.clone();
    for key in ["shipped-base-bin", "shipped-peak-bin"] {
        expected.soft.pinned_versions.remove(key);
    }
    shipped
        .record_into_host(&mut expected)
        .map_err(|e| invalid(&e.to_string()))?;
    if expected.soft.pinned_versions != report.host.soft.pinned_versions {
        return Err(invalid("pinned versions differ from executable probes"));
    }
    if shipped.is_empty() {
        return Ok(shipped);
    }
    for trial in trials.iter().filter(|row| {
        row.is_active() && is_first_party_arm(&row.key.arm) && !row.is_descriptive_site_ledger()
    }) {
        let binary = shipped
            .for_axis(trial.key.compile_axis)
            .ok_or_else(|| invalid("missing executable on a measured axis"))?;
        let proof = trial
            .provenance
            .as_ref()
            .ok_or_else(|| invalid("missing provenance"))?;
        let build = proof
            .shipped_build
            .as_ref()
            .ok_or_else(|| invalid("missing Product build"))?;
        if binary.axis != trial.key.compile_axis
            || binary.product.as_str() != trial.product
            || binary.product != build.product
            || binary.version != build.version
            || binary.version.as_str() != trial.key.product_version
            || binary.build_info != build.build_info
            || binary.build_info.commit_sha != trial.key.commit
            || proof.binary_path.as_deref() != binary.path.to_str()
            || proof.binary_sha256.as_ref() != Some(&binary.sha256)
        {
            return Err(invalid(&format!(
                "inconsistent executable for {}",
                trial.key.attempt_id
            )));
        }
    }
    Ok(shipped)
}

/// Keep all blocks of one historical measurement together before remapping
/// its campaign for pairing. A split can hide selectively retained blocks.
pub(crate) fn validate_previous_campaigns<'a>(
    historical: impl Iterator<Item = &'a Layer3TrialRecord>,
) -> Result<(), String> {
    let mut campaigns = BTreeMap::new();
    for row in historical.filter(|row| row.is_active() && !row.is_descriptive()) {
        let mut cell = CellEligibilityKey::from_trial(row);
        cell.campaign.clear();
        measured_product_arm(&row.key.arm).clone_into(&mut cell.arm);
        let source = row.key.campaign.as_str();
        if source.trim().is_empty() || *campaigns.entry(cell).or_insert(source) != source {
            return Err(format!("ambiguous previous campaign for `{}`", row.key.arm));
        }
    }
    Ok(())
}

/// The report fixes one candidate campaign and one hard host identity. Join
/// only historical blocks on that same host, preserving the original ledger
/// for publication, version checks and audit of archived generations.
pub(super) fn pairing_trials<'a>(
    report: &CompetitiveReport,
    trials: &'a [Layer3TrialRecord],
) -> Result<Cow<'a, [Layer3TrialRecord]>, PublishError> {
    let prior = |row: &&Layer3TrialRecord| {
        row.is_active() && !row.is_descriptive() && row.key.arm.ends_with("@previous")
    };
    validate_previous_campaigns(trials.iter().filter(prior))
        .map_err(|reason| PublishError::InvalidRunData { reason })?;
    let mut paired = Cow::Borrowed(trials);
    for (index, row) in trials.iter().enumerate() {
        if !prior(&row) || row.key.campaign == report.campaign {
            continue;
        }
        if row.key.host_id != report.host.host_hard_hash
            || !is_first_party_arm(measured_product_arm(&row.key.arm))
        {
            return Err(PublishError::InvalidRunData {
                reason: format!("incompatible previous campaign for `{}`", row.key.arm),
            });
        }
        paired.to_mut()[index]
            .key
            .campaign
            .clone_from(&report.campaign);
    }
    Ok(paired)
}

#[derive(PartialEq, Eq)]
pub(crate) struct MeasuredBuild<'a> {
    pub(super) commit: CommitSha,
    pub(super) version: &'a str,
}

pub(super) struct RunSources<'a> {
    pub(super) current: CommitSha,
    pub(super) previous: Option<MeasuredBuild<'a>>,
}

impl<'a> RunSources<'a> {
    pub(super) fn verify(
        commit: &str,
        trials: &'a [Layer3TrialRecord],
        plan: &ClaimsManifest,
    ) -> Result<Self, PublishError> {
        let current = CommitSha::parse(commit)?;
        let mut has_previous = false;
        for trial in trials.iter().filter(|t| t.is_active()) {
            if trial.key.arm.ends_with("@previous") {
                has_previous = true;
            } else if !current.matches(CommitSha::parse(&trial.key.commit)?.as_str()) {
                return Err(PublishError::InvalidCommit {
                    commit: trial.key.commit.clone(),
                    reason: format!(
                        "trial `{}` recorded commit `{}`, which does not match report commit `{}`",
                        trial.key.attempt_id, trial.key.commit, commit
                    ),
                });
            }
        }
        let previous = if has_previous {
            validate_previous_builds(trials, Some(plan))
                .map_err(|reason| PublishError::InvalidClaimsEvidence { reason })?
        } else {
            None
        };
        Ok(Self { current, previous })
    }
}

/// The two Products ship together. Check the actual first-party sources,
/// independent of campaign and version labels, which can both be reused.
pub(crate) fn validate_previous_builds<'a>(
    trials: &'a [Layer3TrialRecord],
    plan: Option<&ClaimsManifest>,
) -> Result<Option<MeasuredBuild<'a>>, String> {
    let mut candidate = None;
    let mut previous = None;
    for row in trials.iter().filter(|row| row.is_active()) {
        let arm = row.key.arm.as_str();
        let (base, build) = match arm.strip_suffix("@previous") {
            Some(base) if row.is_descriptive() || !is_first_party_arm(base) => {
                return Err(format!("invalid previous baseline `{arm}`"));
            }
            Some(base) => (base, &mut previous),
            None => (arm, &mut candidate),
        };
        if row.is_descriptive() || !is_first_party_arm(base) {
            continue;
        }
        let commit = CommitSha::parse(&row.key.commit)
            .map_err(|_| format!("missing or invalid commit for `{arm}`"))?;
        let version = row.key.product_version.trim();
        let identity = MeasuredBuild { commit, version };
        if version.is_empty() || build.as_ref().is_some_and(|known| known != &identity) {
            return Err(format!(
                "missing or inconsistent build identity for `{arm}`"
            ));
        }
        *build = Some(identity);
    }
    if let (Some(current), Some(prior)) = (&candidate, &previous) {
        if current.commit.matches(prior.commit.as_str()) {
            return Err("candidate and previous release require distinct commits".to_owned());
        }
        // A release candidate can reuse a label. Numeric release labels still
        // establish an order, including across single- and double-digit minors.
        if let (Ok(candidate_version), Ok(prior_version)) = (
            PublishVersion::release_numbers(current.version),
            PublishVersion::release_numbers(prior.version),
        ) && prior_version > candidate_version
        {
            return Err("previous release is newer than the candidate".to_owned());
        }
    }
    if let Some(plan) = plan {
        for claim in &plan.claims {
            if claim.rival_arm.ends_with("@previous")
                && let (Some(current), Some(prior)) = (&claim.candidate_build, &claim.rival_build)
                && current.trim() == prior.trim()
            {
                return Err(format!("identical build pins for `{}`", claim.rival_arm));
            }
        }
    }
    Ok(previous)
}
