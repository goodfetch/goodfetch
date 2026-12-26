//! The Release suite's private-period run (ADRs 0061 and 0108): which cells a
//! manual dispatch starts under the 600-minute ceiling of minutes that bill,
//! counted from the month's recorded Release jobs in Linux-equivalent
//! minutes (Linux 1, Windows 2, macOS 11), with standard runners of a public
//! repository counting none. GitHub's interface is a local stand-in.
//! Covers: story:1-54, story:1-98

use std::collections::BTreeMap;

use rstest::rstest;

use crate::common::github::{GitHub, Request};
use crate::common::workspace::{Outcome, Workspace, finding};

const REPOSITORY: &str = "/repos/goodfetch/goodfetch";
const MAIN: &str = "refs/heads/main";
const TOPIC: &str = "refs/heads/topic";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
const ISSUES: &str = "/repos/goodfetch/goodfetch/issues";
const TRIAGE_ISSUES: &str =
    "/repos/goodfetch/goodfetch/issues?labels=needs-triage&state=all&per_page=100&page=1";
/// The ticket of spec 130 that added the ceiling, in milestone 1: the
/// ceiling's issue goes to that spec, in that milestone (ADR 0136).
const CEILING_TICKET: &str = "/repos/goodfetch/goodfetch/issues/535";
const SPEC_SUB_ISSUES: &str = "/repos/goodfetch/goodfetch/issues/130/sub_issues";
/// The marker line of the ceiling's `needs-triage` issue.
const CEILING_MARKER: &str = "<!-- goodfetch-results: needs-triage release-ceiling -->";

/// A job of a run, as GitHub's jobs API lists it with `filter=all`.
struct Job {
    name: String,
    label: String,
    attempt: u32,
    started_at: String,
    /// `None` while the job runs.
    completed_at: Option<String>,
    conclusion: Option<String>,
    /// Whether its test step failed (ADR 0064).
    failed_test_step: bool,
}

impl Job {
    fn json(&self) -> String {
        let quoted = |value: &Option<String>| {
            value
                .as_ref()
                .map_or("null".to_owned(), |v| format!("\"{v}\""))
        };
        let test = if self.failed_test_step {
            "failure"
        } else {
            "success"
        };
        format!(
            r#"{{"name": "{}", "labels": ["{}"], "run_attempt": {}, "started_at": "{}", "completed_at": {}, "conclusion": {}, "steps": [{{"name": "Test: Rust", "conclusion": "{test}"}}]}}"#,
            self.name,
            self.label,
            self.attempt,
            self.started_at,
            quoted(&self.completed_at),
            quoted(&self.conclusion),
        )
    }

    fn in_attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    fn with_failed_test_step(mut self) -> Self {
        self.failed_test_step = true;
        self
    }
}

/// A job that ran for `minutes` from midnight of `date` and ended so.
fn ran(name: &str, label: &str, date: &str, minutes: u32, conclusion: &str) -> Job {
    Job {
        name: name.to_owned(),
        label: label.to_owned(),
        attempt: 1,
        started_at: format!("{date}T00:00:00Z"),
        completed_at: Some(format!(
            "{date}T{:02}:{:02}:00Z",
            minutes / 60,
            minutes % 60
        )),
        conclusion: Some(conclusion.to_owned()),
        failed_test_step: false,
    }
}

/// This run's own `plan` job, running on a hosted Linux runner.
fn plan_job() -> Job {
    Job {
        name: "plan".to_owned(),
        label: "ubuntu-24.04".to_owned(),
        attempt: 1,
        started_at: "2026-10-18T09:00:10Z".to_owned(),
        completed_at: None,
        conclusion: None,
        failed_test_step: false,
    }
}

/// Every cell's job, each `minutes` long but the macOS cells', a minute each
/// (11 at their rate).
fn full_run(date: &str, minutes: u32) -> Vec<Job> {
    vec![
        ran("plan", "ubuntu-24.04", date, 1, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", date, minutes, "success"),
        ran("linux-x64-musl", "ubuntu-24.04", date, minutes, "success"),
        ran(
            "linux-arm64-gnu",
            "ubuntu-24.04-arm",
            date,
            minutes,
            "success",
        ),
        ran(
            "linux-arm64-musl",
            "ubuntu-24.04-arm",
            date,
            minutes,
            "success",
        ),
        ran("windows-x64", "windows-2025", date, minutes, "success"),
        ran("macos-arm64", "macos-15", date, 1, "success"),
        ran("macos-x64", "macos-15-intel", date, 1, "success"),
    ]
}

/// A run of the Release workflow and its jobs.
struct Run {
    id: u64,
    created_at: String,
    branch: String,
    jobs: Vec<Job>,
}

fn run(id: u64, created_at: &str, branch: &str, jobs: Vec<Job>) -> Run {
    Run {
        id,
        created_at: created_at.to_owned(),
        branch: branch.to_owned(),
        jobs,
    }
}

/// The repository's visibility, which GitHub gives each run's `repository`
/// as `private`.
#[derive(Clone, Copy)]
enum Visibility {
    Private,
    Public,
}

impl Run {
    fn json(&self, visibility: Visibility) -> String {
        let private = matches!(visibility, Visibility::Private);
        format!(
            r#"{{"id": {}, "created_at": "{}", "head_branch": "{}", "head_sha": "{HEAD}", "repository": {{"private": {private}}}}}"#,
            self.id, self.created_at, self.branch
        )
    }
}

/// This run (ID 7, created 2026-10-18 on `branch`) and the earlier runs of
/// a private repository, newest first, served as GitHub's Actions interface
/// lists them, with any `extra` routes.
fn serve(branch: &str, earlier: Vec<Run>, extra: &[(&str, &str)]) -> GitHub {
    serve_in(Visibility::Private, branch, earlier, extra)
}

fn serve_in(
    visibility: Visibility,
    branch: &str,
    earlier: Vec<Run>,
    extra: &[(&str, &str)],
) -> GitHub {
    let mut runs = vec![run(7, "2026-10-18T09:00:00Z", branch, vec![plan_job()])];
    runs.extend(earlier);
    let listed: Vec<String> = runs.iter().map(|run| run.json(visibility)).collect();
    let mut routes = vec![
        (
            format!("{REPOSITORY}/actions/runs/7"),
            runs[0].json(visibility),
        ),
        (
            format!("{REPOSITORY}/actions/workflows/release-suite.yml/runs?per_page=100&page=1"),
            format!(
                r#"{{"total_count": {}, "workflow_runs": [{}]}}"#,
                runs.len(),
                listed.join(", ")
            ),
        ),
    ];
    routes.extend(jobs_routes(&runs));
    let mut borrowed: Vec<(&str, &str)> = routes
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    borrowed.extend_from_slice(extra);
    GitHub::serving(&borrowed)
}

fn plan(workspace: &Workspace, github: &GitHub, git_ref: &str, extra: &[&str]) -> Outcome {
    let mut args = vec![
        "release-suite",
        "plan",
        "--repository",
        "goodfetch/goodfetch",
        "--run-id",
        "7",
        "--ref",
        git_ref,
        "--outputs",
        "outputs.txt",
        "--summary",
        "summary.md",
        "--api-url",
        github.url(),
    ];
    args.extend_from_slice(extra);
    workspace.xtask(&args)
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}

/// The `key=value` lines `plan` wrote for the workflow's later jobs.
fn outputs(workspace: &Workspace) -> BTreeMap<String, String> {
    let text = String::from_utf8(workspace.read("outputs.txt").unwrap_or_default()).unwrap();
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Every cell runs on a standard hosted runner, which a public repository's
/// ceiling counts none of (ADR 0108's note of 2026-11-23).
#[test]
fn first_run_on_main_starts_every_cell_on_the_commit() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve_in(Visibility::Public, "main", vec![], &[]);

    let outcome = plan(&workspace, &github, MAIN, &[]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    assert_eq!(outputs["commit"], HEAD);
    assert_eq!(
        outputs["cells"],
        r#"["linux-x64-gnu","linux-x64-musl","linux-arm64-gnu","linux-arm64-musl","windows-x64","macos-arm64","macos-x64"]"#
    );
    assert_eq!(
        json(&outputs["linux-x64"]),
        json(
            r#"[{"cell":"linux-x64-gnu","target":"x86_64-unknown-linux-gnu","runtimes":"release-linux-x64-gnu"},{"cell":"linux-x64-musl","target":"x86_64-unknown-linux-musl","runtimes":"release-linux"}]"#
        )
    );
    assert_eq!(
        json(&outputs["linux-arm64"]),
        json(
            r#"[{"cell":"linux-arm64-gnu","target":"aarch64-unknown-linux-gnu","runtimes":"release-linux"},{"cell":"linux-arm64-musl","target":"aarch64-unknown-linux-musl","runtimes":"release-linux"}]"#
        )
    );
    assert_eq!(outputs["held"], "false");
    assert_eq!(outputs["estimate"], "0");
}

#[test]
fn run_on_main_past_the_ceiling_holds_every_cell() {
    let workspace = Workspace::from_fixture("empty");
    // Earlier this month: 1 + 4 x 80 + 2 x 80 + 2 x 11 = 503 minutes; this
    // plan job, 1.
    let earlier = run(
        5,
        "2026-10-05T00:00:00Z",
        "main",
        full_run("2026-10-05", 80),
    );
    let github = serve("main", vec![earlier], &[]);

    let outcome = plan(&workspace, &github, MAIN, &[]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    assert_eq!(outputs["held"], "true");
    assert_eq!(outputs["cells"], "[]");
    assert_eq!(outputs["linux-x64"], "[]");
    assert_eq!(outputs["linux-arm64"], "[]");
    assert_eq!(outputs["used"], "504");
    assert_eq!(outputs["estimate"], "502");
    assert_eq!(outputs["needed"], "1006");
    assert_eq!(outputs["month-turns"], "2026-11-01");
}

#[test]
fn estimate_comes_from_each_cells_latest_recorded_run_at_its_rate() {
    let workspace = Workspace::from_fixture("empty");
    let older = run(
        3,
        "2026-09-20T00:00:00Z",
        "main",
        full_run("2026-09-20", 40),
    );
    let newer = run(
        4,
        "2026-09-25T00:00:00Z",
        "topic",
        vec![
            ran("windows-x64", "windows-2025", "2026-09-25", 30, "failure"),
            ran("linux-x64-gnu", "ubuntu-24.04", "2026-09-25", 0, "skipped"),
        ],
    );
    let github = serve("main", vec![newer, older], &[]);

    let outcome = plan(&workspace, &github, MAIN, &[]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    // Windows' failed run of 30 minutes at 2, 40 minutes for each Linux
    // cell from the older run, since the newer one skipped Linux x64, and
    // a minute at 11 for each macOS cell.
    assert_eq!(outputs["estimate"], "242");
    assert_eq!(outputs["used"], "1");
}

#[rstest]
#[case::room_left_for_a_run_on_main(
    vec![],
    "false",
    r#"["linux-x64-gnu","linux-x64-musl","linux-arm64-gnu","linux-arm64-musl","windows-x64"]"#
)]
#[case::no_room_left_for_a_run_on_main(
    vec![run(6, "2026-10-12T00:00:00Z", "other", full_run("2026-10-12", 30))],
    "true",
    "[]"
)]
fn dispatch_off_main_starts_its_hosted_cells_only_when_a_run_on_main_still_fits(
    #[case] more: Vec<Run>,
    #[case] held: &str,
    #[case] cells: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    // Each run: 1 + 4 x 30 + 2 x 30 + 2 x 11 = 203 minutes. Room left: this
    // run's 180, its macOS cells being `main`'s only, then a run on `main`
    // of 202, after 204 used, fits (586); after another branch run (407
    // used), it does not (789).
    let mut earlier = more;
    earlier.push(run(
        5,
        "2026-10-05T00:00:00Z",
        "main",
        full_run("2026-10-05", 30),
    ));
    let github = serve("topic", earlier, &[]);

    let outcome = plan(&workspace, &github, TOPIC, &[]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    assert_eq!(outputs["held"], held);
    assert_eq!(outputs["cells"], cells);
}

/// The macOS cells run on `main` only (ADR 0108).
#[test]
fn dispatch_off_main_never_starts_the_macos_cells() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve("topic", vec![], &[]);

    let outcome = plan(
        &workspace,
        &github,
        TOPIC,
        &["--cells", "macos-arm64,macos-x64"],
    );

    assert_eq!(outcome.code, 0);
    assert_eq!(outputs(&workspace)["cells"], "[]");
}

