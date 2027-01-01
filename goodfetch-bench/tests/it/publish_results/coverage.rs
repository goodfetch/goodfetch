//! Coverage metadata follows each scope even when its figures are withheld.

use super::{
    CompileAxis, ExecutionClass, FakeGitInspector, GuaranteeAxis, PublishRequest, VERSION_COMMIT,
    build_synthetic_run, build_views, publish_run_with_git, sample_host, setup_repo_competitors,
    write_campaign, write_campaign_with_selection,
};
use goodfetch_bench::compare::{RequestedRivalProfile, UnsupportedRivalRecord};
use goodfetch_bench::competitor::{CompetitorManifest, LifecycleKind};
use goodfetch_bench::views::ComputeRateCard;
use serde_json::{Value, json};

const NO_PEER: &str = "no peer with the same task, guarantees and lifecycle at this concurrency";
const SPIDER_PATH: &str = "goodfetch-bench/competitors/spider/competitor.toml";
const SPIDER_MANIFEST: &str = include_str!("../../../competitors/spider/competitor.toml");

/// Covers: story:2-20
#[rstest::rstest]
#[case::untouched("intact", Ok(0))]
#[case::lost_one_block("block", Err(()))]
#[case::lost_one_allocator("allocator", Err(()))]
#[case::swapped_allocator("swap", Err(()))]
#[case::wrong_work("workload", Err(()))]
#[case::wrong_count("total", Err(()))]
fn descriptive_trials_must_match_the_frozen_schedule(
    #[case] change: &str,
    #[case] expected: Result<usize, ()>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        3,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.key.arm == "spider" && row.key.compile_axis == CompileAxis::Peak);
    assert_eq!(trials.len(), 6);
    for row in &mut trials {
        row.key.settings_profile = Some("descriptive/matched".into());
        row.provenance.as_mut().unwrap().descriptive_reason = Some(NO_PEER.into());
    }
    report.claims_manifest = None;
    let selection = git.selection(VERSION_COMMIT, &trials);
    match change {
        "block" => {
            trials.pop().unwrap();
        }
        "allocator" => trials.retain(|row| row.key.allocator.as_deref() == Some("jemalloc")),
        "swap" => trials[0].key.allocator = Some("system".into()),
        "workload" => trials[0].key.concurrency += 1,
        "intact" | "total" => {}
        _ => unreachable!(),
    }
    report.total_trial_records = trials.len() + usize::from(change == "total");
    write_campaign_with_selection(&run, &report, &trials, &selection);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".into());
    let result = match publish_run_with_git(&req, &git) {
        Ok(outcome) => Ok(outcome.summary.standings.len()),
        Err(super::PublishError::InvalidRunData { .. }) => Err(()),
        Err(error) => panic!("unexpected failure: {error}"),
    };
    assert_eq!(result, expected);
}

