//! Run artifact loading, configuration resolution, redo-disclosure summary,
//! and fail-closed trial/W8/machine validation for benchmark publication
//! (ADRs 0025, 0150; #4456, #4674, #4675, #4787, #4790).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::price_table::{
    ComputePriceTable, DEFAULT_PRICE_TABLE_REL_PATH, load_builtin_price_table,
    load_price_table_from_path,
};
use super::schema::{PublishRequest, RedoDisclosure};
use super::types::{PublishError, is_first_party_arm};
use crate::calibration::{CalibrationConfig, load_builtin_calibrated, load_calibrated_from_path};
use crate::compare::{CompetitiveReport, RequestedRivalProfile, UnsupportedRivalRecord};
use crate::competitor::{
    CompetitorManifest, CompileAxis, DeclaredGuarantee, GuaranteeAxis, LifecycleKind,
    default_registry_dir, default_scaffolds_dir, default_workspace_root, resolve_competitor,
};
use crate::identity::HostIdentity;
use crate::stats::ClaimsManifest;
use crate::trial_schema::{Layer3TrialRecord, RedoInvalidationReason, parse_ndjson};
use crate::types::ProvenanceAudit;
use crate::views::{CellThreePlusOneViews, ComputeRateCard, audit_trials_provenance};

pub(super) fn load_run_artifacts(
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

pub(super) fn require_publish_calibration(
    req: &PublishRequest,
) -> Result<CalibrationConfig, PublishError> {
    let run_cal = req.run_dir.join("calibration.toml");
    if let Some(path) = req.calibration_config.as_deref() {
        let copy = load_calibrated_from_path(path)?;
        if path != run_cal && run_cal.is_file() {
            return Ok(crate::calibration::load_matching_calibration(
                &run_cal,
                Some(&copy),
            )?);
        }
        return Ok(copy);
    }
    if run_cal.is_file() {
        return Ok(load_calibrated_from_path(&run_cal)?);
    }
    let repo_cal = req.repo_root.join("goodfetch-bench/calibration.toml");
    if repo_cal.is_file() {
        return Ok(load_calibrated_from_path(&repo_cal)?);
    }
    Ok(load_builtin_calibrated()?)
}

pub(super) fn resolve_publish_price_table(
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

fn read_claims_manifest(path: &Path) -> Result<ClaimsManifest, PublishError> {
    let bytes = std::fs::read(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            PublishError::MissingClaimsManifest {
                reason: format!("missing predeclared plan at `{}`", path.display()),
            }
        } else {
            PublishError::Io {
                path: path.to_path_buf(),
                source,
            }
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|err| PublishError::InvalidRunData {
        reason: format!("parsing `{}`: {err}", path.display()),
    })
}

/// Only first-party component baselines and self-ablations lack an adapter
/// job. The registered scenarios remain mandatory for every external pair.
fn validate_claim_scopes(plan: &ClaimsManifest) -> Result<BTreeSet<(&str, &str)>, String> {
    if plan.claims.is_empty() || plan.planned_blocks.is_empty() {
        return Err(
            "confirmatory comparisons require nonempty claims and planned_blocks".to_owned(),
        );
    }
    let mut internal = BTreeSet::new();
    for claim in &plan.claims {
        let family = claim.family.as_str();
        let candidate = claim.candidate_arm.as_str();
        let rival = claim.rival_arm.as_str();
        if let Some(base) = rival.strip_suffix("@previous")
            && (base != candidate || !is_first_party_arm(base))
        {
            return Err(format!("invalid previous baseline {rival} for {candidate}"));
        }
        let ablation = is_first_party_arm(candidate)
            && is_first_party_arm(rival)
            && crate::stats::is_self_ablation_scope(family, claim.settings_profile.as_deref());
        if !is_first_party_arm(candidate) || (is_first_party_arm(rival) && !ablation) {
            return Err(format!(
                "invalid candidate and rival on {family}: expected a first-party candidate and external rival or its own baseline"
            ));
        }
        if claim.guarantee_axis == GuaranteeAxis::Default && !ablation {
            return Err(format!(
                "Default on {} requires a descriptive observation",
                claim.family
            ));
        }
        if !crate::validate::is_known_scenario(family) {
            let component = is_first_party_arm(candidate)
                && rival.strip_suffix("@previous") == Some(candidate)
                && crate::bricks::resolve_target(family).is_ok();
            if !component && !ablation {
                return Err(format!("unregistered adapter scenario {family}"));
            }
            internal.extend([(family, candidate), (family, rival)]);
        }
        if matches!(family, "browser" | "rendered") {
            let lifecycle = claim
                .lifecycle
                .ok_or_else(|| format!("{} requires a lifecycle", claim.family))?;
            let condition = |arm: &str| {
                crate::witness::rendered::expected_lifetime_condition(
                    arm.strip_suffix("@previous").unwrap_or(arm),
                    lifecycle,
                )
            };
            if condition(&claim.candidate_arm) != condition(&claim.rival_arm) {
                return Err(format!(
                    "{} pairs different browser lifetimes",
                    claim.family
                ));
            }
        }
    }
    Ok(internal)
}

/// Confirmatory plans must cover comparable measurements. The same guard
/// protects publication and release decisions if a descriptive label is lost.
pub(crate) fn validate_confirmatory_plan(
    plan: &ClaimsManifest,
    trials: &[Layer3TrialRecord],
) -> Result<(), String> {
    let internal = validate_claim_scopes(plan)?;
    let mut builds = ProductBuildAudit::default();
    let workspace = default_workspace_root();
    let mut manifests = BTreeMap::new();
    let mut limits = BTreeMap::new();
    for row in trials
        .iter()
        .filter(|t| t.is_active() && !t.is_descriptive())
    {
        let family = row.family.as_str();
        if crate::antibot_w8::is_w8_scenario(family) || row.antibot_w8.is_some() {
            return Err(format!(
                "{} on {family} requires a descriptive observation",
                row.key.arm
            ));
        }
        if !crate::validate::is_known_scenario(family) {
            if !internal.contains(&(family, row.key.arm.as_str()))
                || row
                    .provenance
                    .as_ref()
                    .is_some_and(|p| p.workload.is_some())
            {
                return Err(format!("unregistered adapter scenario {family}"));
            }
            continue;
        }
        let arm = row
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(&row.key.arm);
        let manifest = match manifests.entry(arm) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                if arm.is_empty() || !arm.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
                    return Err(format!("invalid comparison arm {arm}"));
                }
                let comp = resolve_competitor(
                    arm,
                    &default_registry_dir(&workspace),
                    &default_scaffolds_dir(&workspace),
                    &workspace,
                )
                .map_err(|err| err.to_string())?;
                if arm != comp.manifest.name
                    || crate::compare::canonical_competitor_name(arm) != arm
                {
                    return Err(format!("noncanonical comparison arm {arm} on {family}"));
                }
                entry.insert(comp.manifest)
            }
        };
        let limit = validate_recorded_profile(row, manifest, &mut builds)?;
        limits.insert(
            (row.key.arm.as_str(), row.key.workload_digest.as_str()),
            limit,
        );
    }
    // Both arms can be within their own caps yet below the requested common
    // ceiling. The digest already binds the request, family and task size.
    for claim in &plan.claims {
        if !crate::validate::is_known_scenario(&claim.family) {
            continue;
        }
        let digest = claim
            .workload_digest
            .as_deref()
            .ok_or_else(|| format!("missing workload digest for {}", claim.family))?;
        let candidate = limits.get(&(claim.candidate_arm.as_str(), digest));
        let rival = limits.get(&(claim.rival_arm.as_str(), digest));
        if let (Some(&candidate), Some(&rival)) = (candidate, rival)
            && claim.concurrency != candidate.min(rival)
        {
            return Err(format!(
                "wrong common worker limit for {} on {}",
                claim.rival_arm, claim.family
            ));
        }
    }
    super::evidence::validate_browser_sequences(trials)
}

