//! A measured profile is governed by the adapter at its source revision.

use std::path::Path;

use goodfetch_bench::competitor::{CompetitorManifest, LifecycleKind, RowClass};
use goodfetch_bench::release_gate::{
    ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    evaluate_release_gate_input_with_git, evaluate_release_gate_path,
    evaluate_release_gate_path_with_git,
};

use super::{
    ExecutionClass, FakeGitInspector, INTER_VERSION_COMMIT, PublishError, PublishRequest,
    VERSION_COMMIT, build_synthetic_run, previous::previous_release, publish_run_with_git,
    release_input, sample_host, setup_repo_competitors, write_campaign_with_selection,
};

const FOXHOUND_PATH: &str = "goodfetch-bench/competitors/foxhound/competitor.toml";
const FOXHOUND: &str = include_str!("../../../competitors/foxhound/competitor.toml");
const SPIDER_PATH: &str = "goodfetch-bench/competitors/spider/competitor.toml";
const SPIDER: &str = include_str!("../../../competitors/spider/competitor.toml");

fn replay(
    root: &Path,
    pinned: &str,
    checkout: &str,
    requested: u32,
) -> (PublishRequest, FakeGitInspector) {
    let mut req = PublishRequest::new(root.join("run"), root.join("repo"));
    req.version = Some("0.2.0".to_owned());
    let git = setup_repo_competitors(&req.repo_root, FakeGitInspector::standard(), VERSION_COMMIT)
        .with_file(VERSION_COMMIT, SPIDER_PATH, pinned)
        .with_file(VERSION_COMMIT, FOXHOUND_PATH, FOXHOUND);
    std::fs::write(req.repo_root.join(SPIDER_PATH), checkout).unwrap();
    let (mut report, mut trials) = build_synthetic_run(
        &req.run_dir,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.family == "raw");
    let plan = report.claims_manifest.as_mut().unwrap();
    plan.claims.retain(|claim| claim.family == "raw");
    plan.planned_blocks
        .retain(|block| block.family.as_deref() == Some("raw"));
    // Both arms ran at 16 workers. A request above that is valid only when
    // one measured manifest limits the common worker count to 16.
    for row in &mut trials {
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.inputs.requested_concurrency = requested;
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            row.key.workload_size.unwrap(),
            row.key.concurrency,
            row.network_profile,
            row.lifecycle,
            row.key.guarantee_axis,
        );
    }
    let digest = &trials[0].key.workload_digest;
    for claim in &mut plan.claims {
        claim.workload_digest = Some(digest.clone());
    }
    for block in &mut plan.planned_blocks {
        block.workload_digest.clone_from(digest);
    }
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = crate::common::fixture_warmups(&trials);
    let selection = git.selection(VERSION_COMMIT, &trials);
    write_campaign_with_selection(&req.run_dir, &report, &trials, &selection);
    (req, git)
}

