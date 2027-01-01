//! Check predeclared profile coverage and the measured configuration
//! against the current trials and the registry at the run commit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::schema::PublishRequest;
use super::types::PublishError;
use crate::compare::{CompetitiveReport, RequestedRivalProfile, UnsupportedRivalRecord};
use crate::competitor::CompetitorManifest;
use crate::trial_schema::Layer3TrialRecord;

fn read_profile_selection(
    run_dir: &Path,
    trials: &[Layer3TrialRecord],
    reviewed: &BTreeMap<String, super::lockfile::VerifiedArmInfo>,
) -> Result<BTreeSet<RequestedRivalProfile>, PublishError> {
    let path = run_dir.join("trials.profiles.json");
    let raw = std::fs::read(&path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            PublishError::MissingRunArtifact {
                path: path.clone(),
                reason: "missing predeclared profile selection".into(),
            }
        } else {
            PublishError::Io {
                path: path.clone(),
                source,
            }
        }
    })?;
    let plan: crate::compare::CampaignSelection =
        serde_json::from_slice(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", path.display()),
        })?;
    if !plan.matches_descriptive_blocks(trials) {
        return Err(PublishError::InvalidRunData {
            reason: "descriptive attempts differ from the predeclared schedule".into(),
        });
    }
    let count = plan.profiles.len();
    let selected: BTreeSet<_> = plan.profiles.into_iter().collect();
    if selected.is_empty() || selected.len() != count {
        return Err(PublishError::InvalidRunData {
            reason: "trials.profiles.json contains an empty or duplicate selection".into(),
        });
    }
    for (arm, reviewed) in reviewed {
        if arm.ends_with("@previous") {
            continue;
        }
        let Some(path) = &reviewed.manifest_path else {
            // A component baseline need not have an adapter at all.
            continue;
        };
        let name = Path::new(path)
            .parent()
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| PublishError::InvalidRunData {
                reason: format!("invalid manifest path for {arm}"),
            })?;
        if plan.configuration_digests.get(name) != Some(&reviewed.config_digest) {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!(
                    "measured configuration digest for {arm} differs from the reviewed program at {path}"
                ),
            });
        }
    }
    Ok(selected)
}

/// Alias directories and guard variants never supply an independent arm.
pub(super) fn is_canonical_arm(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && crate::compare::canonical_competitor_name(name) == name
        && crate::competitor::competitor_dir_candidates(name)
            .first()
            .is_some_and(|primary| primary == name)
}

pub(super) fn pinned_capabilities(
    repo_root: &Path,
    commit: &str,
    name: &str,
    git: &dyn super::GitInspector,
) -> Result<CompetitorManifest, PublishError> {
    use crate::competitor::COMPETITOR_MANIFEST_FILE;

    if !is_canonical_arm(name) {
        return Err(PublishError::InvalidRunData {
            reason: format!("non-canonical tool `{name}` at `{commit}`"),
        });
    }
    let path = format!("goodfetch-bench/competitors/{name}/{COMPETITOR_MANIFEST_FILE}");
    let text = git
        .file_at_commit(repo_root, commit, &path)?
        .ok_or_else(|| PublishError::InvalidRunData {
            reason: format!("missing capabilities at `{commit}:{path}`"),
        })?;
    let manifest: CompetitorManifest =
        toml::from_str(&text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{commit}:{path}`: {err}"),
        })?;
    if manifest.name != name {
        return Err(PublishError::InvalidRunData {
            reason: format!("expected tool `{name}` in `{commit}:{path}`"),
        });
    }
    Ok(manifest)
}

/// Every selected profile must be accounted for by a current trial or a
/// capability gap at the run commit. Never infer the selection from results.
pub(super) fn verified_unsupported_profiles(
    req: &PublishRequest,
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
    reviewed: &BTreeMap<String, super::lockfile::VerifiedArmInfo>,
    git: &dyn super::GitInspector,
) -> Result<Vec<UnsupportedRivalRecord>, PublishError> {
    if report.total_trial_records != trials.len() {
        return Err(PublishError::InvalidRunData {
            reason: "reported trial count differs from the ledger".into(),
        });
    }
    let selected = read_profile_selection(&req.run_dir, trials, reviewed)?;
    let measured: BTreeSet<_> = trials
        .iter()
        .filter_map(RequestedRivalProfile::from_trial)
        .collect();
    let invalid = |profile: &RequestedRivalProfile, detail: &str| PublishError::InvalidRunData {
        reason: format!(
            "{} on {} ({}-{}, {}): {detail}",
            profile.rival,
            profile.family,
            profile.compile_axis.label(),
            profile.guarantee_axis.label(),
            profile.lifecycle.label()
        ),
    };
    if let Some(extra) = measured.difference(&selected).next() {
        return Err(invalid(extra, "measured outside the predeclared selection"));
    }
    let mut submitted = BTreeMap::new();
    for gap in &report.unsupported_rivals {
        if measured.contains(&gap.profile) {
            return Err(invalid(
                &gap.profile,
                "both measured and reported unsupported",
            ));
        }
        if !selected.contains(&gap.profile) || submitted.insert(&gap.profile, gap).is_some() {
            return Err(invalid(
                &gap.profile,
                "unselected or duplicate unsupported profile",
            ));
        }
    }
    let mut manifests = BTreeMap::new();
    let mut verified = Vec::new();
    for profile in selected.difference(&measured) {
        if !report
            .axes
            .contains(&(profile.compile_axis, profile.guarantee_axis))
            || !crate::validate::is_known_scenario(&profile.family)
            || profile.family == "w8"
        {
            return Err(invalid(profile, "unknown scenario or unrequested axes"));
        }
        let manifest =
            match manifests.entry(&profile.rival) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    pinned_capabilities(&req.repo_root, &report.commit, &profile.rival, git)?,
                ),
            };
        let expected = profile
            .unsupported(manifest)
            .ok_or_else(|| invalid(profile, "supported profile has no measured trial"))?;
        if submitted.get(profile).copied() != Some(&expected) {
            return Err(invalid(
                profile,
                "missing or inaccurate capability gap in report.json",
            ));
        }
        verified.push(expected);
    }
    Ok(verified)
}