/// Distinguish the candidate and the previous release, but keep the same
/// executable across all scenarios, guarantee settings and blocks of one arm.
#[derive(Default)]
struct ProductBuildAudit<'a> {
    pgo: crate::compare::HeldOutPgo,
    executables: BTreeMap<(&'a str, CompileAxis), &'a str>,
}

impl<'a> ProductBuildAudit<'a> {
    fn verify(
        &mut self,
        trial: &'a Layer3TrialRecord,
        name: &str,
        profile: &crate::competitor::ProfileMapping,
    ) -> Result<(), String> {
        let key = &trial.key;
        let invalid = |why: &str| format!("{} on {}: {why}", key.arm, trial.family);
        let proof = trial
            .provenance
            .as_ref()
            .ok_or_else(|| invalid("missing provenance"))?;
        if !is_first_party_arm(name) {
            return if proof.shipped_build.is_some() {
                Err(invalid("unexpected Product build on an external tool"))
            } else {
                Ok(())
            };
        }
        let build = proof
            .shipped_build
            .as_deref()
            .ok_or_else(|| invalid("missing shipped Product build"))?;
        if build.product.as_str() != name || build.version.as_str() != key.product_version {
            return Err(invalid("shipped Product or version mismatch"));
        }
        if proof.binary_target_triple.as_ref() != Some(&build.build_info.target_triple)
            || proof
                .binary_path
                .as_deref()
                .is_none_or(|p| p.trim().is_empty())
            || proof.used_linked_fallback
            || proof.undeclared_binary_reuse
        {
            return Err(invalid("inconsistent shipped executable identity"));
        }
        build
            .build_info
            .validate_profile(&key.commit, name, key.compile_axis, profile, &mut self.pgo)
            .map_err(|err| invalid(&err.to_string()))?;
        let sha = proof
            .binary_sha256
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .filter(|s| crate::pgo::is_sha256_hex(s) && s.bytes().any(|b| b != b'0'))
            .ok_or_else(|| invalid("missing or invalid executable digest"))?;
        let owner = (key.arm.as_str(), key.compile_axis);
        if self
            .executables
            .iter()
            .any(|(other, digest)| (*other == owner) != (*digest == sha))
        {
            return Err(invalid(
                "shipped executable changed or was shared between builds",
            ));
        }
        self.executables.insert(owner, sha);
        Ok(())
    }
}

