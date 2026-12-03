//! The budget check (ADR 0061; TESTING.md, Time budgets): `xtask budgets`
//! reads each job's last 20 runs in its own tier from the results store,
//! compares their median with the Time budgets table and opens or updates one
//! `needs-triage` issue per breached suite or job, with the 20 durations. It
//! never fails a run.

use rstest::rstest;
use serde_json::{Value, json};

use crate::common::github::{GitHub, Request};
use crate::common::store::{Attempt, STORE, job, with, write_store};
use crate::common::workspace::{Outcome, Workspace, finding};

const ISSUES: &str = "/repos/goodfetch/goodfetch/issues";
const NEEDS_TRIAGE: &str =
    "/repos/goodfetch/goodfetch/issues?labels=needs-triage&state=all&per_page=100&page=1";

const PULL_REQUEST: &str = ".github/workflows/pull-request.yml";
const RELEASE_SUITE: &str = ".github/workflows/release-suite.yml";

/// The file of TESTING.md's section that holds the table of time budgets.
const BUDGETS_FILE: &str = "docs/testing/suites-commands-and-time-budgets.md";

/// The repository's own table, so a reworded table of time budgets fails
/// these tests rather than leaving the check with nothing to compare.
const TABLE: &str = include_str!("../../../docs/testing/suites-commands-and-time-budgets.md");

const HOSTED: &[&str] = &["ubuntu-24.04"];
const SELF_HOSTED: &[&str] = &["self-hosted", "macOS"];

/// A finished, successful job named `name` that ran `minutes` from
/// `started_at`.
fn named_job(name: &str, labels: &[&str], minutes: u64, started_at: &str) -> Value {
    let started: jiff::Timestamp = started_at.parse().unwrap();
    let completed = started + jiff::SignedDuration::from_secs(i64::try_from(minutes * 60).unwrap());
    with(
        with(job(labels, minutes * 60, started_at), "job", json!(name)),
        "completed_at",
        json!(completed.to_string()),
    )
}

/// The start of run `run`: one a day from 2026-09-01, 08:00 UTC.
fn started_at(run: u64) -> &'static str {
    let day = jiff::civil::date(2026, 9, 1)
        .checked_add(jiff::Span::new().days(i64::try_from(run).unwrap()))
        .unwrap();
    Box::leak(format!("{day}T08:00:00Z").into_boxed_str())
}

/// Run `run` of `workflow`, started by `event`, with `jobs`.
fn run_of(workflow: &'static str, event: &'static str, run: u64, jobs: Vec<Value>) -> Attempt {
    let mut attempt = Attempt::new(run, started_at(run));
    attempt.workflow = workflow;
    attempt.event = event;
    attempt.jobs = jobs;
    attempt
}

/// Runs 1 to `count` of the Release suite, each with one hosted cell
/// `linux-x64-gnu` that ran `minutes(run)`.
fn release_runs(count: u64, minutes: impl Fn(u64) -> u64) -> Vec<Attempt> {
    (1..=count)
        .map(|run| {
            run_of(
                RELEASE_SUITE,
                "workflow_dispatch",
                run,
                vec![named_job(
                    "linux-x64-gnu",
                    HOSTED,
                    minutes(run),
                    started_at(run),
                )],
            )
        })
        .collect()
}

