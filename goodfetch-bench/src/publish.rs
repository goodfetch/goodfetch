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
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench publish is a synchronous CLI command reading run folders, running git, and writing published artifacts (STYLE.md)"
)]

mod assets;
mod builds;
mod conclusions;
mod evidence;
mod four_level;
mod git;
mod lockfile;
mod nutrition;
mod pareto;
mod price_table;
mod render;
mod review;
mod schema;
mod selection;
mod types;
mod validation;

pub use assets::redact_trace_content;
pub use four_level::{
    AxisSymmetry, BenchmarkMappingLevel, FOUR_LEVEL_SCHEMA_VERSION, FourLevelBenchmarkView,
    Level2CapabilityView, Level3EndToEndView, Level3JobAxisSummary, classify_cell_level,
};
pub use git::{GitInspector, SystemGitInspector, normalize_git_rel_path};
pub(crate) use lockfile::competitor_config_digest_at_commit;
pub use lockfile::{compute_competitor_config_digest, compute_config_digest_from_parts};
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
pub use render::regenerate_benchmarks_page;
pub use review::{HoldStatus, ReviewWindowEntry, ReviewWindowsRegistry};
pub use schema::{
    ArmProductKind, BestRivalConclusion, ClaimDirection, ClaimInference, DependentConclusionStatus,
    HarnessCorrection, ParetoFrontierConclusion, PublishOutcome, PublishRequest,
    PublishedArmConfiguration, PublishedCellRow, PublishedClaim, PublishedCompareReport,
    PublishedConfigurations, PublishedStandingRow, PublishedSummary, PublishedTrialSummary,
    PublishedVerdicts, RedoDisclosure, ReleaseAssetEntry, ReleaseAssetKind, ReleaseAssetManifest,
};
pub use types::{
    CommitSha, IsoDate, PublishError, PublishTarget, PublishVersion, is_first_party_arm,
    is_harness_only_path, product_display_name, sha256_prefixed,
};

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use assets::stage_release_assets;
pub(crate) use builds::{validate_previous_builds, validate_previous_campaigns};
pub use conclusions::CellEligibilityKey;
use conclusions::{
    ConclusionScopeKey, arm_variant_label, build_best_rival_conclusions, build_published_cells,
    build_published_claims, build_published_standings, build_published_trial_summary,
    collect_ineligible_rival_cells, collect_products_reached, is_recovery_excluded,
};
pub(crate) use conclusions::{rival_cell_comparable, rival_correctness_failed};
use lockfile::verify_competitor_locks_and_digests;
use render::{
    format_completion_with_ci, format_feasibility_label, format_memory_metric_mib,
    format_size_label, render_compare_report_markdown,
};
pub(crate) use validation::validate_confirmatory_plan;
use validation::{
    load_run_artifacts, require_publish_calibration, resolve_claims_manifest,
    resolve_publish_price_table, summarize_redo_disclosure, validate_report_and_trials,
};