fn spider_with(change: fn(&mut CompetitorManifest)) -> String {
    let mut spider: CompetitorManifest = toml::from_str(SPIDER).unwrap();
    change(&mut spider);
    toml::to_string(&spider).unwrap()
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::worker_limit(spider_with(|m| m.scenarios.get_mut("raw").unwrap().max_concurrency = Some(1)))]
#[case::guarantee(spider_with(|m| m.scenarios.get_mut("raw").unwrap().guarantees.clear()))]
#[case::allocator(spider_with(|m| m.build_variants.retain(|v| v.allocator != "mimalloc")))]
#[case::lifetime(spider_with(|m| m.lifecycles = vec![LifecycleKind::Cold]))]
#[case::supplementary_profile(spider_with(|m| {
    for variant in &mut m.build_variants {
        variant.row_class = RowClass::Supplementary;
    }
}))]
fn a_newer_checkout_cannot_expand_measured_capabilities(#[case] pinned: String) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git) = replay(tmp.path(), &pinned, SPIDER, 16);

    let result = publish_run_with_git(&req, &git);

    assert!(!req.repo_root.join("bench/results").exists());
    assert!(matches!(
        result,
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
}

fn archived_limit(root: &Path) -> (PublishRequest, FakeGitInspector) {
    let pinned = spider_with(|m| m.scenarios.get_mut("raw").unwrap().max_concurrency = Some(16));
    let checkout = spider_with(|m| m.scenarios.get_mut("raw").unwrap().max_concurrency = Some(1));
    replay(root, &pinned, &checkout, 32)
}

/// Covers: story:2-20
#[test]
fn a_newer_checkout_cannot_lower_the_measured_worker_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git) = archived_limit(tmp.path());

    let outcome = publish_run_with_git(&req, &git).unwrap();

    assert!(outcome.compare_dir.join("report.json").is_file());
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::absent(None)]
#[case::wrong_arm(Some(FOXHOUND))]
#[case::incomplete(Some("name = \"spider\""))]
fn a_local_manifest_cannot_replace_invalid_run_data(#[case] source: Option<&str>) {
    let tmp = tempfile::tempdir().unwrap();
    let (req, mut git) = replay(tmp.path(), SPIDER, SPIDER, 16);
    git.files
        .remove(&(VERSION_COMMIT.into(), SPIDER_PATH.into()))
        .unwrap();
    if let Some(text) = source {
        git = git.with_file(VERSION_COMMIT, SPIDER_PATH, text);
    }

    let result = publish_run_with_git(&req, &git);

    assert!(matches!(result, Err(PublishError::InvalidRunData { .. })));
    assert!(!req.repo_root.join("bench/results").exists());
}

fn gate_file(run: &Path) {
    let input = serde_json::json!({
        "candidate_version": "0.2.0",
        "candidate_trials_path": "trials.ndjson",
        "required_products": ["foxhound"],
        "required_families": {"foxhound": ["raw"]},
        "calibration_path": "calibration.toml",
    });
    std::fs::write(run.join("gate-input.json"), input.to_string()).unwrap();
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_cannot_issue_standings_for_an_unavailable_source_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, _) = replay(tmp.path(), SPIDER, SPIDER, 16);
    gate_file(&req.run_dir);

    let gate = evaluate_release_gate_path(&req.run_dir, ReleaseGateMode::Release);

    assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
    assert_eq!(gate.standings, []);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_uses_the_measured_worker_limit_when_the_checkout_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git) = archived_limit(tmp.path());
    gate_file(&req.run_dir);

    let gate = evaluate_release_gate_path_with_git(
        &req.run_dir,
        ReleaseGateMode::Release,
        &req.repo_root,
        &git,
    );

    assert_eq!(gate.decision, ReleaseGateDecisionKind::Pass);
    assert_eq!(gate.standings.len(), 3);
}

fn restricted_previous(root: &Path) -> (PublishRequest, FakeGitInspector, ReleaseGateInput) {
    let (req, git, report, trials) = previous_release(root);
    let mut previous: CompetitorManifest = toml::from_str(FOXHOUND).unwrap();
    previous
        .scenarios
        .get_mut("polite")
        .unwrap()
        .max_concurrency = Some(1);
    let git = git
        .with_file(VERSION_COMMIT, FOXHOUND_PATH, FOXHOUND)
        .with_file(
            INTER_VERSION_COMMIT,
            FOXHOUND_PATH,
            &toml::to_string(&previous).unwrap(),
        );
    let selection = git.selection(VERSION_COMMIT, &trials);
    write_campaign_with_selection(&req.run_dir, &report, &trials, &selection);
    let mut input = release_input(&report, &trials);
    input.required_products = vec!["foxhound".to_owned()];
    input.required_families = [("foxhound".to_owned(), vec!["polite".to_owned()])].into();
    (req, git, input)
}

/// Covers: story:2-20, story:2-22
#[test]
fn the_previous_release_cannot_borrow_the_candidates_capabilities() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, _) = restricted_previous(tmp.path());

    let published = publish_run_with_git(&req, &git);

    assert!(matches!(
        published,
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
    assert!(!req.repo_root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_checks_the_previous_build_against_its_own_capabilities() {
    let tmp = tempfile::tempdir().unwrap();
    let (req, git, input) = restricted_previous(tmp.path());

    let gate = evaluate_release_gate_input_with_git(
        &input,
        ReleaseGateMode::Release,
        &req.repo_root,
        &git,
    );

    assert_eq!(gate.standings, []);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
}