/// GitHub with `issues` labelled `needs-triage`.
fn github(issues: &str) -> GitHub {
    GitHub::serving(&[
        (NEEDS_TRIAGE, issues),
        (&format!("POST {ISSUES}"), r#"{ "number": 41 }"#),
        (&format!("PATCH {ISSUES}/7"), r#"{ "number": 7 }"#),
    ])
}

fn budgets(workspace: &Workspace, github: &GitHub) -> Outcome {
    workspace.xtask(&[
        "budgets",
        "--store",
        STORE,
        "--repository",
        "goodfetch/goodfetch",
        "--api-url",
        github.url(),
    ])
}

fn workspace_with(attempts: &[Attempt]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(BUDGETS_FILE, TABLE.as_bytes());
    write_store(&workspace, attempts);
    workspace
}

fn json_body(request: &Request) -> Value {
    serde_json::from_str(&request.body).unwrap()
}

/// The marker line of each issue body the check wrote.
fn markers(writes: &[Request]) -> Vec<String> {
    writes
        .iter()
        .map(|request| {
            json_body(request)["body"]
                .as_str()
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .to_owned()
        })
        .collect()
}

/// The runs an issue body lists, from the first cell of each row of its
/// table of durations.
fn listed_runs(body: &str) -> Vec<u64> {
    body.lines()
        .filter_map(|line| line.strip_prefix("| ")?.split(' ').next()?.parse().ok())
        .collect()
}

#[test]
fn job_over_its_budget_opens_one_needs_triage_issue_with_its_last_20_durations() {
    let workspace = workspace_with(&release_runs(21, |_| 50));
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(writes[0].path, ISSUES);
    let body = json_body(&writes[0]);
    assert_eq!(body["labels"], json!(["needs-triage"]));
    assert_eq!(
        markers(&writes),
        vec![
            "<!-- goodfetch-results: needs-triage time-budget job release-suite.yml linux-x64-gnu -->"
        ]
    );
    assert_eq!(
        listed_runs(body["body"].as_str().unwrap()),
        (2..=21).rev().collect::<Vec<u64>>()
    );
}

#[test]
fn second_breach_updates_its_open_issue() {
    let workspace = workspace_with(&release_runs(20, |_| 50));
    let github = github(
        r#"[ { "number": 7, "state": "open", "closed_at": null,
               "body": "<!-- goodfetch-results: needs-triage time-budget job release-suite.yml linux-x64-gnu -->\nan earlier breach" } ]"#,
    );

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "PATCH");
    assert_eq!(writes[0].path, format!("{ISSUES}/7"));
    assert_eq!(
        listed_runs(json_body(&writes[0])["body"].as_str().unwrap()).len(),
        20
    );
}

/// The budget is a median: half the runs may pass it.
#[rstest]
#[case::every_run_within(|_| 40)]
#[case::median_at_the_budget(|run| if run % 2 == 0 { 44 } else { 46 })]
#[case::only_the_runs_before_the_last_20_over(|run| if run <= 10 { 90 } else { 40 })]
fn job_within_its_budget_opens_nothing(#[case] minutes: fn(u64) -> u64) {
    let workspace = workspace_with(&release_runs(30, minutes));
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(github.writes(), vec![]);
}

#[test]
fn median_past_the_budget_opens_an_issue() {
    let workspace = workspace_with(&release_runs(20, |run| if run <= 11 { 46 } else { 44 }));
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(github.writes().len(), 1);
}

/// A released minor whose skew checks pass the job budget opens its issue,
/// and no minor is dropped (ADR 0066).
#[test]
fn skew_job_past_its_budget_opens_its_own_issue() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let job = |name, minutes| named_job(name, HOSTED, minutes, started_at(run));
            run_of(
                RELEASE_SUITE,
                "workflow_dispatch",
                run,
                vec![
                    job("linux-x64-gnu skew 1.1", 44),
                    job("linux-x64-gnu skew 1.2", 46),
                ],
            )
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        markers(&github.writes()),
        [
            "<!-- goodfetch-results: needs-triage time-budget job release-suite.yml linux-x64-gnu skew 1.2 -->"
        ]
    );
}

/// Cells on the owner's machine keep the 90-minute job cap and stay out of
/// the Release budgets (TESTING.md, Time budgets).
#[test]
fn release_cell_on_the_owners_machine_is_kept_out_of_the_budgets() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            run_of(
                RELEASE_SUITE,
                "workflow_dispatch",
                run,
                vec![named_job("macos-arm64", SELF_HOSTED, 80, started_at(run))],
            )
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(github.writes(), vec![]);
}