use crate::calibration::MarginConvention;
use crate::stats::{
    MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, StandingComparison,
    audit_spider_http_claims_primary, compare_campaign_claims,
};
use crate::views::build_views;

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
/// machine-identity, same-work, lockfile-pin or review-window failure.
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
    let today = IsoDate::today_utc();
    let publish_date = req.publish_date.unwrap_or(today);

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
    let claims_manifest = &resolve_claims_manifest(req, &report, &trials)?;
    let shipped = builds::verified_disclosures(&report, &trials)?;
    let paired = builds::pairing_trials(&report, &trials)?;
    let holm_family_size = claims_manifest.claims.len();
    let price_table = resolve_publish_price_table(req, &report)?;
    let effective_rate_card = price_table.to_rate_card();
    let effective_min_blocks = req
        .min_blocks
        .max(crate::stats::confirmatory_block_floor(
            holm_family_size,
            calibration.alpha,
        ))
        .max(usize::try_from(calibration.blocks).unwrap_or(MIN_EXPLORATORY_BLOCKS));
    let recomputed_views =
        build_views(&trials, &effective_rate_card).map_err(|err| PublishError::InvalidRunData {
            reason: format!("recomputing derived views from raw trials: {err}"),
        })?;
    let redo_disclosure = summarize_redo_disclosure(&trials)?;
    let provenance_audit =
        validate_report_and_trials(&report, &paired, &recomputed_views, effective_min_blocks)?;
    let proving_ground_seed =
        validation::verified_site_seed(req.proving_ground_seed, &report, &paired)?;

    // 4. Validate commit, active trial commit consistency, and harness-only diff rule.
    let sources = builds::RunSources::verify(&report.commit, &trials, claims_manifest)?;
    let (version_str, folder_name, release_tag, harness_correction) = match &target {
        PublishTarget::Version(version) => {
            let version_commit = git.version_commit(&req.repo_root, version)?;
            if let Some(prior) = &sources.previous
                && prior.commit.matches(&version_commit)
            {
                return Err(PublishError::InvalidCommit {
                    commit: prior.commit.as_str().to_owned(),
                    reason: format!("previous baseline is the candidate release v{version}"),
                });
            }
            let run_commit = &sources.current;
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
    let spider_primary_violations = audit_spider_http_claims_primary(claims_manifest);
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
    let recomputed_standings = if claims_manifest.claims.is_empty() {
        Vec::new()
    } else {
        compare_campaign_claims(&paired, claims_manifest, &stats_cfg).map_err(|err| {
            PublishError::InvalidClaimsEvidence {
                reason: err.to_string(),
            }
        })?
    };

    // 5. Verify versions against the manifests and lockfiles at each build's commit,
    //    and compute each arm's canonical config digest (excluding version bumps).
    let arm_configs = verify_competitor_locks_and_digests(
        &req.repo_root,
        &sources,
        &report.host,
        &recomputed_views,
        &recomputed_standings,
        &trials,
        git,
    )?;

    let unsupported_rivals =
        selection::verified_unsupported_profiles(req, &report, &trials, &arm_configs, git)?;

    // 6. The first 14 days cover the entire report. Later holds apply per arm.
    let review_registry = ReviewWindowsRegistry::load(&req.repo_root)?;
    review_registry.require_initial_review(publish_date, today)?;
    let mut arm_holds: BTreeMap<String, HoldStatus> = BTreeMap::new();
    let mut published_arm_configs: Vec<PublishedArmConfiguration> = Vec::new();
    for (arm, info) in &arm_configs {
        let hold_status = review_registry.evaluate(arm, &info.config_digest, publish_date);
        arm_holds.insert(arm.clone(), hold_status);
        published_arm_configs.push(PublishedArmConfiguration {
            arm: arm.clone(),
            product: ArmProductKind::from_arm(types::measured_product_arm(arm)),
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
            proving_ground_seed,
            host: &report.host,
            shipped: &shipped,
            calibration: &calibration,
            price_table: &price_table,
            redo_disclosure: &redo_disclosure,
            claims_manifest,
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
        proving_ground_seed,
        cells: cells.clone(),
        unsupported_rivals: unsupported_rivals.clone(),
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
        proving_ground_seed,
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
        unsupported_rivals,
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
    use super::validation::validate_active_trials;
    use super::*;
    use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use crate::trial_schema::Layer3TrialRecord;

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

    #[rstest::rstest]
    #[case::collie("collie@previous", Some("Goodfetch Collie"))]
    #[case::foxhound("foxhound@previous", Some("Goodfetch Foxhound"))]
    #[case::foreign("spider@previous", None)]
    #[case::repeated("foxhound@previous@previous", None)]
    fn previous_baselines_retain_their_product_without_becoming_candidates(
        #[case] arm: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(product_display_name(arm), expected);
        assert!(!is_first_party_arm(arm));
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