/// Covers: story:2-20
#[test]
fn public_http_counts_keep_unknown_attempts_and_redirects_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        3,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.key.arm == "spider" && row.key.compile_axis == CompileAxis::Base);
    assert_eq!(trials.len(), 3);
    for row in &mut trials {
        row.key.settings_profile = Some("descriptive/matched".into());
        let proof = row.provenance.as_mut().unwrap();
        proof.descriptive_reason = Some(NO_PEER.into());
        let work = proof.workload.as_mut().unwrap();
        work.http_client = Some(
            serde_json::from_value(json!({
                "page_attempts": 1000,
                "budget_rejections": 0,
                "settings": {
                    "worker_limit": row.key.concurrency,
                    "page_budget": 1000,
                    "retry_limit": 0,
                    "client_scope": "job",
                    "policy_scope": "disabled"
                }
            }))
            .unwrap(),
        );
    }
    let missing = trials[2]
        .provenance
        .as_mut()
        .unwrap()
        .workload
        .as_mut()
        .unwrap();
    missing.http_client.as_mut().unwrap().page_attempts = None;
    report.claims_manifest = None;
    report.total_trial_records = trials.len();
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".into());
    req.publish_date = Some(super::IsoDate::parse("2026-12-20").unwrap());

    let held = publish_run_with_git(&req, &git).unwrap();
    assert!(held.summary.cells[0].views.is_none());
    let held_report = std::fs::read_to_string(held.compare_dir.join("report.md")).unwrap();
    assert!(!held_report.contains("page_attempts="));

    super::write_announced_spider_and_crawlee(&req.repo_root);
    let published = publish_run_with_git(&req, &git).unwrap();
    let cell = serde_json::to_value(&published.summary.cells[0]).unwrap();
    let http = &cell["views"]["http_client"];
    assert_eq!(http["jobs_with_settings"], 3);
    assert_eq!(http["settings"][0]["client_scope"], "job");
    assert_eq!(
        http["page_attempts"],
        json!({"reported_jobs":2, "total":2000})
    );
    assert_eq!(
        http["budget_rejections"],
        json!({"reported_jobs":3, "total":0})
    );
    assert_eq!(
        http["site_requests"],
        json!({"reported_jobs":3, "total":3300})
    );
    let report = std::fs::read_to_string(published.compare_dir.join("report.md")).unwrap();
    assert!(report.contains("page_attempts=2000 (2/3 jobs)"));
    assert!(report.contains("site_requests=3300 (3/3 jobs)"));
}

/// Covers: story:2-20
#[test]
fn the_reviewed_adapter_must_match_the_measured_program_even_at_the_same_version() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".into());
    let changed = git.with_file(
        VERSION_COMMIT,
        "goodfetch-bench/competitors/spider/adapter.rs",
        "fn main() { run_different_scheduler() }\n",
    );
    let result = publish_run_with_git(&req, &changed);
    assert!(matches!(
        result, Err(super::PublishError::InvalidClaimsEvidence { ref reason })
        if reason.contains("spider") && reason.contains("configuration digest")
    ));
}