/// The pull-request tier's hosted jobs run on GitHub's standard runners
/// (ADR 0135's amendment of 2026-11-22), where its budgets are measured.
fn pull_request_runs(jobs: impl Fn(&'static str) -> Vec<Value>) -> Vec<Attempt> {
    (1..=20)
        .map(|run| run_of(PULL_REQUEST, "pull_request", run, jobs(started_at(run))))
        .collect()
}

#[rstest]
#[case::quick_suite_job_past_10_minutes(
    |start| vec![named_job("quick (quick)", HOSTED, 11, start)],
    "time-budget job pull-request.yml quick (quick)",
)]
#[case::pre_merge_shard_past_15_minutes(
    |start| vec![named_job("pre-merge shard (1)", HOSTED, 16, start)],
    "time-budget job pull-request.yml pre-merge shard (1)",
)]
#[case::all_green_past_20_minutes_from_the_first_jobs_start(
    |start| vec![
        named_job("pre-merge build", HOSTED, 14, start),
        named_job("all green", HOSTED, 7, &later(start, 14)),
    ],
    "time-budget suite Pre-merge",
)]
fn pull_request_tier_over_its_budget_opens_its_issue(
    #[case] jobs: fn(&'static str) -> Vec<Value>,
    #[case] key: &str,
) {
    let workspace = workspace_with(&pull_request_runs(jobs));
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        markers(&github.writes()),
        vec![format!("<!-- goodfetch-results: needs-triage {key} -->")]
    );
}

#[test]
fn release_group_past_60_minutes_opens_its_issue() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let start = started_at(run);
            run_of(
                RELEASE_SUITE,
                "workflow_dispatch",
                run,
                vec![
                    named_job("plan", HOSTED, 1, start),
                    named_job("linux-x64-gnu", HOSTED, 40, &later(start, 1)),
                    named_job("windows-x64", HOSTED, 40, &later(start, 25)),
                ],
            )
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        markers(&github.writes()),
        vec!["<!-- goodfetch-results: needs-triage time-budget suite Release -->"]
    );
}

/// `start` plus `minutes`, RFC 3339.
fn later(start: &str, minutes: i64) -> String {
    let start: jiff::Timestamp = start.parse().unwrap();
    (start + jiff::SignedDuration::from_mins(minutes)).to_string()
}

#[test]
fn tier_without_a_budget_row_is_reported_and_fails_nothing() {
    let workspace = workspace_with(&release_runs(20, |_| 50));
    workspace.edit(
        BUDGETS_FILE,
        "| Release | Merge queue | ≤ 60 min per group, each job ≤ 45 min | 90 min per job, 120 min for the queue |\n",
        "",
    );
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        outcome.notes(),
        vec![finding("missing-budget", "Release, Merge queue")]
    );
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(github.writes(), vec![]);
}

/// The repository's table names every budget the tiers need, so the check
/// reports none missing.
#[test]
fn the_table_in_testing_md_has_every_budget_the_tiers_need() {
    let workspace = workspace_with(&[]);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.notes(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
}

/// A run whose last job ends before its first starts has no group time: it
/// is left out with a note, never counted as 0 s, which would pull the
/// median under its budget.
#[test]
fn run_ending_before_it_starts_is_left_out_of_the_group_median() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let start = started_at(run);
            let jobs = if run <= 10 {
                vec![
                    named_job("plan", HOSTED, 1, start),
                    named_job("linux-x64-gnu", HOSTED, 40, &later(start, 1)),
                    named_job("windows-x64", HOSTED, 40, &later(start, 30)),
                ]
            } else {
                vec![with(
                    named_job("linux-x64-gnu", HOSTED, 40, start),
                    "completed_at",
                    json!(later(start, -5)),
                )]
            };
            run_of(RELEASE_SUITE, "workflow_dispatch", run, jobs)
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        outcome.notes(),
        (11..=20)
            .map(|run| finding("negative-span", &format!("Release, run {run}")))
            .collect::<Vec<_>>()
    );
    let writes = github.writes();
    assert_eq!(
        markers(&writes),
        vec!["<!-- goodfetch-results: needs-triage time-budget suite Release -->"]
    );
    assert_eq!(
        listed_runs(json_body(&writes[0])["body"].as_str().unwrap()),
        (1..=10).rev().collect::<Vec<u64>>()
    );
}