#[test]
fn chosen_cells_alone_start_and_are_estimated() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve("main", vec![], &[]);

    let outcome = plan(
        &workspace,
        &github,
        MAIN,
        &["--cells", "windows-x64,macos-arm64"],
    );

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    assert_eq!(outputs["cells"], r#"["windows-x64","macos-arm64"]"#);
    assert_eq!(outputs["linux-x64"], "[]");
    // One job budget of 45 minutes each, at 2 and at 11.
    assert_eq!(outputs["estimate"], "585");
}

/// The skew jobs of the tested commit (ADR 0066), which belong to the Linux
/// x64 glibc cell: a job's name starts with the cell's.
#[rstest]
#[case::the_cell_starts(&[], HEAD, r#"["current","1.2"]"#)]
#[case::the_tested_commit_names_them(&["--commit", OLDER], OLDER, r#"["current","1.2"]"#)]
#[case::another_cell_starts(&["--cells", "windows-x64"], HEAD, "[]")]
#[case::the_commit_holds_no_skew_jobs(&["--commit", OLDER], HEAD, "[]")]
fn skew_jobs_are_the_tested_commits_when_the_linux_x64_glibc_cell_starts(
    #[case] flags: &[&str],
    #[case] holder: &str,
    #[case] expected: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let compared = format!("{REPOSITORY}/compare/{OLDER}...{HEAD}");
    let held = format!("{REPOSITORY}/contents/ci/release/skew-jobs.json?ref={holder}");
    let github = serve_in(
        Visibility::Public,
        "main",
        vec![],
        &[
            (compared.as_str(), r#"{"status": "ahead"}"#),
            (
                held.as_str(),
                r#"{"jobs": [{"name": "current", "minutes": 35}, {"name": "1.2"}], "awaiting": [{"check": "collie-mcp", "issue": 1452}]}"#,
            ),
        ],
    );

    let outcome = plan(&workspace, &github, MAIN, flags);

    assert_eq!(outcome.code, 0);
    assert_eq!(outputs(&workspace)["skew"], expected);
}

/// The contents interface serves the file itself, not its JSON description,
/// only under its raw media type.
#[test]
fn skew_jobs_file_is_asked_for_as_raw_content() {
    let workspace = Workspace::from_fixture("empty");
    let path = format!("{REPOSITORY}/contents/ci/release/skew-jobs.json?ref={HEAD}");
    let github = serve_in(
        Visibility::Public,
        "main",
        vec![],
        &[(path.as_str(), r#"{"jobs": []}"#)],
    );

    plan(&workspace, &github, MAIN, &[]);

    let accepted: Vec<String> = github
        .requests()
        .into_iter()
        .filter(|request| request.path == path)
        .filter_map(|request| request.accept)
        .collect();
    assert_eq!(accepted, ["application/vnd.github.raw+json"]);
}

#[test]
fn unknown_cell_reaches_no_plan() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve("main", vec![], &[]);

    let outcome = plan(&workspace, &github, MAIN, &["--cells", "macos-x64-native"]);

    assert_eq!(outcome.code, 2);
    assert_eq!(workspace.read("outputs.txt"), None);
}

/// A run whose Windows cell took 400 minutes, so 800 at its rate: past the
/// ceiling on its own.
fn over_the_ceiling(id: u64, created_at: &str, date: &str) -> Run {
    run(
        id,
        created_at,
        "main",
        vec![ran("windows-x64", "windows-2025", date, 400, "success")],
    )
}

#[test]
fn months_first_run_on_main_over_the_ceiling_on_its_own_starts_and_opens_an_issue() {
    let workspace = Workspace::from_fixture("empty");
    let last_month = over_the_ceiling(3, "2026-09-20T00:00:00Z", "2026-09-20");
    let github = serve(
        "main",
        vec![last_month],
        &[
            (TRIAGE_ISSUES, "[]"),
            (
                CEILING_TICKET,
                r#"{"number": 535, "milestone": {"number": 1}, "parent_issue_url": "https://api.github.com/repos/goodfetch/goodfetch/issues/130"}"#,
            ),
            (SPEC_SUB_ISSUES, r#"{"number": 130}"#),
            (ISSUES, r#"{"number": 9, "id": 77}"#),
        ],
    );

    let outcome = plan(&workspace, &github, MAIN, &["--cells", "windows-x64"]);

    assert_eq!(outcome.code, 0);
    assert_eq!(outputs(&workspace)["held"], "false");
    let writes = github.writes();
    assert_eq!(
        writes
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>(),
        vec![("POST", ISSUES), ("POST", SPEC_SUB_ISSUES)]
    );
    assert_eq!(json(&writes[0].body)["labels"], json(r#"["needs-triage"]"#));
    assert_eq!(json(&writes[0].body)["milestone"], 1);
    assert_eq!(json(&writes[1].body), json(r#"{"sub_issue_id": 77}"#));
    assert_eq!(
        json(&writes[0].body)["body"]
            .as_str()
            .unwrap()
            .lines()
            .next(),
        Some(CEILING_MARKER)
    );
}

#[test]
fn run_over_the_ceiling_on_its_own_updates_the_open_issue() {
    let workspace = Workspace::from_fixture("empty");
    let last_month = over_the_ceiling(3, "2026-09-20T00:00:00Z", "2026-09-20");
    let open = format!(
        r#"[{{"number": 12, "state": "open", "closed_at": null, "body": "{CEILING_MARKER}\nAn older run."}}]"#
    );
    let issue = "/repos/goodfetch/goodfetch/issues/12";
    let github = serve(
        "main",
        vec![last_month],
        &[(TRIAGE_ISSUES, &open), (issue, r#"{"number": 12}"#)],
    );

    let outcome = plan(&workspace, &github, MAIN, &["--cells", "windows-x64"]);

    assert_eq!(outcome.code, 0);
    let writes: Vec<Request> = github.writes();
    assert_eq!(
        writes
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>(),
        vec![("PATCH", issue)]
    );
}

#[test]
fn second_run_on_main_over_the_ceiling_on_its_own_is_held() {
    let workspace = Workspace::from_fixture("empty");
    let this_month = over_the_ceiling(5, "2026-10-02T00:00:00Z", "2026-10-02");
    let github = serve("main", vec![this_month], &[]);

    let outcome = plan(&workspace, &github, MAIN, &["--cells", "windows-x64"]);

    assert_eq!(outcome.code, 0);
    assert_eq!(outputs(&workspace)["held"], "true");
    assert_eq!(github.writes(), vec![]);
}

/// Standard GitHub-hosted runners are free in a public repository and draw
/// on no included minutes (ADR 0108's note of 2026-11-23), so a run on them
/// alone starts whatever its estimate.
#[test]
fn in_a_public_repository_a_run_on_standard_runners_alone_starts_whatever_its_estimate() {
    let workspace = Workspace::from_fixture("empty");
    let this_month = over_the_ceiling(5, "2026-10-02T00:00:00Z", "2026-10-02");
    let github = serve_in(Visibility::Public, "main", vec![this_month], &[]);

    let outcome = plan(&workspace, &github, MAIN, &["--cells", "windows-x64"]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    assert_eq!(
        (
            outputs["held"].as_str(),
            outputs["cells"].as_str(),
            outputs["used"].as_str(),
            outputs["estimate"].as_str(),
        ),
        ("false", r#"["windows-x64"]"#, "0", "0")
    );
    assert_eq!(github.writes(), vec![]);
}

/// A larger runner bills in a public repository too, so its minutes still
/// count against the ceiling, at its rate.
#[test]
fn in_a_public_repository_a_larger_runners_minutes_still_count() {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs = full_run("2026-10-05", 80);
    jobs.push(ran(
        "bench",
        "ubuntu-24.04-16core",
        "2026-10-05",
        700,
        "success",
    ));
    let this_month = run(5, "2026-10-05T00:00:00Z", "main", jobs);
    let github = serve_in(Visibility::Public, "main", vec![this_month], &[]);

    let outcome = plan(&workspace, &github, MAIN, &[]);

    assert_eq!(outcome.code, 0);
    let outputs = outputs(&workspace);
    // The larger runner's 700 minutes count; the standard runners' 481 and
    // this plan job's do not. This run's cells bill nothing, so it starts.
    assert_eq!(
        (
            outputs["used"].as_str(),
            outputs["estimate"].as_str(),
            outputs["held"].as_str(),
        ),
        ("700", "0", "false")
    );
}

#[rstest]
#[case::ahead("ahead", 0)]
#[case::diverged("diverged", 1)]
#[case::behind("behind", 1)]
fn commit_off_mains_history_is_refused_before_any_cell(#[case] status: &str, #[case] code: i32) {
    let workspace = Workspace::from_fixture("empty");
    let compare = format!("{REPOSITORY}/compare/{OLDER}...{HEAD}");
    let body = format!(r#"{{"status": "{status}"}}"#);
    // Public, as the repository is: a private first run's estimate, with the
    // macOS cells at 11, passes the ceiling and would open an issue.
    let github = serve_in(
        Visibility::Public,
        "main",
        vec![],
        &[(compare.as_str(), body.as_str())],
    );

    let outcome = plan(&workspace, &github, MAIN, &["--commit", OLDER]);

    assert_eq!(outcome.code, code);
    if code == 0 {
        assert_eq!(outputs(&workspace)["commit"], OLDER);
    } else {
        assert_eq!(
            outcome.findings(),
            vec![finding("commit-not-on-main", OLDER)]
        );
        assert_eq!(workspace.read("outputs.txt"), None);
    }
}

#[test]
fn commit_chosen_off_main_is_refused() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve("topic", vec![], &[]);

    let outcome = plan(&workspace, &github, TOPIC, &["--commit", OLDER]);

    assert_eq!(outcome.code, 1);
    assert_eq!(outcome.findings(), vec![finding("commit-off-main", OLDER)]);
}

/// The runs of `HEAD`, newest first, as the runs API lists them by commit.
/// The route of each run's jobs, as GitHub's jobs API lists them with
/// `filter=all`.
fn jobs_routes(runs: &[Run]) -> Vec<(String, String)> {
    runs.iter()
        .map(|run| {
            let jobs: Vec<String> = run.jobs.iter().map(Job::json).collect();
            (
                format!(
                    "{REPOSITORY}/actions/runs/{}/jobs?filter=all&per_page=100&page=1",
                    run.id
                ),
                format!(
                    r#"{{"total_count": {}, "jobs": [{}]}}"#,
                    jobs.len(),
                    jobs.join(", ")
                ),
            )
        })
        .collect()
}

fn serve_commit(runs: &[Run]) -> GitHub {
    let listed: Vec<String> = runs
        .iter()
        .map(|run| run.json(Visibility::Private))
        .collect();
    let mut routes = vec![(
        format!(
            "{REPOSITORY}/actions/workflows/release-suite.yml/runs?head_sha={HEAD}&per_page=100&page=1"
        ),
        format!(
            r#"{{"total_count": {}, "workflow_runs": [{}]}}"#,
            runs.len(),
            listed.join(", ")
        ),
    )];
    routes.extend(jobs_routes(runs));
    let borrowed: Vec<(&str, &str)> = routes
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    GitHub::serving(&borrowed)
}

fn verdict(workspace: &Workspace, github: &GitHub) -> Outcome {
    workspace.xtask(&[
        "release-suite",
        "verdict",
        "--repository",
        "goodfetch/goodfetch",
        "--commit",
        HEAD,
        "--api-url",
        github.url(),
    ])
}

/// The Linux and Windows cells' jobs of a dispatch, with the macOS ones
/// skipped, as a dispatch that asked for no macOS cell lists them.
fn hosted_cells(date: &str, conclusion: &str) -> Vec<Job> {
    vec![
        ran("linux-x64-gnu", "ubuntu-24.04", date, 30, conclusion),
        ran("linux-x64-musl", "ubuntu-24.04", date, 30, conclusion),
        ran("linux-arm64-gnu", "ubuntu-24.04-arm", date, 30, conclusion),
        ran("linux-arm64-musl", "ubuntu-24.04-arm", date, 30, conclusion),
        ran("windows-x64", "windows-2025", date, 30, conclusion),
        ran("macos-arm64", "macos-15", date, 0, "skipped"),
    ]
}

fn macos_cells(date: &str) -> Vec<Job> {
    vec![
        ran("macos-arm64", "macos-15", date, 30, "success"),
        ran("macos-x64", "macos-15-intel", date, 30, "success"),
    ]
}

#[test]
fn commit_whose_every_cell_is_green_across_dispatches_passes() {
    let workspace = Workspace::from_fixture("empty");
    let github = serve_commit(&[
        run(9, "2026-10-19T00:00:00Z", "main", macos_cells("2026-10-19")),
        run(
            8,
            "2026-10-18T00:00:00Z",
            "main",
            hosted_cells("2026-10-18", "success"),
        ),
    ]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn cell_with_a_failed_test_step_in_any_attempt_leaves_the_commit_red() {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs: Vec<Job> = hosted_cells("2026-10-18", "success")
        .into_iter()
        .map(|job| job.in_attempt(2))
        .collect();
    jobs.push(
        ran("windows-x64", "windows-2025", "2026-10-18", 30, "failure").with_failed_test_step(),
    );
    jobs.extend(macos_cells("2026-10-18"));
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(outcome.findings(), vec![finding("cell-red", "windows-x64")]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn cell_not_run_or_failed_without_a_failed_test_step_is_not_green_yet() {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs = hosted_cells("2026-10-18", "success");
    jobs[4] = ran("windows-x64", "windows-2025", "2026-10-18", 3, "failure");
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("cell-failed", "windows-x64"),
            finding("cell-not-run", "macos-arm64"),
            finding("cell-not-run", "macos-x64"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

/// Regression for B1: a dispatched cell must never turn green when its primary
/// test job is missing or skipped/cancelled (`Ended::NotRun`) after a green
/// build or auxiliary job, or when any split job (`asan`, `docs-site`) is
/// skipped or cancelled before start.
#[rstest]
#[case::skipped_primary_after_green_build_and_docs_site(
    "linux-x64-gnu",
    vec![
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 20, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu asan", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu docs-site 1/8", "ubuntu-24.04", "2026-10-18", 10, "success"),
    ],
)]
#[case::missing_primary_when_matrix_skipped_after_sibling_build_failure(
    "linux-x64-musl",
    vec![
        ran("linux-x64-musl build", "ubuntu-24.04", "2026-10-18", 20, "success"),
        ran("linux-x64", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
    ],
)]
#[case::skipped_asan_job_after_green_primary(
    "linux-x64-gnu",
    vec![
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 20, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 30, "success"),
        ran("linux-x64-gnu asan", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu docs-site 1/8", "ubuntu-24.04", "2026-10-18", 10, "success"),
    ],
)]
#[case::cancelled_before_start_docs_site_shard(
    "linux-x64-gnu",
    vec![
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 20, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 30, "success"),
        ran("linux-x64-gnu asan", "ubuntu-24.04", "2026-10-18", 25, "success"),
        ran("linux-x64-gnu docs-site 1/8", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu docs-site 2/8", "ubuntu-24.04", "2026-10-18", 0, "cancelled"),
    ],
)]
fn skipped_or_cancelled_split_job_fails_verdict(
    #[case] expected_failed_cell: &str,
    #[case] replacement_jobs: Vec<Job>,
) {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs: Vec<Job> = hosted_cells("2026-10-18", "success")
        .into_iter()
        .filter(|job| job.name != expected_failed_cell && job.name != "macos-arm64")
        .collect();
    jobs.extend(replacement_jobs);
    jobs.extend(macos_cells("2026-10-18"));
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(
        outcome.findings(),
        vec![finding("cell-failed", expected_failed_cell)]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::rerun_recovers_all_failed_jobs(
    vec![
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 20, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 5, "failure"),
        ran("linux-x64-gnu asan", "ubuntu-24.04", "2026-10-18", 25, "success"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 30, "success").in_attempt(2),
    ],
    0,
    vec![],
)]
#[case::rerun_leaving_asan_skipped_still_fails(
    vec![
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 5, "failure"),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu asan", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu build", "ubuntu-24.04", "2026-10-18", 20, "success").in_attempt(2),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 30, "success").in_attempt(2),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
fn partial_rerun_merges_latest_attempt_per_job(
    #[case] gnu_jobs: Vec<Job>,
    #[case] expected_code: i32,
    #[case] expected_findings: Vec<crate::common::workspace::Finding>,
) {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs: Vec<Job> = hosted_cells("2026-10-18", "success")
        .into_iter()
        .filter(|job| job.name != "linux-x64-gnu" && job.name != "macos-arm64")
        .collect();
    jobs.extend(gnu_jobs);
    jobs.extend(macos_cells("2026-10-18"));
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(outcome.findings(), expected_findings);
    assert_eq!(outcome.code, expected_code);
}

/// Counted `perf` jobs moved to `.github/workflows/release-perf.yml` (ADRs 0071
/// and 0108) and no longer block `xtask release-suite verdict`.
#[test]
fn decoupled_perf_jobs_do_not_block_release_suite_verdict() {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs: Vec<Job> = hosted_cells("2026-10-18", "success")
        .into_iter()
        .filter(|job| job.name != "linux-x64-gnu" && job.name != "macos-arm64")
        .collect();
    jobs.extend([
        ran(
            "linux-x64-gnu build tests",
            "ubuntu-24.04",
            "2026-10-18",
            20,
            "success",
        ),
        ran(
            "linux-x64-gnu build bins",
            "ubuntu-24.04",
            "2026-10-18",
            20,
            "success",
        ),
        ran("linux-x64-gnu", "ubuntu-24.04", "2026-10-18", 30, "success"),
        ran(
            "linux-x64-gnu perf 4/7",
            "ubuntu-24.04",
            "2026-10-18",
            0,
            "cancelled",
        ),
        ran(
            "linux-x64-gnu perf 7/7",
            "ubuntu-24.04",
            "2026-10-18",
            15,
            "failure",
        )
        .with_failed_test_step(),
    ]);
    jobs.extend(macos_cells("2026-10-18"));
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

/// Sharded cells (`<cell> shard k/n`) must fail closed if any shard `1..=n` is
/// missing, skipped, or failed, and pass only when every shard `1..=n` plus
/// split `features-audit`, `python`, and `rss` jobs succeeded.
#[rstest]
#[case::all_four_shards_and_split_jobs_green(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu features-audit", "ubuntu-24.04", "2026-10-18", 2, "success"),
        ran("linux-x64-gnu python 3.11", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.12", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.13", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14t", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu rss", "ubuntu-24.04", "2026-10-18", 3, "success"),
    ],
    0,
    vec![],
)]
#[case::missing_shard_4_fails_closed(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu features-audit", "ubuntu-24.04", "2026-10-18", 2, "success"),
        ran("linux-x64-gnu python 3.11", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.12", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.13", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14t", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu rss", "ubuntu-24.04", "2026-10-18", 3, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::skipped_shard_3_fails_closed(
    vec![
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::missing_features_audit_fails_closed(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu python 3.11", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.12", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.13", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14t", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu rss", "ubuntu-24.04", "2026-10-18", 3, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::missing_rss_fails_closed(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu features-audit", "ubuntu-24.04", "2026-10-18", 2, "success"),
        ran("linux-x64-gnu python 3.11", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.12", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.13", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14t", "ubuntu-24.04", "2026-10-18", 5, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::missing_python_line_fails_closed(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu features-audit", "ubuntu-24.04", "2026-10-18", 2, "success"),
        ran("linux-x64-gnu python 3.11", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.12", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu python 3.14t", "ubuntu-24.04", "2026-10-18", 5, "success"),
        ran("linux-x64-gnu rss", "ubuntu-24.04", "2026-10-18", 3, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::skipped_unexpanded_python_job_fails_closed(
    vec![
        ran("linux-x64-gnu build tests", "ubuntu-24.04", "2026-10-18", 15, "success"),
        ran("linux-x64-gnu build bins", "ubuntu-24.04", "2026-10-18", 12, "success"),
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu features-audit", "ubuntu-24.04", "2026-10-18", 2, "success"),
        ran("linux-x64-gnu-python", "ubuntu-24.04", "2026-10-18", 0, "skipped"),
        ran("linux-x64-gnu rss", "ubuntu-24.04", "2026-10-18", 3, "success"),
    ],
    1,
    vec![finding("cell-failed", "linux-x64-gnu")],
)]
#[case::failed_test_step_in_shard_2_is_red(
    vec![
        ran("linux-x64-gnu shard 1/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 2/4", "ubuntu-24.04", "2026-10-18", 10, "failure").with_failed_test_step(),
        ran("linux-x64-gnu shard 3/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
        ran("linux-x64-gnu shard 4/4", "ubuntu-24.04", "2026-10-18", 10, "success"),
    ],
    1,
    vec![finding("cell-red", "linux-x64-gnu")],
)]
fn sharded_cell_verdict_enforces_complete_shard_coverage(
    #[case] gnu_jobs: Vec<Job>,
    #[case] expected_code: i32,
    #[case] expected_findings: Vec<crate::common::workspace::Finding>,
) {
    let workspace = Workspace::from_fixture("empty");
    let mut jobs: Vec<Job> = hosted_cells("2026-10-18", "success")
        .into_iter()
        .filter(|job| job.name != "linux-x64-gnu" && job.name != "macos-arm64")
        .collect();
    jobs.extend(gnu_jobs);
    jobs.extend(macos_cells("2026-10-18"));
    let github = serve_commit(&[run(8, "2026-10-18T00:00:00Z", "main", jobs)]);

    let outcome = verdict(&workspace, &github);

    assert_eq!(outcome.findings(), expected_findings);
    assert_eq!(outcome.code, expected_code);
}

#[cfg(unix)]
fn setup_cell_sh_workspace() -> Workspace {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    let root = crate::common::workspace::repo_root();
    let script = std::fs::read(root.join("ci/release/cell.sh")).unwrap();
    workspace.write("ci/release/cell.sh", &script);
    workspace.write("ci/order-seed.sh", b"#!/usr/bin/env bash\necho 424242\n");
    workspace.write("ci/order-arguments.sh", b"#!/usr/bin/env bash\nexit 0\n");
    workspace.write(
        "target/release-suite/quarantine.json",
        br#"{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}"#,
    );
    workspace.write("target/release-suite/tests.tar.zst", b"");
    for rel in [
        "ci/release/cell.sh",
        "ci/order-seed.sh",
        "ci/order-arguments.sh",
    ] {
        let path = workspace.path().join(rel);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    workspace
}

#[cfg(unix)]
fn write_stub_bin(workspace: &Workspace, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    let rel = format!("stubs/{name}");
    workspace.write(&rel, body.as_bytes());
    let path = workspace.path().join(&rel);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

#[cfg(unix)]
#[test]
fn cell_sh_python_filter_matches_full_versions_and_skips_free_threaded_adapters_fetch() {
    let workspace = setup_cell_sh_workspace();
    write_stub_bin(
        &workspace,
        "uv",
        "#!/usr/bin/env bash\nprintf 'GIL=%s ARGS=%s\\n' \"${PYTHON_GIL:-unset}\" \"$*\" >>\"$STUB_LOG\"\nexit 0\n",
    );
    let stub_dir = workspace.path().join("stubs");
    let path_env = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let log_path = workspace.path().join("uv.log");

    let run = |part: &str, filter: &str| {
        let _ = std::fs::remove_file(&log_path);
        let out = workspace
            .command("bash")
            .arg(workspace.path().join("ci/release/cell.sh"))
            .arg(part)
            .env("PATH", &path_env)
            .env("CELL", "linux-x64-gnu")
            .env("TARGET", "x86_64-unknown-linux-gnu")
            .env(
                "GOODFETCH_PYTHONS",
                "3.11.14 3.12.12 3.13.11 3.14.2 3.14.2t",
            )
            .env("GOODFETCH_PYTHON_FILTER", filter)
            .env("GOODFETCH_BROWSERS_PATH", workspace.path().join("browsers"))
            .env("STUB_LOG", &log_path)
            .output()
            .unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        (out, log)
    };

    // `3.14` matches `3.14.2` only, never `3.14.2t` or `3.11.14`.
    let (out, log) = run("python", "3.14");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(log.lines().count(), 1, "expected 1 python run, got:\n{log}");
    assert!(log.contains("--python 3.14.2 "));
    assert!(!log.contains("3.14.2t"));
    assert!(log.contains("GIL=unset"));

    // `3.14t` matches `3.14.2t` only, with `PYTHON_GIL=0` and langchain skipped.
    let (out, log) = run("python", "3.14t");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(log.lines().count(), 1, "expected 1 python run, got:\n{log}");
    assert!(log.contains("--python 3.14.2t "));
    assert!(log.contains("GIL=0"));
    assert!(log.contains("--no-group langchain"));
    assert!(log.contains("--ignore=adapters/collie/langchain"));

    // Unmatched filter fails closed.
    let (out, log) = run("python", "3.15");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(log, "");

    // `adapters-fetch` skips cleanly on `*t` filter.
    let (out, log) = run("adapters-fetch", "3.14t");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(log, "");

    // `adapters-fetch` fails closed on unmatched non-`*t` filter.
    let (out, _) = run("adapters-fetch", "3.15");
    assert_eq!(out.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn cell_sh_excludes_xtask_self_tests_on_cells_other_than_linux_x64_gnu() {
    let workspace = setup_cell_sh_workspace();
    write_stub_bin(
        &workspace,
        "cargo",
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >>\"$STUB_LOG\"\nexit 0\n",
    );
    let stub_dir = workspace.path().join("stubs");
    let path_env = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let log_path = workspace.path().join("cargo.log");

    let run = |part: &str, cell: &str, target: &str| {
        let _ = std::fs::remove_file(&log_path);
        workspace.write("target/release-suite/tests.tar.zst", b"");
        let out = workspace
            .command("bash")
            .arg(workspace.path().join("ci/release/cell.sh"))
            .arg(part)
            .env("PATH", &path_env)
            .env("CELL", cell)
            .env("TARGET", target)
            .env("SHARD", "1/4")
            .env("GOODFETCH_SKIP_DOCTESTS", "1")
            .env("STUB_LOG", &log_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "part={part} cell={cell} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&log_path).unwrap_or_default()
    };

    let gnu_rust = run("rust", "linux-x64-gnu", "x86_64-unknown-linux-gnu");
    assert!(!gnu_rust.contains("package(xtask)"), "got:\n{gnu_rust}");
    let arm_rust = run("rust", "linux-arm64-gnu", "aarch64-unknown-linux-gnu");
    assert!(
        arm_rust.contains("not (package(xtask))"),
        "got:\n{arm_rust}"
    );

    let gnu_doc = run("doctests", "linux-x64-gnu", "x86_64-unknown-linux-gnu");
    assert!(!gnu_doc.contains("--exclude xtask"), "got:\n{gnu_doc}");
    let mac_doc = run("doctests", "macos-arm64", "aarch64-apple-darwin");
    assert!(mac_doc.contains("--exclude xtask"), "got:\n{mac_doc}");
}

#[rstest]
#[case::nextest_two_failures(
    "nextest",
    r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="2" errors="0" time="0.9">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1" time="0.5">
    <testcase classname="goodfetch-engine::it" name="nav::ok" time="0.2"/>
    <testcase classname="goodfetch-engine::it" name="nav::flaky_a" time="0.3"><failure message="race">lost</failure></testcase>
  </testsuite>
  <testsuite name="xtask::bin/xtask" tests="1" failures="1" time="0.4">
    <testcase classname="xtask::bin/xtask" name="suite::flaky_b" time="0.4"><failure message="err">boom</failure></testcase>
  </testsuite>
</testsuites>"#,
    vec!["goodfetch-engine::it nav::flaky_a", "xtask::bin/xtask suite::flaky_b"],
    vec!["-E", "(binary_id(=goodfetch-engine::it) & test(=nav::flaky_a)) | (binary_id(=xtask::bin\\/xtask) & test(=suite::flaky_b))"]
)]
#[case::vitest_one_failure(
    "vitest",
    r#"<testsuites tests="2" failures="1"><testsuite name="a.test.ts" tests="2" failures="1">
  <testcase classname="a.test.ts" name="suite > ok" time="0.1"/>
  <testcase classname="a.test.ts" name="suite > flaky (case 1)" time="0.2"><failure>boom</failure></testcase>
</testsuite></testsuites>"#,
    vec!["suite > flaky (case 1)"],
    vec![r"--testNamePattern=^(?:suite > flaky \(case 1\))$"]
)]
#[case::playwright_one_failure(
    "playwright",
    r#"<testsuites tests="2" failures="1"><testsuite name="e2e/nav.spec.ts" tests="2" failures="1">
  <testcase classname="e2e/nav.spec.ts" name="Nav › ok" time="0.1"/>
  <testcase classname="e2e/nav.spec.ts" name="Nav › flaky" time="0.2"><failure>boom</failure></testcase>
</testsuite></testsuites>"#,
    vec!["e2e/nav.spec.ts › Nav › flaky"],
    vec![r"--grep=(?:^| )(?:e2e[/\\]nav\.spec\.ts Nav flaky)(?: |$)"]
)]
#[case::pytest_one_failure(
    "pytest",
    r#"<testsuites><testsuite name="pytest" tests="2" failures="1">
  <testcase classname="sdks.python.collie.tests.test_nav" name="test_ok" time="0.1"/>
  <testcase classname="sdks.python.collie.tests.test_nav" name="test_flaky[a]@grp" time="0.2"><failure>boom</failure></testcase>
</testsuite></testsuites>"#,
    vec!["sdks/python/collie/tests/test_nav.py::test_flaky[a]"],
    vec!["sdks/python/collie/tests/test_nav.py::test_flaky[a]"]
)]
fn inspect_failures_cli_emits_canonical_ids_and_runner_filters(
    #[case] runner: &str,
    #[case] xml: &str,
    #[case] expected_ids: Vec<&str>,
    #[case] expected_args: Vec<&str>,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("attempt1.xml", xml.as_bytes());

    let outcome = workspace.xtask(&[
        "release-suite",
        "inspect-failures",
        "--runner",
        runner,
        "--junit",
        "attempt1.xml",
    ]);

    assert_eq!(outcome.code, 0, "stderr: {}", outcome.stderr);
    let parsed = json(&outcome.stdout);
    assert_eq!(parsed["runner"], runner);
    assert_eq!(parsed["ids"], serde_json::json!(expected_ids));
    assert_eq!(parsed["args"], serde_json::json!(expected_args));
}

#[rstest]
#[case::zero_failures(
    "nextest",
    r#"<testsuites tests="1" failures="0"><testsuite name="pkg::it" tests="1"><testcase classname="pkg::it" name="ok" time="0.1"/></testsuite></testsuites>"#
)]
#[case::three_failures(
    "nextest",
    r#"<testsuites tests="3" failures="3"><testsuite name="pkg::it" tests="3" failures="3">
      <testcase classname="pkg::it" name="f1" time="0.1"><failure>1</failure></testcase>
      <testcase classname="pkg::it" name="f2" time="0.1"><failure>2</failure></testcase>
      <testcase classname="pkg::it" name="f3" time="0.1"><failure>3</failure></testcase>
    </testsuite></testsuites>"#
)]
#[case::malformed_truncated(
    "nextest",
    r#"<testsuites tests="1" failures="1"><testsuite name="pkg::it"><testcase name="f1"><failure>cut"#
)]
#[case::suite_level_crash_without_testcase(
    "pytest",
    r#"<testsuites tests="0" failures="0" errors="1"><testsuite name="pytest" tests="0" failures="0" errors="1"/></testsuites>"#
)]
fn inspect_failures_cli_fails_closed_on_ineligible_junit(#[case] runner: &str, #[case] xml: &str) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("bad.xml", xml.as_bytes());

    let outcome = workspace.xtask(&[
        "release-suite",
        "inspect-failures",
        "--runner",
        runner,
        "--junit",
        "bad.xml",
    ]);

    assert_ne!(
        outcome.code, 0,
        "expected fail-closed non-zero exit, stdout: {}",
        outcome.stdout
    );
}

