//! Shared helpers used across multiple `xtask` integration test binaries.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::workspace::{Outcome, Workspace};

/// The `affected` fixture as a git repository whose `main` is also `origin/main`.
pub(crate) fn repository() -> Workspace {
    let workspace = Workspace::from_fixture("affected");
    workspace.git(&["init", "--quiet", "--initial-branch=main"]);
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--message", "Add the fixture"]);
    workspace.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    workspace.git(&["switch", "--quiet", "--create", "change"]);
    workspace
}

pub(crate) fn commit_all(workspace: &Workspace, message: &str) {
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--message", message]);
}

/// The value of the output's `key=value` line for `key`.
pub(crate) fn value(outcome: &Outcome, key: &str) -> String {
    let prefix = format!("{key}=");
    outcome
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no `{key}` line in:\n{}", outcome.stdout))
        .to_owned()
}

/// Waits, on the real clock, for something a process outside the test does.
pub(crate) fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "no sign of {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process `id` still runs: a zombie, which has ended and waits
/// only for its parent to reap it, does not.
pub(crate) fn runs(id: &str) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", id])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    output.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z')
}

pub(crate) fn parse_hashes(stdout: &str) -> (String, String) {
    let mut build = None;
    let mut test = None;
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("build_inputs=") {
            build = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("test_inputs=") {
            test = Some(value.to_owned());
        }
    }
    (
        build.expect("build_inputs= line"),
        test.expect("test_inputs= line"),
    )
}

/// One gungraun metric of a benchmark: its key in the summary, and the
/// head's (`new`) and the base's (`old`) values.
pub(crate) struct Metric<'a> {
    pub(crate) key: &'a str,
    pub(crate) head: Option<u64>,
    pub(crate) base: Option<u64>,
}

pub(crate) fn metric(key: &str, base: Option<u64>, head: Option<u64>) -> Metric<'_> {
    Metric { key, head, base }
}

/// The tool whose summary holds a metric.
fn tool_of(key: &str) -> &'static str {
    if key == "Ir" { "Callgrind" } else { "DHAT" }
}

/// The summary of one benchmark, with its `#[bench::id]` when it has one.
pub(crate) fn bench_summary(
    package_dir: &str,
    module_path: &str,
    id: Option<&str>,
    metrics: &[Metric<'_>],
) -> String {
    let mut profiles: Vec<(&str, serde_json::Map<String, Value>)> = Vec::new();
    for metric in metrics {
        let tool = tool_of(metric.key);
        let mut values = serde_json::Map::new();
        if let Some(head) = metric.head {
            values.insert("new".to_owned(), json!(head));
        }
        if let Some(base) = metric.base {
            values.insert("old".to_owned(), json!(base));
        }
        let entry = json!({ "change": null, "values": values });
        match profiles.iter_mut().find(|(name, _)| *name == tool) {
            Some((_, map)) => {
                map.insert(metric.key.to_owned(), entry);
            }
            None => profiles.push((
                tool,
                serde_json::Map::from_iter([(metric.key.to_owned(), entry)]),
            )),
        }
    }
    let profiles: Vec<Value> = profiles
        .into_iter()
        .map(|(tool, metrics)| {
            json!({
                "data": { "parts": [], "total": { "metrics": metrics, "regressions": [] } },
                "duration_ns": 1_000,
                "process_ns": 900,
                "started_at": "2026-10-19T08:00:00Z",
                "tool": tool,
            })
        })
        .collect();
    let (file, rest) = module_path.split_once("::").unwrap();
    let (group, function) = rest.split_once("::").unwrap();
    let mut summary = json!({
        "baselines": [null, "base"],
        "benchmark_exe": format!("target/release/deps/{file}-0123456789abcdef"),
        "benchmark_file": format!("{package_dir}/benches/{file}.rs"),
        "duration_ns": 2_000,
        "function_name": function,
        "group": group,
        "kind": "LibraryBenchmark",
        "module_path": module_path,
        "output_dir": format!("target/gungraun/{file}"),
        "package_dir": package_dir,
        "profiles": profiles,
        "project_root": "/work",
        "started_at": "2026-10-19T08:00:00Z",
        "version": "7",
    });
    if let Some(id) = id {
        summary["id"] = json!(id);
    }
    summary.to_string()
}

/// The clean typed register manifest; its one Exception expires on 2027-01-30.
pub(crate) const CLEAN_MANIFEST: &str = r##"
version = 1

[[enforced_check]]
dimension = "Rust lints"
rule = "0 warnings"
checked_by = ["cargo clippy --workspace", "just lint"]
runs_at = "merge gate"

[[enforced_check]]
dimension = "Workflow security"
rule = "0 findings"
checked_by = ["zizmor", "xtask modules", "xtask features check", "ci/check.sh"]
runs_at = "merge gate"

[[enforced_check]]
dimension = "Generated code"
rule = "current"
checked_by = ["xtask codegen --check"]
runs_at = "merge gate"

[[enforced_check]]
dimension = "Dependency bans"
rule = "0"
checked_by = ["cargo deny check … bans sources"]
runs_at = "merge gate"

[[exception]]
id = "X1"
rules = ["F1.bytes_allocated"]
path = "F1"
reason = "234.45 bytes per body byte"
owner = "The owner"
expires = "2027-01-30"
removed_by = "#1577"

[[row]]
id = "F1.parses"
path = "F1"
family = "B1"
unit = "pages"
metric = "HTML parses per page"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 1, text = "≤ 1 (0 streaming)" }
today = { not_run_yet = "#1583" }
tolerance = 0