fn validate_recorded_profile<'a>(
    row: &'a Layer3TrialRecord,
    manifest: &CompetitorManifest,
    builds: &mut ProductBuildAudit<'a>,
) -> Result<u32, String> {
    let key = &row.key;
    let family = row.family.as_str();
    let invalid = |reason: &str| format!("{} on {family}: {reason}", key.arm);
    if !manifest.lifecycles.contains(&row.lifecycle) {
        return Err(invalid("unsupported lifecycle"));
    }
    let profiles = crate::compare::resolve_cell_profiles_for_competitor(
        manifest,
        key.compile_axis,
        key.guarantee_axis,
        true,
    );
    let profile = profiles
        .iter()
        .find(|p| Some(p.allocator.as_str()) == key.allocator.as_deref())
        .ok_or_else(|| invalid("unsupported build or allocator"))?;
    if let Some(reason) =
        crate::compare::plan::exclusion(manifest, family, profile, key.guarantee_axis)
    {
        return Err(invalid(&format!(
            "requires a descriptive observation ({reason})"
        )));
    }
    builds.verify(row, &manifest.name, profile)?;
    let work = crate::compare::workload::verify_recorded(row)?;
    if let Some(reason) =
        crate::compare::plan::warmup_exclusion(row.lifecycle, work.inputs.warmup_iterations)
    {
        return Err(invalid(&reason));
    }
    super::evidence::validate_task(row, work).map_err(|detail| invalid(&detail))?;
    let proof = row
        .provenance
        .as_ref()
        .ok_or_else(|| invalid("missing provenance"))?;
    let limit = crate::validate::scenario_concurrency(
        family,
        work.inputs.requested_concurrency,
        manifest.scenarios.get(family),
    );
    if key.concurrency == 0
        || key.concurrency > limit
        || work.inputs.requested_concurrency == 0
        || key
            .settings_profile
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        || !work.service_options.is_empty()
    {
        return Err(invalid("missing profile or unsupported workload controls"));
    }
    for required in crate::compare::plan::required_guarantees(family, &manifest.name) {
        let label = required.label();
        let active = match required {
            DeclaredGuarantee::RespectsRobotsTxt => work.inputs.respect_robots,
            DeclaredGuarantee::NoBrowserOnHttp => !work.inputs.render_js,
            DeclaredGuarantee::ExecutesJavaScript => work.inputs.render_js,
            DeclaredGuarantee::ExtractsMainContent => work.inputs.extract_main_content,
        };
        if !active
            || !proof.required_guarantees.iter().any(|g| g == label)
            || !proof.declared_guarantees.iter().any(|g| g == label)
        {
            return Err(invalid(&format!("missing guarantee evidence for {label}")));
        }
    }
    Ok(limit)
}