#[test]
fn merge_retry_junit_cli_preserves_full_shard_and_satisfies_junit_summary() {
    use std::fmt::Write as _;
    let workspace = Workspace::from_fixture("empty");
    let mut passing_cases = String::new();
    for idx in 0..25 {
        let _ = writeln!(
            passing_cases,
            r#"    <testcase classname="goodfetch-engine::it" name="shard::pass_{idx:02}" time="0.050"/>"#
        );
    }
    let attempt1 = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="28" failures="2" errors="0" time="2.000">
  <testsuite name="goodfetch-engine::it" tests="27" failures="2" time="1.800">
{passing_cases}    <testcase classname="goodfetch-engine::it" name="shard::flaky_1" time="0.300"><failure message="race 1">err 1</failure></testcase>
    <testcase classname="goodfetch-engine::it" name="shard::flaky_2" time="0.250"><failure message="race 2">err 2</failure></testcase>
  </testsuite>
  <testsuite name="goodfetch-page::it" tests="1" failures="0" time="0.200">
    <testcase classname="goodfetch-page::it" name="dom::skipped" time="0.200"><skipped/></testcase>
  </testsuite>
</testsuites>"#
    );
    let attempt2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="0" errors="0" time="0.400">
  <testsuite name="goodfetch-engine::it" tests="2" failures="0" time="0.400">
    <testcase classname="goodfetch-engine::it" name="shard::flaky_1" time="0.200"/>
    <testcase classname="goodfetch-engine::it" name="shard::flaky_2" time="0.200"/>
  </testsuite>