[[row]]
id = "F1.file_opens"
path = "F1"
family = "B1"
unit = "pages"
metric = "files opened per page"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 0, text = "0" }
today = { value = 0 }
tolerance = 0

[[row]]
id = "F1.bytes_allocated"
path = "F1"
family = "perf"
unit = "body_bytes"
metric = "bytes allocated per crawled page, over its body's bytes"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 2, text = "≤ 2 (ADR 0134)" }
today = { value = 234.45 }
tolerance = 0
benchmark = "heap::crawl::in_memory_pages"

[[row]]
id = "C1.encodes"
path = "C1"
family = "B2"
unit = "commands"
metric = "encodes per CDP command"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 1, text = "1" }
today = { not_run_yet = "#1583" }
tolerance = 0

[[row]]
id = "C1.file_opens"
path = "C1"
family = "B2"
unit = "commands"
metric = "directories created and files opened per CDP command"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 0, text = "0" }
today = { not_run_yet = "#1583" }
tolerance = 0

[[row]]
id = "frontier.heap_per_url"
path = "meta"
family = "perf"
unit = "urls"
metric = "heap bytes per URL"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 8, text = "≤ 8 (ADR 0134)" }
today = { not_run_yet = "#1583" }
tolerance = 0
benchmark = "heap::frontier::enqueue"

[[row]]
id = "frontier.heap_growth_per_url"
path = "meta"
family = "perf"
unit = "urls"
metric = "heap bytes per URL from 100,000 to 1,000,000 URLs at a 1 MiB budget"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 8, text = "≤ 8 (ADR 0142)" }
today = { not_run_yet = "#1583" }
tolerance = 0
benchmark = "heap::frontier::grow"

[[row]]
id = "frontier.heap_before_spill"
path = "meta"
family = "perf"
unit = "urls"
metric = "heap bytes per URL at 100,000 URLs and the default budget"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 95, text = "≤ 95 (ADR 0142)" }
today = { not_run_yet = "#1583" }
tolerance = 0
benchmark = "heap::frontier::hold"

[[row]]
id = "run_state.heap_past_spill"
path = "meta"
family = "perf"
unit = "percent_of_budget"
metric = "heap at 1,000,000 URLs, in percent of the default budget"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
contract = { max = 110, text = "≤ 110 (ADR 0142: the budget + 10 %)" }
today = { not_run_yet = "#1583" }
tolerance = 0
benchmark = "heap::frontier::spill"

[[row]]
id = "coverage.project"
path = "meta"
family = "perf"
unit = "percent"
metric = "project line coverage"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
direction = "must_not_fall"
contract = { text = "none: a ratchet" }
today = { note = "the next job" }
tolerance = 0.005
benchmark = "just coverage all"
"##;