/// Covers: story:2-20
#[test]
fn publication_requires_configuration_evidence_for_each_measured_program() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (_, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut selection = git.selection(VERSION_COMMIT, &trials);
    selection.configuration_digests.remove("spider").unwrap();
    selection.write(&run);
    let mut req = PublishRequest::new(run, root.clone());
    req.version = Some("0.2.0".into());

    let result = publish_run_with_git(&req, &git);
    assert!(matches!(
        result, Err(super::PublishError::InvalidClaimsEvidence { ref reason })
        if reason.contains("spider") && reason.contains("configuration digest")
    ));
    assert!(!root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::unsupported_lifecycle("valid")]
#[case::omission("omission")]
#[case::duplicate("duplicate")]
#[case::stale_reason("reason")]
#[case::relabelled("label")]
#[case::wrong_family("family")]
#[case::wrong_build("compile")]
#[case::wrong_guarantees("guarantee")]
#[case::unknown_scope("unknown")]
#[case::unregistered_scenario("unknown-family")]
#[case::wrong_axes("axes")]
#[case::removed_measurement("outside")]
#[case::noncanonical_alias("alias")]
#[case::repeated_selection("repeated")]
#[case::unselected("unselected")]
#[case::missing_selection("missing")]
#[case::supported_at_commit("supported")]
fn exclusions_require_the_exact_predeclared_profile_and_pinned_gap(#[case] change: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let mut spider: CompetitorManifest = toml::from_str(SPIDER_MANIFEST).unwrap();
    if change != "supported" {
        spider.lifecycles = vec![LifecycleKind::Warm];
    }
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT)
        .with_file(
            VERSION_COMMIT,
            SPIDER_PATH,
            &toml::to_string(&spider).unwrap(),
        );
    let (mut report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut gap = UnsupportedRivalRecord {
        profile: RequestedRivalProfile {
            rival: "spider".into(),
            family: "raw".into(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            lifecycle: LifecycleKind::Cold,
        },
        display_name: "Spider".into(),
        reason: "lifecycle `cold` is not supported by `spider`".into(),
    };
    let mut selected = gap.profile.clone();
    match change {
        "omission" | "valid" | "missing" | "supported" | "unselected" | "outside" | "repeated" => {}
        "duplicate" => report.unsupported_rivals.push(gap.clone()),
        "reason" => gap.reason = "obsolete excuse".into(),
        "label" => gap.display_name = "Different tool".into(),
        "family" => gap.profile.family = "browser".into(),
        "compile" => gap.profile.compile_axis = CompileAxis::Base,
        "guarantee" => gap.profile.guarantee_axis = GuaranteeAxis::Default,
        "axes" => report.axes.clear(),
        "unknown" | "alias" | "unknown-family" => {
            if change == "unknown-family" {
                selected.family = "fiction".into();
            } else {
                selected.rival = if change == "alias" {
                    "puppeteer-stagehand"
                } else {
                    "../spider"
                }
                .into();
            }
            gap.profile = selected.clone();
        }
        other => panic!("unknown change {other}"),
    }
    if change != "omission" {
        report.unsupported_rivals.push(gap);
    }
    let mut selection = git.selection(VERSION_COMMIT, &trials);
    match change {
        "outside" => selection.profiles = vec![selected],
        "repeated" => selection.profiles.extend([selected.clone(), selected]),
        "unselected" => {}
        _ => selection.profiles.push(selected),
    }
    write_campaign_with_selection(&run, &report, &trials, &selection);
    if change == "missing" {
        std::fs::remove_file(run.join("trials.profiles.json")).unwrap();
    }
    let mut req = PublishRequest::new(run, root.clone());
    req.version = Some("0.2.0".into());
    let outcome = publish_run_with_git(&req, &git);
    if change == "valid" {
        let output = outcome.expect("cold unavailable and warm measured at the same commit");
        let md = std::fs::read_to_string(output.compare_dir.join("report.md")).unwrap();
        assert!(md.contains("| raw | Spider (`spider`) | peak | matched | cold |"));
    } else {
        let error = outcome.expect_err("an inconsistent selection cannot be published");
        match error {
            super::PublishError::MissingRunArtifact { .. } if change == "missing" => {}
            super::PublishError::InvalidRunData { reason } if change != "missing" => {
                let expected = match change {
                    "alias" | "unknown" => "non-canonical",
                    "axes" | "unknown-family" => "unknown scenario",
                    "outside" => "measured outside",
                    "repeated" => "duplicate selection",
                    "supported" => "supported profile has no measured trial",
                    "compile" | "guarantee" | "family" | "duplicate" | "unselected" => {
                        "unselected or duplicate"
                    }
                    _ => "missing or inaccurate capability gap",
                };
                assert!(reason.contains(expected), "{change}: {reason}");
            }
            other => panic!("{change}: {other}"),
        }
        assert!(!root.join("bench/results").exists());
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn json_views_explain_scoped_work_without_an_optional_ledger() {
    for (arm, reason) in [
        (
            "lightpanda",
            "service API with a separate process and delivery boundary",
        ),
        ("camoufox", "different browser engine"),
        ("foxhound", NO_PEER),
    ] {
        let mut row =
            super::make_trial(VERSION_COMMIT, "rendered", arm, "1.0.0", 0, 100.0, 1, true);
        row.key.concurrency = 1;
        row.key.workload_size = Some(1);
        assert!(crate::common::capture_fixture_workload(&mut row));
        let p = row.provenance.as_mut().unwrap();
        p.descriptive_reason = Some(reason.into());
        let work = p.workload.as_mut().unwrap();
        work.inputs.requested_concurrency = 8;
        work.inputs
            .controls
            .insert("require_sandbox".into(), json!(true));
        let viewport = json!({"width": 1280, "height": 720});
        work.inputs
            .controls
            .insert("viewport".into(), viewport.clone());
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            1,
            1,
            row.network_profile,
            row.lifecycle,
            row.key.guarantee_axis,
        );
        let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();
        let data = serde_json::to_value(&views[0]).unwrap();
        assert_eq!(data["descriptive_reasons"], json!([reason]));
        assert_eq!(data["arm"], arm);
        assert_eq!(data["family"], "rendered");
        assert_eq!(data["concurrency"], 1);
        let job = &data["job_constraints"];
        assert_eq!(job["requested_concurrency"], 8);
        assert_eq!(job["requested_pages"], 1);
        assert_eq!(job["timeout_ms"], 30_000);
        assert_eq!(job["warmup_iterations"], 0);
        assert_eq!(job["render_js"], true);
        assert_eq!(job["controls"]["require_sandbox"], true);
        assert_eq!(job["controls"]["viewport"], viewport);
        assert!(job.get("adapter_reported_success").is_none());
        assert!(job.get("adapter_reported_browser_launch").is_none());
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn coverage_follows_active_jobs_and_rejects_mixed_inputs_for_one_digest() {
    let mut row = super::make_trial(
        VERSION_COMMIT,
        "browser",
        "collie",
        "1.0.0",
        0,
        100.0,
        1,
        true,
    );
    assert!(crate::common::capture_fixture_workload(&mut row));
    row.provenance.as_mut().unwrap().descriptive_reason = Some(NO_PEER.into());
    let mut archived = row.clone();
    archived.archived = true;
    archived.provenance.as_mut().unwrap().descriptive_reason = Some("old exclusion".into());
    let mut next = row.clone();
    next.key.block = 1;
    next.provenance
        .as_mut()
        .unwrap()
        .workload
        .as_mut()
        .unwrap()
        .adapter_reported_success = Some(false);
    let rate = ComputeRateCard::default_public();
    let mut records = [row, archived, next];
    let views = build_views(&records, &rate).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        serde_json::to_value(&views[0]).unwrap()["descriptive_reasons"],
        json!([NO_PEER])
    );
    records[2]
        .provenance
        .as_mut()
        .unwrap()
        .workload
        .as_mut()
        .unwrap()
        .inputs
        .timeout_ms += 1;
    let mixed = build_views(&records, &rate).expect("retain the cell for diagnosis");
    let data = serde_json::to_value(&mixed[0]).unwrap();
    assert_eq!(data["job_constraints"], json!({"status":"inconsistent"}));
}

/// Covers: story:2-20, story:2-22
#[test]
fn a_measured_profile_cannot_also_be_published_as_unsupported() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    report.unsupported_rivals.push(UnsupportedRivalRecord {
        profile: RequestedRivalProfile {
            rival: "spider".into(),
            family: "raw".into(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            lifecycle: LifecycleKind::Warm,
        },
        display_name: "Spider".into(),
        reason: "unavailable".into(),
    });
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root.clone());
    req.version = Some("0.2.0".into());
    let outcome = publish_run_with_git(&req, &git);
    assert!(
        matches!(outcome, Err(super::PublishError::InvalidRunData { reason })
        if reason.contains("spider") && reason.contains("measured"))
    );
    assert!(!root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[test]
fn unsupported_and_held_scopes_survive_publication_without_measurements() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        1,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.family == "browser");
    for row in &mut trials {
        row.verified_results = 1;
        row.key.settings_profile = Some("descriptive/matched".into());
        let p = row.provenance.as_mut().unwrap();
        p.descriptive_reason = Some(NO_PEER.into());
        let work = p.workload.as_mut().unwrap();
        work.inputs
            .controls
            .insert("viewport".into(), json!({"width":1280, "height":720}));
        if row.key.arm == "playwright" {
            work.traffic = Some(goodfetch_bench::types::SiteTraffic {
                total_requests: 912_345,
                ..Default::default()
            });
        }
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            1,
            1,
            row.network_profile,
            row.lifecycle,
            row.key.guarantee_axis,
        );
    }
    report.claims_manifest = None;
    report.total_trial_records = trials.len();
    report.unsupported_rivals = vec![UnsupportedRivalRecord {
        profile: RequestedRivalProfile {
            rival: "spider".into(),
            family: "browser".into(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            lifecycle: LifecycleKind::Cold,
        },
        display_name: "Spider".into(),
        reason: "HTTP only | no browser\nfor this profile".into(),
    }];
    let mut spider: CompetitorManifest = toml::from_str(SPIDER_MANIFEST).unwrap();
    spider
        .scenarios
        .get_mut("browser")
        .unwrap()
        .not_supported_reason = Some(report.unsupported_rivals[0].reason.clone());
    let git = git.with_file(
        VERSION_COMMIT,
        SPIDER_PATH,
        &toml::to_string(&spider).unwrap(),
    );
    let mut selection = git.selection(VERSION_COMMIT, &trials);
    selection
        .profiles
        .push(report.unsupported_rivals[0].profile.clone());
    write_campaign_with_selection(&run, &report, &trials, &selection);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".into());
    let output = publish_run_with_git(&req, &git).unwrap();
    for file in [
        output.result_dir.join("summary.json"),
        output.compare_dir.join("report.json"),
    ] {
        let doc: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(doc["unsupported_rivals"], json!(report.unsupported_rivals));
        assert_eq!(doc["standings"], json!([]));
        assert_eq!(doc["holm_family_size"], 0);
        let cells = doc["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 2);
        let held = cells.iter().find(|r| r["arm"] == "playwright").unwrap();
        assert_eq!(held["hold_label"], "held: not announced");
        assert_eq!(held["descriptive_reasons"], json!([NO_PEER]));
        assert_eq!(held["job_constraints"]["render_js"], true);
        assert!(held.get("views").is_none());
        assert!(held.get("completion_ci95").is_none());
        assert!(held["job_constraints"].get("traffic").is_none());
        assert!(
            held["job_constraints"]
                .get("adapter_reported_success")
                .is_none()
        );
    }
    let prose = std::fs::read_to_string(output.compare_dir.join("report.md")).unwrap();
    assert!(prose.contains("Unsupported"));
    assert!(prose.contains("| browser | Spider (`spider`) | peak | matched | cold |"));
    assert!(prose.contains("HTTP only \\| no browser for this profile"));
    let held = prose
        .lines()
        .find(|line| line.starts_with("| browser |") && line.contains("playwright"))
        .unwrap();
    assert!(held.contains(NO_PEER));
    assert!(held.contains("30000 ms"));
    assert!(held.contains("held: not announced"));
    assert!(held.contains("1280") && held.contains("720"));
    assert_eq!(held.matches(" | —").count(), 11);
    assert!(!prose.contains("912345"));
}

/// Covers: story:2-20, story:2-22
#[test]
fn competitor_only_observations_do_not_imply_a_goodfetch_measurement() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    super::write_announced_spider_and_crawlee(&root);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        1,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.key.arm == "playwright");
    assert_eq!(trials.len(), 1);
    let row = &mut trials[0];
    row.key.settings_profile = Some("descriptive/matched".into());
    row.provenance.as_mut().unwrap().descriptive_reason = Some(NO_PEER.into());
    report.claims_manifest = None;
    report.total_trial_records = 1;
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".into());
    req.publish_date = Some(super::IsoDate::parse("2026-12-20").unwrap());
    let outcome = publish_run_with_git(&req, &git).unwrap();
    assert!(
        outcome.summary.products.is_empty(),
        "{:?}",
        outcome.summary.products
    );
    assert_eq!(outcome.summary.cells[0].arm, "playwright");
    assert!(outcome.summary.cells[0].views.is_some());
    let report_md = std::fs::read_to_string(outcome.compare_dir.join("report.md")).unwrap();
    let index = std::fs::read_to_string(outcome.benchmarks_doc_path).unwrap();
    assert!(report_md.contains("**Products:** No Goodfetch product measured"));
    assert!(index.contains("No Goodfetch product measured"));
}