/// Failed jobs are preserved in the all-attempts distribution alongside
/// passed-only instead of being silently dropped (survivor bias, spec #4185).
#[test]
fn failed_jobs_are_included_in_all_attempts_and_reported_beside_passed_only() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let mut job = named_job(
                "linux-x64-gnu",
                HOSTED,
                if run <= 11 { 55 } else { 30 },
                started_at(run),
            );
            if run <= 11 {
                job = with(job, "conclusion", json!("failure"));
            }
            run_of(RELEASE_SUITE, "workflow_dispatch", run, vec![job])
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("all-attempts p50 55 min (p95 55 min) of 20 runs (11 failed)")
            && outcome
                .stdout
                .contains("passed-only p50 30 min (p95 30 min) of 9 runs"),
        "stdout must show separate all-attempts and passed-only distributions:\n{}",
        outcome.stdout
    );
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    let job_issue = writes
        .iter()
        .find(|req| {
            json_body(req)["body"]
                .as_str()
                .unwrap()
                .contains("time-budget job release-suite.yml linux-x64-gnu")
        })
        .expect("job budget issue opened because all-attempts p50 exceeded budget");
    let body = json_body(job_issue)["body"].as_str().unwrap().to_owned();
    assert!(body.contains("All attempts"), "{body}");
    assert!(body.contains("Passed only"), "{body}");
    assert!(body.contains("| failure |"), "{body}");
    assert_eq!(listed_runs(&body), (1..=20).rev().collect::<Vec<u64>>());
}

/// Failed whole-suite attempts (where `all green` never ran) are preserved in
/// all-attempts latency instead of being silently dropped.
#[test]
fn failed_whole_suite_runs_are_preserved_in_all_attempts_distribution() {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let start = started_at(run);
            let jobs = if run <= 11 {
                vec![with(
                    named_job("pre-merge build", HOSTED, 25, start),
                    "conclusion",
                    json!("failure"),
                )]
            } else {
                vec![
                    named_job("pre-merge build", HOSTED, 8, start),
                    named_job("all green", HOSTED, 4, &later(start, 8)),
                ]
            };
            run_of(PULL_REQUEST, "pull_request", run, jobs)
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("over time-budget suite Pre-merge: all-attempts p50 25 min")
            && outcome.stdout.contains("passed-only p50 12 min"),
        "failed suite runs must appear in all-attempts:\n{}",
        outcome.stdout
    );
    assert!(
        markers(&github.writes())
            .iter()
            .any(|marker| marker.contains("time-budget suite Pre-merge")),
        "expected suite issue: {:?}",
        markers(&github.writes())
    );
}

/// A Release run whose `plan` job succeeded while a downstream cell was
/// `skipped` or still pending (`conclusion: null`) is not a passed whole-suite
/// run and must stay out of `passed-only` (spec #4185, issue 4197).
#[rstest]
#[case::skipped_cell(json!("skipped"))]
#[case::pending_cell(json!(null))]
fn partial_or_in_progress_release_run_is_excluded_from_passed_only(#[case] cell_conclusion: Value) {
    let attempts: Vec<Attempt> = (1..=20)
        .map(|run| {
            let start = started_at(run);
            let jobs = if run <= 11 {
                vec![
                    named_job("plan", HOSTED, 1, start),
                    with(
                        named_job("linux-x64-gnu", HOSTED, 1, start),
                        "conclusion",
                        cell_conclusion.clone(),
                    ),
                ]
            } else {
                vec![
                    named_job("plan", HOSTED, 1, start),
                    named_job("linux-x64-gnu", HOSTED, 200, start),
                ]
            };
            run_of(RELEASE_SUITE, "workflow_dispatch", run, jobs)
        })
        .collect();
    let workspace = workspace_with(&attempts);
    let github = github("[]");

    let outcome = budgets(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("passed-only p50 3 h 20 min (p95 3 h 20 min) of 9 runs"),
        "partial/pending Release runs must not enter passed-only:\n{}",
        outcome.stdout
    );
    assert!(
        markers(&github.writes())
            .iter()
            .any(|marker| marker.contains("time-budget suite Release")),
        "expected Release suite breach issue when passed-only excludes partial runs: {:?}",
        markers(&github.writes())
    );
}