pub(super) fn resolve_claims_manifest(
    req: &PublishRequest,
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
) -> Result<ClaimsManifest, PublishError> {
    // The runner writes this file before warm-up. Never infer the plan from
    // observed trials. Detecting replacement of every local copy requires an
    // independently preserved pre-run manifest or digest.
    let run_path = req.run_dir.join("trials.claims.json");
    let plan = read_claims_manifest(&run_path)?;
    let comparative = trials.iter().any(|t| t.is_active() && !t.is_descriptive());
    if report.claims_manifest.is_none() && (comparative || !plan.claims.is_empty()) {
        return Err(PublishError::MissingClaimsManifest {
            reason: "report.json has no predeclared campaign plan".to_owned(),
        });
    }
    for (name, copy) in [
        ("report.json", report.claims_manifest.as_ref()),
        ("inline claims manifest", req.claims_manifest.as_ref()),
    ] {
        if copy.is_some_and(|p| p != &plan) {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!("{name} differs from the pre-run trials.claims.json"),
            });
        }
    }
    if let Some(path) = &req.claims_manifest_path
        && path != &run_path
        && read_claims_manifest(path)? != plan
    {
        return Err(PublishError::InvalidClaimsEvidence {
            reason: format!(
                "{} differs from the pre-run trials.claims.json",
                path.display()
            ),
        });
    }
    if comparative {
        validate_confirmatory_plan(&plan, trials)
            .map_err(|reason| PublishError::InvalidClaimsEvidence { reason })?;
    } else if !plan.claims.is_empty() || !plan.planned_blocks.is_empty() {
        return Err(PublishError::InvalidClaimsEvidence {
            reason: "descriptive-only runs require an empty plan".to_owned(),
        });
    }
    Ok(plan)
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

pub(super) fn summarize_redo_disclosure(
    trials: &[Layer3TrialRecord],
) -> Result<RedoDisclosure, PublishError> {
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

fn read_profile_selection(
    run_dir: &Path,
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
    let crate::compare::CampaignSelection {
        profiles,
        configuration_digests,
    } = serde_json::from_slice(&raw).map_err(|err| PublishError::InvalidRunData {
        reason: format!("parsing `{}`: {err}", path.display()),
    })?;
    let count = profiles.len();
    let selected: BTreeSet<_> = profiles.into_iter().collect();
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
        if configuration_digests.get(name) != Some(&reviewed.config_digest) {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!(
                    "measured configuration digest for {arm} differs from the reviewed program at {path}"
                ),
            });
        }
    }
    Ok(selected)
}