</testsuites>"#;
    workspace.write("attempt1.xml", attempt1.as_bytes());
    workspace.write("attempt2.xml", attempt2.as_bytes());

    let merge = workspace.xtask(&[
        "release-suite",
        "merge-retry-junit",
        "--runner",
        "nextest",
        "--attempt1",
        "attempt1.xml",
        "--attempt2",
        "attempt2.xml",
        "--out",
        "target/junit/nextest-linux-x64-gnu.xml",
    ]);
    assert_eq!(merge.code, 0, "stderr: {}", merge.stderr);

    let merged = workspace.read_text("target/junit/nextest-linux-x64-gnu.xml");
    assert!(merged.contains(r#"tests="28""#), "{merged}");
    assert!(merged.contains(r#"failures="0""#), "{merged}");
    assert!(merged.contains(r#"errors="0""#), "{merged}");
    assert!(merged.contains("shard::pass_00"), "{merged}");
    assert!(merged.contains("shard::pass_24"), "{merged}");
    assert!(merged.contains("dom::skipped"), "{merged}");
    assert!(merged.contains("shard::flaky_1"), "{merged}");
    assert!(merged.contains("shard::flaky_2"), "{merged}");
    assert!(!merged.contains("<failure"), "{merged}");

    // `xtask junit-summary` reads the merged XML cleanly with 0 failures.
    let summary = workspace.xtask(&[
        "junit-summary",
        "--junit",
        "target/junit",
        "--summary",
        "summary.md",
    ]);
    assert_eq!(summary.code, 0, "stderr: {}", summary.stderr);
    let summary_md = workspace.read_text("summary.md");
    assert!(
        summary_md.contains("No test failed in 1 JUnit file."),
        "{summary_md}"
    );
}

#[test]
fn record_flakes_opens_sub_issue_via_owners_and_deduplicates_cells() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("crates/demo/tests/nav.rs", b"#[test]\nfn flaky_case() {}\n");
    let commit = workspace.commit_all();

    let audit_dir = "target/release-flakes";
    workspace.write(
        &format!("{audit_dir}/junit-release-dispatch-linux-x64-gnu-1/release-flake-audit.json"),
        format!(
            r#"[{{"cell":"linux-x64-gnu","runner":"nextest","test_id":"demo::nav flaky_case","commit":"{commit}","run_url":"https://github.com/goodfetch/goodfetch/actions/runs/101"}}]"#
        )
        .as_bytes(),
    );
    // Duplicate TSV in the same artifact directory must not double-count.
    workspace.write(
        &format!("{audit_dir}/junit-release-dispatch-linux-x64-gnu-1/release-flake-audit.tsv"),
        format!(
            "cell\trunner\ttest_id\tcommit\trun_url\nlinux-x64-gnu\tnextest\tdemo::nav flaky_case\t{commit}\thttps://github.com/goodfetch/goodfetch/actions/runs/101\n"
        )
        .as_bytes(),
    );
    // Second cell using TSV-only format merges into the same GitHub issue.
    workspace.write(
        &format!("{audit_dir}/junit-release-dispatch-windows-x64-2/release-flake-audit.tsv"),
        format!(
            "cell\trunner\ttest_id\tcommit\trun_url\nwindows-x64\tnextest\tdemo::nav flaky_case\t{commit}\thttps://github.com/goodfetch/goodfetch/actions/runs/101\n"
        )
        .as_bytes(),
    );

    let flaky_list =
        "/repos/goodfetch/goodfetch/issues?labels=flaky-test&state=all&per_page=100&page=1";
    let commit_pulls = format!("/repos/goodfetch/goodfetch/commits/{commit}/pulls");
    let github = GitHub::serving(&[
        (flaky_list, "[]"),
        (
            commit_pulls.as_str(),
            r#"[{"merged_at":"2026-12-20T00:00:00Z","body":"Closes #535"}]"#,
        ),
        (
            CEILING_TICKET,
            r#"{"number": 535, "milestone": {"number": 1}, "parent_issue_url": "https://api.github.com/repos/goodfetch/goodfetch/issues/130"}"#,
        ),
        (ISSUES, r#"{"number": 91, "id": 901}"#),
        (SPEC_SUB_ISSUES, r#"{"number": 130}"#),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release-suite",
            "record-flakes",
            "--audit-dir",
            audit_dir,
            "--repository",
            "goodfetch/goodfetch",
            "--api-url",
            github.url(),
        ],
        &[("GITHUB_TOKEN", std::ffi::OsStr::new("test-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    let writes = github.writes();
    assert_eq!(
        writes
            .iter()
            .map(|r| (r.method.as_str(), r.path.as_str()))
            .collect::<Vec<_>>(),
        vec![("POST", ISSUES), ("POST", SPEC_SUB_ISSUES)]
    );
    let created = json(&writes[0].body);
    assert_eq!(
        created["title"],
        "Flaky test: demo::nav flaky_case (nextest)"
    );
    assert_eq!(created["labels"], serde_json::json!(["flaky-test"]));
    assert_eq!(created["milestone"], 1);
    let body = created["body"].as_str().unwrap();
    assert_eq!(
        body.lines().next(),
        Some("<!-- goodfetch-results: flaky-test nextest demo::nav flaky_case -->")
    );
    assert!(body.contains("linux-x64-gnu"), "{body}");
    assert!(body.contains("windows-x64"), "{body}");
    assert_eq!(
        json(&writes[1].body),
        serde_json::json!({"sub_issue_id": 901})
    );
}

#[test]
fn record_flakes_skips_cleanly_on_missing_token_and_github_403() {
    let workspace = Workspace::from_fixture("empty");
    let commit = workspace.commit_all();
    let audit_dir = "target/release-flakes";
    workspace.write(
        &format!("{audit_dir}/junit-release-dispatch-linux-x64-gnu-1/release-flake-audit.json"),
        format!(
            r#"[{{"cell":"linux-x64-gnu","runner":"pytest","test_id":"tests/test_a.py::test_flaky","commit":"{commit}","run_url":""}}]"#
        )
        .as_bytes(),
    );

    // 1. Missing token -> exit 0 + ::notice::, zero API calls.
    let github = GitHub::serving(&[]);
    let missing_token = workspace.xtask(&[
        "release-suite",
        "record-flakes",
        "--audit-dir",
        audit_dir,
        "--repository",
        "goodfetch/goodfetch",
        "--api-url",
        github.url(),
    ]);
    assert_eq!(missing_token.code, 0, "stderr: {}", missing_token.stderr);
    assert!(
        missing_token.stdout.contains("::notice::"),
        "stdout: {}",
        missing_token.stdout
    );
    assert_eq!(github.requests(), vec![]);

    // 2. GitHub HTTP 403 -> exit 0 + ::notice::.
    #[expect(
        clippy::disallowed_types,
        reason = "test stand-in binds a local loopback listener returning HTTP 403"
    )]
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test stand-in serves one HTTP 403 response on a background thread"
    )]
    let server = std::thread::spawn(move || {
        use std::io::{BufRead as _, BufReader, Write as _};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = r#"{"message":"Resource not accessible by integration"}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });

    let forbidden = workspace.xtask_with_env(
        &[
            "release-suite",
            "record-flakes",
            "--audit-dir",
            audit_dir,
            "--repository",
            "goodfetch/goodfetch",
            "--api-url",
            &format!("http://{addr}"),
        ],
        &[("GITHUB_TOKEN", std::ffi::OsStr::new("readonly-token"))],
    );
    server.join().unwrap();
    assert_eq!(
        forbidden.code, 0,
        "stdout: {}\nstderr: {}",
        forbidden.stdout, forbidden.stderr
    );
    assert!(
        forbidden.stdout.contains("::notice::") && forbidden.stdout.contains("403"),
        "stdout: {}",
        forbidden.stdout
    );
}

#[cfg(unix)]
#[test]
fn cell_sh_rust_retry_handles_pass_fail_and_over_cap_paths() {
    let workspace = setup_cell_sh_workspace();
    let _ = workspace.commit_all();
    write_stub_bin(
        &workspace,
        "cargo",
        r#"#!/usr/bin/env bash
set -euo pipefail
count=0
[[ -f "$ATTEMPT_COUNT_FILE" ]] && count=$(cat "$ATTEMPT_COUNT_FILE")
count=$((count + 1))
printf '%s\n' "$count" >"$ATTEMPT_COUNT_FILE"
printf 'ATTEMPT=%s NO_TESTS=%s ARGS=%s\n' "$count" "${NEXTEST_NO_TESTS:-}" "$*" >>"$STUB_LOG"
mkdir -p target/nextest/ci
case "${STUB_MODE}:${count}" in
  pass_on_retry:1)
    cat >target/nextest/ci/junit.xml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="0.6">
  <testsuite name="goodfetch-engine::it" tests="3" failures="1" time="0.6">
    <testcase classname="goodfetch-engine::it" name="nav::stable_1" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="nav::flaky_1" time="0.3"><failure message="race">boom</failure></testcase>
    <testcase classname="goodfetch-engine::it" name="nav::stable_2" time="0.2"/>
  </testsuite>
</testsuites>
XML
    exit 100
    ;;
  pass_on_retry:2)
    cat >target/nextest/ci/junit.xml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0" errors="0" time="0.2">
  <testsuite name="goodfetch-engine::it" tests="1" failures="0" time="0.2">
    <testcase classname="goodfetch-engine::it" name="nav::flaky_1" time="0.2"/>
  </testsuite>
</testsuites>
XML
    exit 0
    ;;
  fail_on_retry:1)
    cat >target/nextest/ci/junit.xml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1" errors="0" time="0.4">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1" time="0.4">
    <testcase classname="goodfetch-engine::it" name="nav::stable_1" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="nav::real_bug" time="0.3"><failure message="bug">broken</failure></testcase>
  </testsuite>
</testsuites>
XML
    exit 100
    ;;
  fail_on_retry:2)
    cat >target/nextest/ci/junit.xml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="1" errors="0" time="0.3">
  <testsuite name="goodfetch-engine::it" tests="1" failures="1" time="0.3">
    <testcase classname="goodfetch-engine::it" name="nav::real_bug" time="0.3"><failure message="bug">still broken</failure></testcase>
  </testsuite>
</testsuites>
XML
    exit 100
    ;;
  over_cap:1)
    cat >target/nextest/ci/junit.xml <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="3" errors="0" time="0.6">
  <testsuite name="goodfetch-engine::it" tests="3" failures="3" time="0.6">
    <testcase classname="goodfetch-engine::it" name="nav::f1" time="0.2"><failure>1</failure></testcase>
    <testcase classname="goodfetch-engine::it" name="nav::f2" time="0.2"><failure>2</failure></testcase>
    <testcase classname="goodfetch-engine::it" name="nav::f3" time="0.2"><failure>3</failure></testcase>
  </testsuite>
</testsuites>
XML
    exit 100
    ;;
  *)
    echo "unexpected invocation ${STUB_MODE}:${count}" >&2
    exit 99
    ;;
esac
"#,
    );
    let stub_dir = workspace.path().join("stubs");
    let path_env = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let log_path = workspace.path().join("cargo-retry.log");
    let count_path = workspace.path().join("attempt.count");

    let run_mode = |mode: &str| {
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_file(&count_path);
        let _ = std::fs::remove_dir_all(workspace.path().join("target/junit"));
        workspace.write("target/release-suite/tests.tar.zst", b"");
        let out = workspace
            .command("bash")
            .arg(workspace.path().join("ci/release/cell.sh"))
            .arg("rust")
            .env("PATH", &path_env)
            .env("CELL", "linux-x64-gnu")
            .env("TARGET", "x86_64-unknown-linux-gnu")
            .env("SHARD", "2/4")
            .env("GOODFETCH_SKIP_DOCTESTS", "1")
            .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
            .env("GITHUB_REPOSITORY", "goodfetch/goodfetch")
            .env("GITHUB_RUN_ID", "55555")
            .env("STUB_MODE", mode)
            .env("STUB_LOG", &log_path)
            .env("ATTEMPT_COUNT_FILE", &count_path)
            .output()
            .unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        (out, log)
    };

    // 1. Isolated 1-failure FAIL -> PASS merges full shard + archives raw attempts + writes audit.
    let (out, log) = run_mode("pass_on_retry");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(log.lines().count(), 2, "expected 2 attempts:\n{log}");
    let attempt2_line = log.lines().nth(1).unwrap();
    assert!(attempt2_line.contains("NO_TESTS=fail"), "{attempt2_line}");
    assert!(
        attempt2_line.contains("(binary_id(=goodfetch-engine::it) & test(=nav::flaky_1))"),
        "{attempt2_line}"
    );
    assert!(
        !attempt2_line.contains("--partition"),
        "attempt 2 must not re-partition filtered IDs: {attempt2_line}"
    );
    assert!(
        workspace
            .read("target/junit/raw-attempts/nextest-linux-x64-gnu-attempt-1.xml")
            .is_some()
    );
    assert!(
        workspace
            .read("target/junit/raw-attempts/nextest-linux-x64-gnu-attempt-2.xml")
            .is_some()
    );
    let merged_xml = workspace.read_text("target/junit/nextest-linux-x64-gnu.xml");
    assert!(merged_xml.contains(r#"tests="3""#), "{merged_xml}");
    assert!(merged_xml.contains(r#"failures="0""#), "{merged_xml}");
    assert!(merged_xml.contains("nav::stable_1"), "{merged_xml}");
    assert!(merged_xml.contains("nav::stable_2"), "{merged_xml}");
    assert!(merged_xml.contains("nav::flaky_1"), "{merged_xml}");
    let audit_json = json(&workspace.read_text("target/junit/release-flake-audit.json"));
    assert_eq!(audit_json.as_array().unwrap().len(), 1);
    assert_eq!(audit_json[0]["cell"], "linux-x64-gnu");
    assert_eq!(audit_json[0]["runner"], "nextest");
    assert_eq!(
        audit_json[0]["test_id"],
        "goodfetch-engine::it nav::flaky_1"
    );
    assert_eq!(
        audit_json[0]["run_url"],
        "https://github.com/goodfetch/goodfetch/actions/runs/55555"
    );
    let audit_tsv = workspace.read_text("target/junit/release-flake-audit.tsv");
    assert!(
        audit_tsv.contains("linux-x64-gnu\tnextest\tgoodfetch-engine::it nav::flaky_1\t"),
        "{audit_tsv}"
    );

    // 2. Attempt-2 failure stays red, keeps raw attempts + restores attempt-1 full XML, writes NO flake audit.
    let (out, log) = run_mode("fail_on_retry");
    assert_eq!(out.status.code(), Some(100));
    assert_eq!(log.lines().count(), 2, "expected 2 attempts:\n{log}");
    assert!(
        workspace
            .read("target/junit/raw-attempts/nextest-linux-x64-gnu-attempt-1.xml")
            .is_some()
    );
    assert!(
        workspace
            .read("target/junit/raw-attempts/nextest-linux-x64-gnu-attempt-2.xml")
            .is_some()
    );
    assert!(
        workspace
            .read("target/junit/release-flake-audit.json")
            .is_none()
    );
    let restored = workspace.read_text("target/junit/nextest-linux-x64-gnu.xml");
    assert!(restored.contains("nav::stable_1"), "{restored}");
    assert!(restored.contains("<failure"), "{restored}");

    // 3. >2 failures fails immediately with NO retry and NO raw-attempts or audit.
    let (out, log) = run_mode("over_cap");
    assert_eq!(out.status.code(), Some(100));
    assert_eq!(
        log.lines().count(),
        1,
        "expected exactly 1 attempt (no retry on >2 failures):\n{log}"
    );
    assert!(
        workspace
            .read("target/junit/raw-attempts/nextest-linux-x64-gnu-attempt-1.xml")
            .is_none()
    );
    assert!(
        workspace
            .read("target/junit/release-flake-audit.json")
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn cell_sh_typescript_docs_site_and_python_retry_pass_paths_merge_junit_and_write_audit() {
    let workspace = setup_cell_sh_workspace();
    let _ = workspace.commit_all();
    write_stub_bin(
        &workspace,
        "pnpm",
        r#"#!/usr/bin/env bash
set -euo pipefail
# exec <runner> ...
runner=$2
count_file="${STUB_DIR}/${runner}.count"
count=0
[[ -f "$count_file" ]] && count=$(cat "$count_file")
count=$((count + 1))
printf '%s\n' "$count" >"$count_file"
printf 'RUNNER=%s ATTEMPT=%s ARGS=%s\n' "$runner" "$count" "$*" >>"$STUB_LOG"
if [[ "$runner" == "vitest" ]]; then
  junit=""
  for a in "$@"; do
    case "$a" in --outputFile.junit=*) junit=${a#--outputFile.junit=} ;; esac
  done
  mkdir -p "$(dirname "$junit")"
  if [[ $count -eq 1 ]]; then
    cat >"$junit" <<'XML'
<testsuites tests="2" failures="1"><testsuite name="a.test.ts" tests="2" failures="1">
  <testcase classname="a.test.ts" name="suite > stable" time="0.1"/>
  <testcase classname="a.test.ts" name="suite > flaky_ts" time="0.2"><failure>race</failure></testcase>
</testsuite></testsuites>
XML
    exit 1
  fi
  cat >"$junit" <<'XML'
<testsuites tests="1" failures="0"><testsuite name="a.test.ts" tests="1" failures="0">
  <testcase classname="a.test.ts" name="suite > flaky_ts" time="0.1"/>
</testsuite></testsuites>
XML
  exit 0
elif [[ "$runner" == "playwright" ]]; then
  junit="${PLAYWRIGHT_JUNIT_OUTPUT_FILE:?missing PLAYWRIGHT_JUNIT_OUTPUT_FILE}"
  mkdir -p "$(dirname "$junit")"
  if [[ $count -eq 1 ]]; then
    cat >"$junit" <<'XML'
<testsuites tests="2" failures="1"><testsuite name="docs.spec.ts" tests="2" failures="1">
  <testcase classname="docs.spec.ts" name="Docs › stable" time="0.1"/>
  <testcase classname="docs.spec.ts" name="Docs › flaky_pw" time="0.2"><failure>race</failure></testcase>
</testsuite></testsuites>
XML
    exit 1
  fi
  cat >"$junit" <<'XML'
<testsuites tests="1" failures="0"><testsuite name="docs.spec.ts" tests="1" failures="0">
  <testcase classname="docs.spec.ts" name="Docs › flaky_pw" time="0.1"/>
</testsuite></testsuites>
XML
  exit 0
fi
exit 99
"#,
    );
    write_stub_bin(
        &workspace,
        "uv",
        r#"#!/usr/bin/env bash
set -euo pipefail
count_file="${STUB_DIR}/pytest.count"
count=0
[[ -f "$count_file" ]] && count=$(cat "$count_file")
count=$((count + 1))
printf '%s\n' "$count" >"$count_file"
printf 'RUNNER=pytest ATTEMPT=%s ARGS=%s\n' "$count" "$*" >>"$STUB_LOG"
junit=""
for a in "$@"; do
  case "$a" in --junitxml=*) junit=${a#--junitxml=} ;; esac
done
mkdir -p "$(dirname "$junit")"
if [[ $count -eq 1 ]]; then
  cat >"$junit" <<'XML'
<testsuites><testsuite name="pytest" tests="2" failures="1">
  <testcase classname="sdks.python.collie.tests.test_a" name="test_stable" time="0.1"/>
  <testcase classname="sdks.python.collie.tests.test_a" name="test_flaky_py" time="0.2"><failure>race</failure></testcase>
</testsuite></testsuites>
XML
  exit 1
fi
cat >"$junit" <<'XML'
<testsuites><testsuite name="pytest" tests="1" failures="0">
  <testcase classname="sdks.python.collie.tests.test_a" name="test_flaky_py" time="0.1"/>
</testsuite></testsuites>
XML
exit 0
"#,
    );

    let stub_dir = workspace.path().join("stubs");
    let path_env = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let log_path = workspace.path().join("non-rust-retry.log");

    // 1. docs-site (Playwright) retry passes, omits --shard and --pass-with-no-tests on attempt 2.
    let out = workspace
        .command("bash")
        .arg(workspace.path().join("ci/release/cell.sh"))
        .arg("docs-site")
        .env("PATH", &path_env)
        .env("CELL", "linux-x64-gnu")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("SHARD", "3/8")
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("STUB_DIR", &stub_dir)
        .env("STUB_LOG", &log_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "docs-site stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let playwright_merged = workspace.read_text("target/junit/playwright.xml");
    assert!(
        playwright_merged.contains("Docs › stable"),
        "{playwright_merged}"
    );
    assert!(
        playwright_merged.contains("Docs › flaky_pw"),
        "{playwright_merged}"
    );
    assert!(
        playwright_merged.contains(r#"failures="0""#),
        "{playwright_merged}"
    );
    let playwright_log = std::fs::read_to_string(&log_path).unwrap();
    let playwright_attempt2 = playwright_log.lines().nth(1).unwrap();
    assert!(
        playwright_attempt2.contains(r"--grep=(?:^| )(?:docs\.spec\.ts Docs flaky_pw)(?: |$)"),
        "{playwright_attempt2}"
    );
    assert!(
        !playwright_attempt2.contains("--shard="),
        "{playwright_attempt2}"
    );
    assert!(
        !playwright_attempt2.contains("--pass-with-no-tests"),
        "{playwright_attempt2}"
    );

    // 2. typescript (Vitest + Playwright) passes on Vitest retry (Playwright resets count cleanly).
    let _ = std::fs::remove_file(stub_dir.join("playwright.count"));
    let _ = std::fs::remove_file(&log_path);
    let out = workspace
        .command("bash")
        .arg(workspace.path().join("ci/release/cell.sh"))
        .arg("typescript")
        .env("PATH", &path_env)
        .env("CELL", "linux-x64-gnu")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("SHARD", "2/4")
        .env("GOODFETCH_NODE_LINES", format!("24={}", stub_dir.display()))
        .env("GOODFETCH_BROWSERS_PATH", workspace.path().join("browsers"))
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("STUB_DIR", &stub_dir)
        .env("STUB_LOG", &log_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "typescript stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let vitest_merged = workspace.read_text("target/junit/vitest-node24.xml");
    assert!(vitest_merged.contains("suite > stable"), "{vitest_merged}");
    assert!(
        vitest_merged.contains("suite > flaky_ts"),
        "{vitest_merged}"
    );
    assert!(vitest_merged.contains(r#"failures="0""#), "{vitest_merged}");
    let ts_log = std::fs::read_to_string(&log_path).unwrap();
    let vitest_attempt2 = ts_log
        .lines()
        .find(|line| line.starts_with("RUNNER=vitest ATTEMPT=2"))
        .unwrap();
    assert!(
        vitest_attempt2.contains("--testNamePattern=^(?:suite > flaky_ts)$"),
        "{vitest_attempt2}"
    );
    assert!(!vitest_attempt2.contains("--shard="), "{vitest_attempt2}");

    // 3. python (pytest) passes on retry, runs exact node ID without `-n auto`.
    let _ = std::fs::remove_file(&log_path);
    let out = workspace
        .command("bash")
        .arg(workspace.path().join("ci/release/cell.sh"))
        .arg("python")
        .env("PATH", &path_env)
        .env("CELL", "linux-x64-gnu")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("GOODFETCH_PYTHONS", "3.14.2")
        .env("GOODFETCH_PYTHON_FILTER", "3.14")
        .env("GOODFETCH_BROWSERS_PATH", workspace.path().join("browsers"))
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("STUB_DIR", &stub_dir)
        .env("STUB_LOG", &log_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "python stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pytest_merged = workspace.read_text("target/junit/pytest-3.14.2.xml");
    assert!(pytest_merged.contains("test_stable"), "{pytest_merged}");
    assert!(pytest_merged.contains("test_flaky_py"), "{pytest_merged}");
    assert!(pytest_merged.contains(r#"failures="0""#), "{pytest_merged}");
    let pytest_log = std::fs::read_to_string(&log_path).unwrap();
    let pytest_attempt2 = pytest_log.lines().nth(1).unwrap();
    assert!(
        pytest_attempt2.contains("sdks/python/collie/tests/test_a.py::test_flaky_py"),
        "{pytest_attempt2}"
    );
    assert!(!pytest_attempt2.contains("-n auto"), "{pytest_attempt2}");

    // Audit JSON accumulated all 4 FAIL -> PASS retries cleanly (docs-site + vitest + playwright + pytest).
    let audit = json(&workspace.read_text("target/junit/release-flake-audit.json"));
    assert_eq!(audit.as_array().unwrap().len(), 4, "{audit}");
}

#[test]
fn release_suite_workflow_wires_record_flakes_after_cells_and_before_caches_and_budgets() {
    let root = crate::common::workspace::repo_root();
    let text = std::fs::read_to_string(root.join(".github/workflows/release-suite.yml")).unwrap();
    let doc: serde_json::Value = serde_saphyr::from_str(&text).unwrap();
    let jobs = doc["jobs"].as_object().unwrap();

    let record_flakes = jobs
        .get("record-flakes")
        .expect("missing record-flakes job");
    assert_eq!(record_flakes["if"], "!cancelled()");
    assert_eq!(record_flakes["permissions"]["actions"], "read");
    assert_eq!(record_flakes["permissions"]["contents"], "read");
    assert_eq!(record_flakes["permissions"]["issues"], "write");

    let needs: Vec<&str> = record_flakes["needs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(needs.contains(&"linux-x64-gnu"));
    assert!(needs.contains(&"linux-x64-gnu-python"));
    assert!(needs.contains(&"linux-x64-docs-site"));
    assert!(needs.contains(&"windows-x64"));
    assert!(needs.contains(&"macos-arm64"));
    assert!(needs.contains(&"macos-x64"));

    let steps = record_flakes["steps"].as_array().unwrap();
    let download = steps
        .iter()
        .find(|s| {
            s.get("uses")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|u| u.starts_with("actions/download-artifact@"))
        })
        .expect("missing download-artifact step in record-flakes");
    assert_eq!(download["with"]["pattern"], "junit-release-dispatch-*");
    assert!(
        download["with"].get("merge-multiple").is_none()
            || download["with"]["merge-multiple"] == false,
        "download-artifact must keep per-artifact subdirectories so shard audit files do not overwrite each other"
    );

    let caches_needs: Vec<&str> = jobs["caches"]["needs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let budgets_needs: Vec<&str> = jobs["budgets"]["needs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(caches_needs.contains(&"record-flakes"));
    assert!(budgets_needs.contains(&"record-flakes"));
}

#[test]
fn merge_retry_junit_cli_discards_vitest_non_retried_skipped_siblings() {
    let workspace = Workspace::from_fixture("empty");

    // Real Vitest `--testNamePattern` emits `<skipped/>` for all non-matching
    // tests in the workspace (both same-shard passing tests and other-shard tests).
    let vitest_a1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="0.600">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="3" failures="1" skipped="1" time="0.600">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_pass" time="0.200"/>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_skip" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky_ts" time="0.400"><failure message="race">boom</failure></testcase>
  </testsuite>
</testsuites>"#;
    let vitest_a2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="5" failures="0" errors="0" time="0.150">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="3" failures="0" skipped="2" time="0.150">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_pass" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > stable_skip" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky_ts" time="0.150"/>
  </testsuite>
  <testsuite name="sdks/typescript/collie/src/other.test.ts" tests="2" failures="0" skipped="2" time="0.000">
    <testcase classname="sdks/typescript/collie/src/other.test.ts" name="other > shard1_only" time="0.000"><skipped/></testcase>
    <testcase classname="sdks/typescript/collie/src/other.test.ts" name="other > shard4_only" time="0.000"><skipped/></testcase>
  </testsuite>
</testsuites>"#;
    workspace.write("vitest-a1.xml", vitest_a1.as_bytes());
    workspace.write("vitest-a2.xml", vitest_a2.as_bytes());

    let vitest_outcome = workspace.xtask(&[
        "release-suite",
        "merge-retry-junit",
        "--runner",
        "vitest",
        "--attempt1",
        "vitest-a1.xml",
        "--attempt2",
        "vitest-a2.xml",
        "--out",
        "target/junit/vitest-node24.xml",
    ]);
    assert_eq!(vitest_outcome.code, 0, "stderr: {}", vitest_outcome.stderr);
    let vitest_xml = workspace.read_text("target/junit/vitest-node24.xml");
    assert!(vitest_xml.contains(r#"tests="3""#), "{vitest_xml}");
    assert!(vitest_xml.contains(r#"failures="0""#), "{vitest_xml}");
    assert!(vitest_xml.contains(r#"skipped="1""#), "{vitest_xml}");
    assert!(!vitest_xml.contains("other.test.ts"), "{vitest_xml}");
    assert!(!vitest_xml.contains("shard1_only"), "{vitest_xml}");
    assert!(!vitest_xml.contains("<failure"), "{vitest_xml}");
}

#[test]
fn merge_retry_junit_cli_handles_multi_project_playwright_skips_and_preserves_hostname() {
    let workspace = Workspace::from_fixture("empty");

    // Real multi-project Playwright (`known-issues.spec.ts`) emits `<skipped/>`
    // for sibling projects (`default`, `firefox`, `translation`, `elsewhere`)
    // alongside `Passed` for `webkit`, with `hostname="<project>"`.
    let pw_a1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="0.900">
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="default" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="firefox" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="webkit" tests="1" failures="1" skipped="0" time="0.900">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.900"><failure message="race">boom</failure></testcase>
  </testsuite>
</testsuites>"#;
    let pw_a2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="5" failures="0" errors="0" time="0.300">
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="default" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="firefox" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="webkit" tests="1" failures="0" skipped="0" time="0.300">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.300"/>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="translation" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
  <testsuite name="test-support/typescript/tests/known-issues.spec.ts" hostname="elsewhere" tests="1" failures="0" skipped="1" time="0.000">
    <testcase classname="test-support/typescript/tests/known-issues.spec.ts" name="WebKit CSP › inline style" time="0.000"><skipped/></testcase>
  </testsuite>
</testsuites>"#;
    workspace.write("pw-a1.xml", pw_a1.as_bytes());
    workspace.write("pw-a2.xml", pw_a2.as_bytes());

    let playwright_outcome = workspace.xtask(&[
        "release-suite",
        "merge-retry-junit",
        "--runner",
        "playwright",
        "--attempt1",
        "pw-a1.xml",
        "--attempt2",
        "pw-a2.xml",
        "--out",
        "target/junit/playwright-node24.xml",
    ]);
    assert_eq!(
        playwright_outcome.code, 0,
        "stderr: {}",
        playwright_outcome.stderr
    );
    let playwright_xml = workspace.read_text("target/junit/playwright-node24.xml");
    assert!(playwright_xml.contains(r#"tests="3""#), "{playwright_xml}");
    assert!(
        playwright_xml.contains(r#"failures="0""#),
        "{playwright_xml}"
    );
    assert!(
        playwright_xml.contains(r#"hostname="default""#),
        "{playwright_xml}"
    );
    assert!(
        playwright_xml.contains(r#"hostname="firefox""#),
        "{playwright_xml}"
    );
    assert!(
        playwright_xml.contains(r#"hostname="webkit""#),
        "{playwright_xml}"
    );
    assert!(
        !playwright_xml.contains(r#"hostname="translation""#),
        "{playwright_xml}"
    );
    assert!(
        !playwright_xml.contains(r#"hostname="elsewhere""#),
        "{playwright_xml}"
    );
    assert!(!playwright_xml.contains("<failure"), "{playwright_xml}");
}

#[cfg(unix)]
#[test]
fn cell_sh_retry_clears_stale_attempt2_junit_before_running_attempt2() {
    let workspace = setup_cell_sh_workspace();
    let _ = workspace.commit_all();
    // Pre-seed a stale passing attempt-2 XML before running `vitest`: if
    // attempt 2 exits 0 without writing fresh JUnit XML, `cell.sh` must NOT
    // reuse the stale attempt-2 artifact.
    workspace.write(
        "target/junit/raw-attempts/vitest-node24-attempt-2.xml",
        br#"<testsuites tests="1" failures="0"><testsuite name="a.test.ts" tests="1"><testcase classname="a.test.ts" name="suite > flaky_ts" time="0.1"/></testsuite></testsuites>"#,
    );
    write_stub_bin(
        &workspace,
        "pnpm",
        r#"#!/usr/bin/env bash
set -euo pipefail
runner=$2
count_file="${STUB_DIR}/${runner}.count"
count=0
[[ -f "$count_file" ]] && count=$(cat "$count_file")
count=$((count + 1))
printf '%s\n' "$count" >"$count_file"
if [[ "$runner" == "vitest" ]]; then
  junit=""
  for a in "$@"; do
    case "$a" in --outputFile.junit=*) junit=${a#--outputFile.junit=} ;; esac
  done
  mkdir -p "$(dirname "$junit")"
  if [[ $count -eq 1 ]]; then
    cat >"$junit" <<'XML'
<testsuites tests="2" failures="1"><testsuite name="a.test.ts" tests="2" failures="1">
  <testcase classname="a.test.ts" name="suite > stable" time="0.1"/>
  <testcase classname="a.test.ts" name="suite > flaky_ts" time="0.2"><failure>race</failure></testcase>
</testsuite></testsuites>
XML
    exit 1
  fi
  # Attempt 2 exits 0 WITHOUT writing fresh JUnit XML.
  exit 0
fi
exit 0
"#,
    );
    let stub_dir = workspace.path().join("stubs");
    let path_env = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = workspace
        .command("bash")
        .arg(workspace.path().join("ci/release/cell.sh"))
        .arg("typescript")
        .env("PATH", &path_env)
        .env("CELL", "linux-x64-gnu")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("SHARD", "2/4")
        .env("GOODFETCH_NODE_LINES", format!("24={}", stub_dir.display()))
        .env("GOODFETCH_BROWSERS_PATH", workspace.path().join("browsers"))
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("STUB_DIR", &stub_dir)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "stale attempt-2 XML must not turn a retry without fresh JUnit green"
    );
    assert!(
        workspace
            .read("target/junit/raw-attempts/vitest-node24-attempt-2.xml")
            .is_none(),
        "stale attempt-2 XML should have been removed before attempt 2"
    );
    assert!(
        workspace
            .read("target/junit/release-flake-audit.json")
            .is_none()
    );
}

#[rstest]
#[case::linux_x64_gnu("linux-x64-gnu")]
#[case::linux_x64_musl("linux-x64-musl")]
#[case::linux_arm64_gnu("linux-arm64-gnu")]
#[case::linux_arm64_musl("linux-arm64-musl")]
#[case::windows_x64("windows-x64")]
#[case::macos_arm64("macos-arm64")]
#[case::macos_x64("macos-x64")]
fn release_suite_workflow_stages_features_audit_from_cell_junit(#[case] cell: &str) {
    let root = crate::common::workspace::repo_root();
    let suite_text =
        std::fs::read_to_string(root.join(".github/workflows/release-suite.yml")).unwrap();
    let suite_doc: serde_json::Value = serde_saphyr::from_str(&suite_text).unwrap();
    let suite_jobs = suite_doc["jobs"].as_object().unwrap();

    let steps = suite_jobs[cell]["steps"].as_array().unwrap();
    let stage_step = steps
        .iter()
        .find(|step| {
            step.get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| name.starts_with("Stage features-audit inputs"))
        })
        .unwrap_or_else(|| panic!("missing Stage features-audit inputs step on cell `{cell}`"));
    let run = stage_step["run"].as_str().unwrap();
    assert!(
        run.contains("target/junit/nextest-${CELL}.xml"),
        "cell `{cell}` must stage target/junit/nextest-${{CELL}}.xml, got:\n{run}"
    );
    assert!(
        !run.contains("target/nextest/ci/junit.xml"),
        "cell `{cell}` must not read target/nextest/ci/junit.xml (overwritten by cell.sh lazyfs), got:\n{run}"
    );
}

#[rstest]
#[case::linux_x64_perf("linux-x64-perf", "linux-x64-gnu")]
#[case::linux_arm64_perf("linux-arm64-perf", "linux-arm64-gnu")]
fn release_perf_workflow_handles_spaced_cells(#[case] job_id: &str, #[case] cell: &str) {
    let root = crate::common::workspace::repo_root();
    let perf_text =
        std::fs::read_to_string(root.join(".github/workflows/release-perf.yml")).unwrap();
    let perf_doc: serde_json::Value = serde_saphyr::from_str(&perf_text).unwrap();
    let perf_jobs = perf_doc["jobs"].as_object().unwrap();
    let cond = perf_jobs[job_id]["if"].as_str().unwrap();
    assert!(
        cond.contains(&format!(",{cell},")) && cond.contains(&format!(", {cell},")),
        "release-perf job `{job_id}` must match both compact and space-after-comma `inputs.cells`, got: {cond}"
    );
}
