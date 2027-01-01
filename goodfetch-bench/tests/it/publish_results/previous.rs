//! Interleaved previous-release evidence must produce the same Standing in
//! publication and release checks (ADR 0025).

use std::path::Path;

use goodfetch_bench::publish::{
    ArmProductKind, PublishError, PublishedConfigurations, PublishedTrialSummary,
};

use super::{
    CompetitiveReport, ExecutionClass, FakeGitInspector, HoldStatus, INTER_VERSION_COMMIT, IsoDate,
    Layer3TrialRecord, PublishRequest, PublishedCompareReport, ReleaseGateDecisionKind,
    ReleaseGateMode, StandingVerdict, VERSION_COMMIT, build_synthetic_run,
    evaluate_release_gate_input, make_trial, publish_run_with_git, release_input, sample_host,
    write_campaign, write_review_windows,
};

const PRIOR_ARM: &str = "foxhound@previous";
const PRIOR_VERSION: &str = "0.1.0";
const MANIFEST: &str = "goodfetch-bench/competitors/foxhound/competitor.toml";

pub(super) fn previous_release(
    dir: &Path,
) -> (
    PublishRequest,
    FakeGitInspector,
    CompetitiveReport,
    Vec<Layer3TrialRecord>,
) {
    let mut req = PublishRequest::new(dir.join("run"), dir.join("repo"));
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    write_review_windows(&req.repo_root, "repository_public_date = \"2026-12-01\"\n");
    let mut git = FakeGitInspector::standard().with_file(
        INTER_VERSION_COMMIT,
        MANIFEST,
        "name = \"foxhound\"\nversion = \"0.1.0\"\n",
    );
    git.version_commits
        .insert(PRIOR_VERSION.to_owned(), INTER_VERSION_COMMIT.to_owned());
    let mut host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
    host.soft
        .pinned_versions
        .insert(PRIOR_ARM.to_owned(), PRIOR_VERSION.to_owned());
    let (mut report, mut trials) =
        build_synthetic_run(&req.run_dir, VERSION_COMMIT, 12, host, true);
    trials.retain(|row| row.family == "polite" && row.key.arm == "foxhound");
    for block in 0..12 {
        let mut row = make_trial(
            INTER_VERSION_COMMIT,
            "polite",
            "foxhound",
            PRIOR_VERSION,
            block,
            500.0 + f64::from(block),
            10,
            true,
        );
        PRIOR_ARM.clone_into(&mut row.key.arm);
        row.key.attempt_id.push_str("-previous");
        let proof = row.provenance.as_mut().unwrap();
        proof.binary_sha256 = Some("sha256:prior-foxhound".to_owned());
        proof.binary_path = Some("/opt/previous/foxhound".to_owned());
        crate::common::capture_fixture_workload(&mut row);
        trials.push(row);
    }
    let plan = report.claims_manifest.as_mut().unwrap();
    plan.claims.retain(|claim| claim.family == "polite");
    plan.planned_blocks
        .retain(|block| block.family.as_deref() == Some("polite"));
    let claim = &mut plan.claims[0];
    PRIOR_ARM.clone_into(&mut claim.rival_arm);
    claim.rival_allocator.clone_from(&claim.candidate_allocator);
    claim.candidate_build = Some(VERSION_COMMIT.to_owned());
    claim.rival_build = Some(PRIOR_VERSION.to_owned());
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = crate::common::fixture_warmups(&trials);
    (req, git, report, trials)
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::interleaved("release-0.2.0")]
#[case::same_host_previous_campaign("release-0.1.0")]
fn published_previous_loss_matches_the_release_gate_with_no_external_rank_or_hold(
    #[case] campaign: &str,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, report, mut trials) = previous_release(tmp.path());
    for row in trials.iter_mut().filter(|row| row.key.arm == PRIOR_ARM) {
        campaign.clone_into(&mut row.key.campaign);
    }
    write_campaign(&req.run_dir, &report, &trials);
    let mut input = release_input(&report, &trials);
    input.required_products = vec!["foxhound".to_owned()];
    input.required_families = [("foxhound".to_owned(), vec!["polite".to_owned()])].into();
    let gate = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
    assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
    assert_eq!(gate.standings.len(), 1, "{:?}", gate.blocking_reasons);
    assert_eq!(gate.standings[0].verdict, StandingVerdict::Behind);
    assert!(
        gate.behind_competitors.is_empty(),
        "{:?}",
        gate.behind_competitors
    );

    let out = publish_run_with_git(&req, &git).unwrap();
    let public: PublishedCompareReport =
        serde_json::from_slice(&std::fs::read(out.compare_dir.join("report.json")).unwrap())
            .unwrap();
    assert_eq!(public.standings.len(), 1);
    let row = &public.standings[0];
    assert_eq!(row.rival_arm, PRIOR_ARM);
    assert_eq!(row.hold_status, HoldStatus::Published);
    assert_eq!(row.candidate_build.as_deref(), Some(VERSION_COMMIT));
    assert_eq!(row.rival_build.as_deref(), Some(PRIOR_VERSION));
    assert_eq!(row.standing.as_ref(), Some(&gate.standings[0]));
    assert!(
        public.best_rival_conclusions.is_empty(),
        "{:?}",
        public.best_rival_conclusions
    );
    assert!(public.pareto_frontier_conclusions.iter().all(|scope| {
        scope
            .frontier_arms
            .iter()
            .all(|arm| !arm.contains("@previous"))
    }));
    let configs: PublishedConfigurations =
        serde_json::from_slice(&std::fs::read(out.result_dir.join("configurations.json")).unwrap())
            .unwrap();
    let previous = configs
        .arms
        .iter()
        .find(|cfg| cfg.arm == PRIOR_ARM)
        .unwrap();
    assert_eq!(previous.product, ArmProductKind::Foxhound);
    assert_eq!(previous.version, PRIOR_VERSION);
    assert_eq!(previous.manifest_path.as_deref(), Some(MANIFEST));
    assert_eq!(previous.hold_status, HoldStatus::Published);
    let raw: PublishedTrialSummary =
        serde_json::from_slice(&std::fs::read(out.compare_dir.join("trials.json")).unwrap())
            .unwrap();
    let historical = raw
        .published_trials
        .iter()
        .find(|row| row.key.arm == PRIOR_ARM)
        .unwrap();
    assert_eq!(historical.key.campaign, campaign);
    assert_eq!(historical.key.commit, INTER_VERSION_COMMIT);
}