fn pinned_capabilities(
    req: &PublishRequest,
    commit: &str,
    name: &str,
    git: &dyn super::GitInspector,
) -> Result<CompetitorManifest, PublishError> {
    use crate::competitor::COMPETITOR_MANIFEST_FILE;

    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || crate::compare::canonical_competitor_name(name) != name
    {
        return Err(PublishError::InvalidRunData {
            reason: format!("non-canonical tool `{name}` in trials.profiles.json"),
        });
    }
    let path = format!("goodfetch-bench/competitors/{name}/{COMPETITOR_MANIFEST_FILE}");
    let text = git
        .file_at_commit(&req.repo_root, commit, &path)?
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
    let selected = read_profile_selection(&req.run_dir, reviewed)?;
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
                    pinned_capabilities(req, &report.commit, &profile.rival, git)?,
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

/// Use the recorded site seed even when the publication command did not
/// supply it. A command-line seed can confirm a run, never relabel one.
pub(super) fn verified_site_seed(
    requested: Option<u64>,
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
) -> Result<u64, PublishError> {
    let mut seed = requested;
    let mut warm_sessions = BTreeSet::new();
    for row in trials.iter().filter(|row| row.is_active()) {
        let invalid = |field: &str| PublishError::InvalidRunData {
            reason: format!(
                "trial `{}` has incompatible {field} evidence",
                row.key.attempt_id
            ),
        };
        if row.key.campaign != report.campaign || row.key.campaign.trim().is_empty() {
            return Err(invalid("campaign"));
        }
        if row.key.host_id != report.host.host_hard_hash {
            return Err(invalid("host"));
        }
        if let Some(work) = row.provenance.as_ref().and_then(|p| p.workload.as_ref()) {
            let warmup = match row.lifecycle {
                crate::competitor::LifecycleKind::Warm => report.warmup_iterations_configured,
                crate::competitor::LifecycleKind::Cold => 0,
            };
            if work.inputs.warmup_iterations != warmup {
                return Err(invalid("warmup"));
            }
            if warmup > 0 {
                warm_sessions.insert((
                    &row.family,
                    &row.key.arm,
                    &row.key.workload_digest,
                    row.key.compile_axis,
                    row.key.guarantee_axis,
                    &row.key.allocator,
                ));
            }
            if seed.is_some_and(|known| known != work.inputs.seed) {
                return Err(invalid("site seed"));
            }
            seed = Some(work.inputs.seed);
        }
    }
    let required =
        (warm_sessions.len() as u64).saturating_mul(u64::from(report.warmup_iterations_configured));
    if report.warmup_iterations_discarded < required {
        return Err(PublishError::InvalidRunData {
            reason: format!(
                "insufficient warmup evidence for {} sessions",
                warm_sessions.len()
            ),
        });
    }
    // A standalone component baseline has no site. Keep the command's
    // normal reproduction default for that case only.
    Ok(seed.unwrap_or(crate::compare::DEFAULT_COMPARE_SEED))
}

pub(super) fn validate_report_and_trials(
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
    recomputed_views: &[CellThreePlusOneViews],
    min_blocks: usize,
) -> Result<ProvenanceAudit, PublishError> {
    if !report.publishable || !report.host.is_publishable() || !report.execution_class.publishable()
    {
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

    let active_trials: Vec<&Layer3TrialRecord> = trials.iter().filter(|t| t.is_active()).collect();
    if active_trials
        .iter()
        .all(|trial| trial.is_descriptive_site_ledger())
    {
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
    if !trial_blocks_by_cell.is_empty() && !provenance_audit.claim_eligible {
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

pub(super) fn validate_active_trials<'a>(
    active_trials: &[&'a Layer3TrialRecord],
) -> Result<BTreeMap<CellBlockKey<'a>, BTreeSet<u32>>, PublishError> {
    let mut trial_blocks_by_cell: BTreeMap<CellBlockKey<'a>, BTreeSet<u32>> = BTreeMap::new();
    for trial in active_trials {
        if trial.invalidates_campaign() {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "trial `{}` ({}/{}) invalidates the run (status={}, surviving_children={})",
                    trial.key.attempt_id,
                    trial.family,
                    trial.key.arm,
                    trial.invalidation.label(),
                    trial.surviving_children,
                ),
            });
        }
        let first_party = is_first_party_arm(super::types::measured_product_arm(&trial.key.arm));
        let w8_rung2_inconclusive_publishable = validate_w8_trial_for_publish(trial, first_party)?;
        // Keep the factual W8 checks, but diagnostic task and oracle failures
        // describe this observation only. The raw ledger preserves the verdict.
        if trial.is_descriptive() {
            continue;
        }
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
        if first_party
            && ((trial.has_oracle_failure() && !w8_rung2_inconclusive_publishable)
                || trial.false_success_count > 0
                || !trial.witness_eligibility.is_eligible())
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
        if cell.is_descriptive() {
            continue;
        }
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