/// `xtask budgets --timings <jsonl>` summarizes local merge-gate timing
/// telemetry across all-attempts and passed-only runs separately without
/// needing a GitHub results store.
#[test]
fn timings_flag_reports_all_attempts_and_passed_only_distributions_without_a_store() {
    let workspace = Workspace::from_fixture("empty");
    let jsonl = concat!(
        r#"{"recorded_at":"2026-11-30T04:00:00Z","pr":101,"head":"aaa111","gate":"quick","outcome":"pass","exit_status":0,"pre_filter_seconds":2,"lock_wait_seconds":5,"compile_seconds":20,"link_seconds":10,"compat_check_seconds":15,"request_to_verdict_seconds":60,"steps":[{"name":"cross-compile","duration_seconds":20,"exit_status":0},{"name":"lint","duration_seconds":35,"exit_status":0}]}"#,
        "\n",
        r#"{"recorded_at":"2026-11-30T04:10:00Z","pr":102,"head":"bbb222","gate":"quick","outcome":"fail","exit_status":1,"pre_filter_seconds":3,"lock_wait_seconds":180,"compile_seconds":25,"link_seconds":12,"compat_check_seconds":18,"request_to_verdict_seconds":300,"steps":[{"name":"cross-compile","duration_seconds":25,"exit_status":0},{"name":"lint","duration_seconds":90,"exit_status":1}]}"#,
        "\n",
        r#"{"recorded_at":"2026-11-30T04:20:00Z","pr":103,"head":"ccc333","gate":"pre-filter","outcome":"fail","exit_status":1,"pre_filter_seconds":4,"lock_wait_seconds":0,"compile_seconds":0,"link_seconds":0,"compat_check_seconds":0,"request_to_verdict_seconds":4,"steps":[]}"#,
        "\n",
    );
    workspace.write("timings.jsonl", jsonl.as_bytes());

    let outcome = workspace.xtask(&["budgets", "--timings", "timings.jsonl"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains(
            "gate-timing request-to-verdict: all-attempts p50 1 min p95 5 min max 5 min (3 runs, 2 failed) | passed-only p50 1 min p95 1 min max 1 min (1 runs, 0 failed)"
        ),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains(
            "gate-timing lock-wait: all-attempts p50 5 s p95 3 min max 3 min (3 runs, 2 failed) | passed-only p50 5 s p95 5 s max 5 s (1 runs, 0 failed)"
        ),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("gate-timing compat-check:")
            && outcome.stdout.contains("gate-timing compile:")
            && outcome.stdout.contains("gate-timing link:")
            && outcome.stdout.contains("gate-timing step/lint:"),
        "{}",
        outcome.stdout
    );
}

/// Telemetry v2 (`M1`, #4314): `xtask budgets --timings` reads legacy v1
/// records, v2 records (with additive spans, mode, and Cargo build events),
/// mixed v1/v2 logs, and archived `.v1.jsonl` sibling files without losing
/// historical runs or regressing distributions.
#[test]
fn timings_flag_parses_mixed_v1_and_v2_and_archived_legacy_records() {
    let workspace = Workspace::from_fixture("empty");
    let archived_v1 = concat!(
        r#"{"recorded_at":"2026-11-30T04:00:00Z","pr":201,"head":"aaa111","gate":"quick","outcome":"pass","exit_status":0,"pre_filter_seconds":2,"lock_wait_seconds":5,"compile_seconds":20,"link_seconds":10,"compat_check_seconds":15,"request_to_verdict_seconds":60,"steps":[{"name":"cross-compile","duration_seconds":20,"exit_status":0},{"name":"lint","duration_seconds":35,"exit_status":0}]}"#,
        "\n",
    );
    let mixed_v1_v2 = concat!(
        r#"{"recorded_at":"2026-12-01T04:00:00Z","pr":202,"head":"bbb222","gate":"t2","outcome":"fail","exit_status":1,"pre_filter_seconds":3,"lock_wait_seconds":120,"compile_seconds":25,"link_seconds":12,"compat_check_seconds":18,"request_to_verdict_seconds":300,"steps":[{"name":"cross-compile","duration_seconds":25,"exit_status":0},{"name":"lint","duration_seconds":90,"exit_status":1}]}"#,
        "\n",
        r#"{"schema_version":2,"recorded_at":"2026-12-01T05:00:00Z","pr":203,"head":"ccc333","gate":"t2","mode":"observe-t2","outcome":"pass","exit_status":0,"pre_filter_seconds":4,"lock_wait_seconds":10,"compile_seconds":30,"link_seconds":15,"compat_check_seconds":12,"request_to_verdict_seconds":120,"steps":[{"name":"cross-compile","duration_seconds":45,"exit_status":0,"start_offset_seconds":15,"end_offset_seconds":60},{"name":"lint","duration_seconds":55,"exit_status":0,"start_offset_seconds":60,"end_offset_seconds":115}],"substeps":[{"name":"xtask-compat","duration_seconds":12,"exit_status":0,"start_offset_seconds":60,"end_offset_seconds":72}],"phases":[{"name":"host-check","category":"compile","duration_seconds":30,"exit_status":0,"start_offset_seconds":15,"end_offset_seconds":45},{"name":"host-tests","category":"link","duration_seconds":15,"exit_status":0,"start_offset_seconds":45,"end_offset_seconds":60}],"lead_in":[{"name":"read-pr","duration_seconds":1,"exit_status":0,"start_offset_seconds":0,"end_offset_seconds":1},{"name":"pre-filter","duration_seconds":4,"exit_status":0,"start_offset_seconds":1,"end_offset_seconds":5},{"name":"lock-wait","duration_seconds":10,"exit_status":0,"start_offset_seconds":5,"end_offset_seconds":15}],"tail":[{"name":"verify","duration_seconds":5,"exit_status":0,"start_offset_seconds":115,"end_offset_seconds":120},{"name":"merge-push","duration_seconds":3,"exit_status":0,"start_offset_seconds":120,"end_offset_seconds":123}],"cargo_builds":[{"name":"check","duration_seconds":30,"exit_status":0,"start_offset_seconds":15,"end_offset_seconds":45}]}"#,
        "\n",
    );
    workspace.write("timings.v1.jsonl", archived_v1.as_bytes());
    workspace.write("timings.jsonl", mixed_v1_v2.as_bytes());

    let outcome = workspace.xtask(&["budgets", "--timings", "timings.jsonl"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    // All 3 runs (1 archived v1 + 1 inline v1 + 1 v2) appear in all-attempts; 2 passed in passed-only.
    assert!(
        outcome.stdout.contains("(3 runs, 1 failed)")
            && outcome.stdout.contains("(2 runs, 0 failed)")
            && outcome.stdout.contains("gate-timing gate/t2:")
            && outcome.stdout.contains("gate-timing step/lint:"),
        "{}",
        outcome.stdout
    );
}

/// Target-pool telemetry (`TC2`, `#4366`): `xtask budgets --timings` parses both
/// legacy records without `target_pool` and new schema v2 records carrying
/// `target_pool`, summarizing hit/seed-hit/miss/evicted/degraded-single counts.
#[test]
fn timings_flag_summarizes_target_pool_hit_rate_and_degraded_counts_alongside_legacy_records() {
    let workspace = Workspace::from_fixture("empty");
    let jsonl = concat!(
        r#"{"schema_version":2,"recorded_at":"2026-12-01T05:00:00Z","pr":301,"head":"aaa","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":20,"link_seconds":10,"compat_check_seconds":0,"request_to_verdict_seconds":40,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[]}"#,
        "\n",
        r#"{"schema_version":2,"recorded_at":"2026-12-02T05:00:00Z","pr":302,"head":"bbb","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":10,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":25,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-302","outcome":"hit","mtimes_restored":120,"slots_active":2,"free_gb_before":188}}"#,
        "\n",
        r#"{"schema_version":2,"recorded_at":"2026-12-02T05:10:00Z","pr":303,"head":"ccc","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":15,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":30,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-303","outcome":"seed-hit","mtimes_restored":80,"slots_active":2,"free_gb_before":186}}"#,
        "\n",
        r#"{"schema_version":2,"recorded_at":"2026-12-02T05:20:00Z","pr":304,"head":"ddd","gate":"t2","mode":"standard","outcome":"fail","exit_status":1,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":40,"link_seconds":10,"compat_check_seconds":0,"request_to_verdict_seconds":70,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-304","outcome":"degraded-single","mtimes_restored":0,"slots_active":1,"free_gb_before":110}}"#,
        "\n",
    );
    workspace.write("timings.jsonl", jsonl.as_bytes());

    let outcome = workspace.xtask(&["budgets", "--timings", "timings.jsonl"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains(
            "gate-timing target-pool: 3 runs, hit-rate 66.7% (hit 1, seed-hit 1, miss 0, evicted 0, degraded-single 1, mtimes-restored 200)"
        ),
        "expected target-pool summary line in:\n{}",
        outcome.stdout
    );
}