/// Covers: story:2-20, story:2-22
#[test]
fn previous_release_false_success_is_a_product_correctness_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, report, mut trials) = previous_release(tmp.path());
    let row = trials
        .iter_mut()
        .find(|row| row.key.arm == PRIOR_ARM)
        .unwrap();
    row.verified_results = 0;
    row.same_work_ok = false;
    row.oracle_ok = false;
    row.false_success_count = 1;
    write_campaign(&req.run_dir, &report, &trials);
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "product_correctness_failure")
    );
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::FailedSameWork { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::candidate_source("same")]
#[case::wrong_base_product("foreign")]
#[case::external_previous("competitor")]
#[case::different_previous_pin("pin")]
#[case::different_candidate_pin("candidate-pin")]
fn only_matching_predeclared_previous_pairs_are_publishable(#[case] change: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, mut report, mut trials) = previous_release(tmp.path());
    let claim = &mut report.claims_manifest.as_mut().unwrap().claims[0];
    match change {
        "same" => {
            for row in trials.iter_mut().filter(|row| row.key.arm == PRIOR_ARM) {
                VERSION_COMMIT.clone_into(&mut row.key.commit);
                crate::common::fixture_product_build(&row.key, row.provenance.as_mut().unwrap());
            }
        }
        "foreign" => claim.rival_arm = "collie@previous".to_owned(),
        "competitor" => claim.rival_arm = "spider@previous".to_owned(),
        "pin" => {
            report
                .host
                .soft
                .pinned_versions
                .insert(PRIOR_ARM.to_owned(), "0.3.0".to_owned());
        }
        "candidate-pin" => {
            report
                .host
                .soft
                .pinned_versions
                .insert("foxhound".to_owned(), "2.1.0".to_owned());
        }
        _ => unreachable!(),
    }
    write_campaign(&req.run_dir, &report, &trials);
    let result = publish_run_with_git(&req, &git);
    assert!(
        matches!(result, Err(PublishError::InvalidClaimsEvidence { .. })),
        "{change}: {:?}",
        result.err()
    );
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn previous_release_cannot_mix_source_commits_within_a_cell() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, report, mut trials) = previous_release(tmp.path());
    let row = trials
        .iter_mut()
        .find(|row| row.key.arm == PRIOR_ARM)
        .unwrap();
    "8765abcd".clone_into(&mut row.key.commit);
    write_campaign(&req.run_dir, &report, &trials);
    // The executable now attests its own source before the block join runs.
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidClaimsEvidence { reason }) if reason.contains("commit_sha")
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn missing_previous_block_cannot_be_ignored_at_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, mut report, mut trials) = previous_release(tmp.path());
    trials.retain(|row| !(row.key.arm == PRIOR_ARM && row.key.block == 0));
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = crate::common::fixture_warmups(&trials);
    write_campaign(&req.run_dir, &report, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InsufficientTrials {
            found_blocks: 11,
            required_blocks: 12,
            ..
        })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn previous_release_tag_must_match_the_measured_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, mut git, report, trials) = previous_release(tmp.path());
    git.version_commits
        .insert(PRIOR_VERSION.to_owned(), VERSION_COMMIT.to_owned());
    write_campaign(&req.run_dir, &report, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidCommit { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::inline(false)]
#[case::separate_ledger(true)]
fn previous_campaign_must_match_guarantees_after_pairing(#[case] separate: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, report, mut trials) = previous_release(tmp.path());
    for row in trials.iter_mut().filter(|row| row.key.arm == PRIOR_ARM) {
        row.key.campaign = "release-0.1.0".to_owned();
        row.provenance
            .as_mut()
            .unwrap()
            .declared_guarantees
            .push("extracts-main-content".to_owned());
    }
    write_campaign(&req.run_dir, &report, &trials);
    let mut input = release_input(&report, &trials);
    input.required_products = vec!["foxhound".to_owned()];
    input.required_families = [("foxhound".to_owned(), vec!["polite".to_owned()])].into();
    if separate {
        (input.candidate_trials, input.previous_release_trials) =
            trials.into_iter().partition(|row| row.key.arm != PRIOR_ARM);
        for row in &mut input.previous_release_trials {
            "foxhound".clone_into(&mut row.key.arm);
        }
    }
    let gate = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "provenance_missing_declared_guarantees"),
        "{:?}",
        gate.blocking_reasons
    );
    assert!(gate.standings.is_empty(), "{:?}", gate.standings);
    assert!(
        !gate
            .blocking_reasons
            .iter()
            .any(|reason| reason.kind == "performance_regression")
    );
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidProvenance { .. })
    ));
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::different_host("host")]
#[case::empty_campaign("blank")]
#[case::spliced_campaign("split")]
fn previous_campaign_pairing_requires_one_matching_source(#[case] change: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, report, mut trials) = previous_release(tmp.path());
    for row in trials.iter_mut().filter(|row| row.key.arm == PRIOR_ARM) {
        row.key.campaign = "release-0.1.0".to_owned();
        match change {
            "host" => row.key.host_id.push_str("-other"),
            "blank" => row.key.campaign.clear(),
            "split" if row.key.block == 0 => row.key.campaign.push_str("-other"),
            "split" => (),
            _ => unreachable!(),
        }
    }
    write_campaign(&req.run_dir, &report, &trials);
    let mut input = release_input(&report, &trials);
    input.required_products = vec!["foxhound".to_owned()];
    input.required_families = [("foxhound".to_owned(), vec!["polite".to_owned()])].into();
    let gate = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
    assert!(gate.standings.is_empty(), "{:?}", gate.blocking_reasons);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidRunData { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn ordinary_competitors_cannot_use_another_harness_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut req = PublishRequest::new(tmp.path().join("run"), tmp.path().join("repo"));
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    write_review_windows(&req.repo_root, "repository_public_date = \"2026-12-01\"\n");
    let (report, mut trials) = build_synthetic_run(
        &req.run_dir,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    for row in trials.iter_mut().filter(|row| row.key.arm == "spider") {
        INTER_VERSION_COMMIT.clone_into(&mut row.key.commit);
    }
    write_campaign(&req.run_dir, &report, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &FakeGitInspector::standard()),
        Err(PublishError::InvalidCommit { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::subsequent_minor("0.3.0")]
#[case::double_digit_minor("0.10.0")]
#[case::subsequent_major("1.0.0")]
fn a_newer_release_is_never_an_earlier_baseline(#[case] future: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, mut git, mut report, mut trials) = previous_release(tmp.path());
    for row in trials.iter_mut().filter(|row| row.key.arm == PRIOR_ARM) {
        future.clone_into(&mut row.key.product_version);
        crate::common::fixture_product_build(&row.key, row.provenance.as_mut().unwrap());
    }
    git.version_commits
        .insert(future.to_owned(), INTER_VERSION_COMMIT.to_owned());
    report
        .host
        .soft
        .pinned_versions
        .insert(PRIOR_ARM.to_owned(), future.to_owned());
    report.claims_manifest.as_mut().unwrap().claims[0].rival_build = Some(future.to_owned());
    write_campaign(&req.run_dir, &report, &trials);
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_previous_build")
    );
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn harness_correction_cannot_count_the_original_tag_as_a_previous_release() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, mut report, mut trials) = previous_release(tmp.path());
    report.commit = super::HARNESS_FIX_COMMIT.to_owned();
    for row in &mut trials {
        if row.key.arm == PRIOR_ARM {
            VERSION_COMMIT.clone_into(&mut row.key.commit);
            "0.2.0".clone_into(&mut row.key.product_version);
        } else {
            super::HARNESS_FIX_COMMIT.clone_into(&mut row.key.commit);
        }
        crate::common::fixture_product_build(&row.key, row.provenance.as_mut().unwrap());
    }
    report
        .host
        .soft
        .pinned_versions
        .insert(PRIOR_ARM.to_owned(), "0.2.0".to_owned());
    let claim = &mut report.claims_manifest.as_mut().unwrap().claims[0];
    claim.candidate_build = Some(super::HARNESS_FIX_COMMIT.to_owned());
    claim.rival_build = Some("0.2.0".to_owned());
    write_campaign(&req.run_dir, &report, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidCommit { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}
