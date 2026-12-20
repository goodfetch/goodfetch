//! The incremental local gate (`xtask gate`, ADR 0135): a gate run records
//! each step's result by head, and a later run on a descendant head reruns
//! the steps and members `xtask affected` finds the change since then
//! reaches, those the evidence of what each member read reaches, every check
//! that judges the whole change, and every red or missing result; it reuses
//! the rest. The local gate is repository tooling, so the module declares no
//! Feature.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac as _};
use sha2::Sha256;

use crate::common::github::GitHub;
use crate::common::helpers::{commit_all, repository, value};

#[cfg(unix)]
use crate::common::workspace::write_executable;
use crate::common::workspace::{Outcome, Workspace};

/// Now, in seconds since the Unix epoch, for every run.
const NOW: &str = "1800000000";

/// Each step's `(action, members)` and reason from the plan's
/// `<step>.action`, `<step>.members` and `<step>.why` lines, and the
/// `previous`, `head` and `stress.base` lines' heads, and the head's
/// `members` line. A step another one's units cover (`covered`, the Quick
/// suite and xtask's codegen tests) is in `covered` alone, since it runs
/// nothing whatever the records hold.
struct Plan {
    previous: String,
    head: String,
    head_members: BTreeSet<String>,
    perf_base: String,
    steps: BTreeMap<String, (String, String)>,
    covered: BTreeSet<String>,
    why: BTreeMap<String, String>,
}

/// Plans with the records in `records` and the dep-info in the `target`
/// folder beside them.
fn plan(workspace: &Workspace, records: &Path) -> Plan {
    plan_in(workspace, records, "CI=")
}

/// Plans as [`plan`] does, in the run's environment `environment`.
fn plan_in(workspace: &Workspace, records: &Path, environment: &str) -> Plan {
    plan_with(workspace, records, environment, &[])
}

/// Plans as [`plan_in`] does, with these arguments added.
fn plan_with(workspace: &Workspace, records: &Path, environment: &str, extra: &[&str]) -> Plan {
    parse(&planned(workspace, records, environment, extra))
}

/// The plan for the head checked out, as `xtask gate plan` prints it and
/// `ci/pre-merge.sh` reads it.
#[cfg(unix)]
pub(crate) fn plan_text(workspace: &Workspace, records: &Path) -> String {
    planned(workspace, records, "CI=", &[]).stdout
}

/// Runs `xtask gate plan` as [`plan_with`] does: its outcome, which passed.
fn planned(workspace: &Workspace, records: &Path, environment: &str, extra: &[&str]) -> Outcome {
    planned_at(workspace, records, NOW, environment, extra, &[])
}

/// Plans as [`plan`] does, at `now`.
fn plan_at(workspace: &Workspace, records: &Path, now: &str) -> Plan {
    parse(&planned_at(workspace, records, now, "CI=", &[], &[]))
}

/// Plans as [`plan`] does, reading the quarantined tests' issues from
/// `github` with a token.
fn plan_reading_issues(workspace: &Workspace, records: &Path, github: &GitHub) -> Plan {
    parse(&planned_at(
        workspace,
        records,
        NOW,
        "CI=",
        &["--api-url", github.url()],
        &[("GITHUB_TOKEN", "a-read-token".as_ref())],
    ))
}

/// Runs `xtask gate plan` as [`planned`] does, at `now`, with these
/// variables added.
fn planned_at(
    workspace: &Workspace,
    records: &Path,
    now: &str,
    environment: &str,
    extra: &[&str],
    variables: &[(&str, &std::ffi::OsStr)],
) -> Outcome {
    let target = target(records);
    let records = records.to_string_lossy();
    let target = target.to_string_lossy();
    let mut args = vec![
        "gate",
        "plan",
        "--records",
        &records,
        "--now",
        now,
        "--target-dir",
        &target,
        "--environment",
        environment,
    ];
    args.extend(extra);
    let outcome = workspace.xtask_with_env(&args, variables);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    outcome
}

fn parse(outcome: &Outcome) -> Plan {
    let mut plan = Plan {
        previous: String::new(),
        head: String::new(),
        head_members: BTreeSet::new(),
        perf_base: String::new(),
        steps: BTreeMap::new(),
        covered: BTreeSet::new(),
        why: BTreeMap::new(),
    };
    for line in outcome.stdout.lines() {
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("a plan line is `<key>=<value>`, not {line:?}"));
        match key.split_once('.') {
            None => match key {
                "previous" => value.clone_into(&mut plan.previous),
                "head" => value.clone_into(&mut plan.head),
                "members" => {
                    plan.head_members = value.split(' ').map(str::to_owned).collect();
                }
                "unowned" => {}
                _ => panic!("an unexpected plan line: {line:?}"),
            },
            Some(("perf", "base")) => value.clone_into(&mut plan.perf_base),
            Some((step, "action")) if value == "covered" => {
                plan.covered.insert(step.to_owned());
            }
            Some((step, "action")) => {
                value.clone_into(&mut plan.steps.entry(step.to_owned()).or_default().0);
            }
            Some((step, "members")) if plan.covered.contains(step) => {
                assert_eq!(value, "-", "a covered step runs no member: {line:?}");
            }
            Some((step, "members")) => {
                value.clone_into(&mut plan.steps.entry(step.to_owned()).or_default().1);
            }
            Some((step, "why")) => {
                plan.why.insert(step.to_owned(), value.to_owned());
            }
            Some((_, "earned") | ("earned", "file") | ("host", "tag")) => {}
            Some(_) => panic!("an unexpected plan line: {line:?}"),
        }
    }
    plan
}

fn record_outcome(workspace: &Workspace, records: &Path, head: &str, step: &str) -> Outcome {
    workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--now",
        NOW,
        "--step",
        step,
        "--status",
        "pass",
    ])
}

fn record(workspace: &Workspace, records: &Path, head: &str, step: &str, status: &str) {
    let mut args = vec![
        "gate".to_owned(),
        "record".to_owned(),
        "--by".to_owned(),
        "merge".to_owned(),
        "--records".to_owned(),
        records.to_string_lossy().into_owned(),
        "--head".to_owned(),
        head.to_owned(),
        "--now".to_owned(),
        NOW.to_owned(),
        "--step".to_owned(),
        step.to_owned(),
        "--status".to_owned(),
        status.to_owned(),
    ];
    if step == "docs-site-axe" && status == "pass" {
        let build_dir = records.join("synthetic-docs-site");
        std::fs::create_dir_all(&build_dir).unwrap();
        std::fs::write(
            build_dir.join("sitemap.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>https://goodfetch.dev/docs/</loc></url></urlset>"#,
        )
        .unwrap();
        std::fs::write(build_dir.join("index.html"), "<html><body>ok</body></html>").unwrap();
        let junit_path = records.join("synthetic-docs-axe.xml");
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">"#,
        );
        for theme in ["light", "dark"] {
            for shard in 1..=16 {
                let _ = std::fmt::Write::write_fmt(
                    &mut xml,
                    format_args!(
                        r#"<testcase classname="website/tests/pages.spec.ts" name="in the {theme} theme › every page of next passes axe (shard {shard}/16)" time="0.1"><system-out>goodfetch-docs-axe-pass	{theme}	/</system-out></testcase>"#
                    ),
                );
            }
        }
        xml.push_str("</testsuite></testsuites>");
        std::fs::write(&junit_path, xml).unwrap();
        args.push("--docs-build-dir".to_owned());
        args.push(build_dir.to_string_lossy().into_owned());
        args.push("--junit".to_owned());
        args.push(junit_path.to_string_lossy().into_owned());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let outcome = workspace.xtask(&arg_refs);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

fn close_run(workspace: &Workspace, records: &Path, head: &str) {
    let outcome = workspace.xtask(&[
        "gate",
        "close",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
    ]);
    assert_eq!(outcome.code, 0, "close {head}: {}", outcome.stderr);
}

fn action<'a>(plan: &'a Plan, step: &str) -> (&'a str, &'a str) {
    let (action, members) = &plan.steps[step];
    (action, members)
}

fn members(plan: &Plan, step: &str) -> BTreeSet<String> {
    action(plan, step).1.split(' ').map(str::to_owned).collect()
}

/// The Cargo target folder beside the records.
fn target(records: &Path) -> PathBuf {
    records.with_file_name("target")
}

/// Writes a signed gate record `<head>.tsv` under `records` using the
/// workspace's isolated host gate key, creating a deterministic key if none
/// exists yet.
pub(crate) fn write_signed_record(
    _workspace: &Workspace,
    records: &Path,
    head: &str,
    lines: &[&str],
) {
    let key_path = Workspace::gate_key_path();
    if !key_path.exists() {
        if let Some(parent) = key_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(
            &key_path,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
    }
    let key_text = std::fs::read_to_string(&key_path).unwrap();
    let key_bytes = key_text.trim().as_bytes();
    let mut rendered = String::new();
    for line in lines {
        let mut mac = Hmac::<Sha256>::new_from_slice(key_bytes).unwrap();
        mac.update(format!("{head}\n{line}").as_bytes());
        let tag = mac.finalize().into_bytes();
        let mut hex = String::with_capacity(64);
        for byte in tag {
            let _ = write!(hex, "{byte:02x}");
        }
        let _ = writeln!(rendered, "{line}\t{hex}");
    }
    std::fs::create_dir_all(records).unwrap();
    let _ = std::fs::remove_file(records.join(format!("{head}.active")));
    std::fs::write(records.join(format!("{head}.tsv")), rendered).unwrap();
}

/// The records' folder, outside the repository so the tree stays clean.
fn records() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let records = folder.path().join("gate-runs");
    (folder, records)
}

/// The fixture's crates, each with the folder of its source.
const CRATES: [(&str, &str); 5] = [
    ("goodfetch-engine", "crates/goodfetch-engine/src/lib.rs"),
    (
        "goodfetch-conformance",
        "crates/goodfetch-conformance/src/lib.rs",
    ),
    (
        "goodfetch-frontier",
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
    ),
    (
        "goodfetch-sink-s3",
        "crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs",
    ),
    ("goodfetch-proving-ground", "proving-ground/src/main.rs"),
];

/// Writes Cargo's dep-info for each fixture crate's last build into the
/// target folder beside `records`: its root source, and the extra files
/// `extra` gives a crate.
fn dep_info(workspace: &Workspace, records: &Path, extra: &[(&str, &str)]) {
    let deps = target(records).join("debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    for (krate, source) in CRATES {
        let mut prerequisites = vec![source.to_owned()];
        prerequisites.extend(
            extra
                .iter()
                .filter(|(name, _)| *name == krate)
                .map(|(_, path)| (*path).to_owned()),
        );
        let file = deps.join(format!("{}-0.d", krate.replace('-', "_")));
        let sources: Vec<String> = prerequisites
            .iter()
            .map(|path| workspace.path().join(path).display().to_string())
            .collect();
        std::fs::write(
            &file,
            format!("{}: {}\n", file.display(), sources.join(" ")),
        )
        .unwrap();
    }
}

/// The fixture as a repository, with its records' folder and dep-info.
pub(crate) fn gated_repository(extra: &[(&str, &str)]) -> (Workspace, tempfile::TempDir, PathBuf) {
    let workspace = repository();
    let (folder, records) = records();
    dep_info(&workspace, &records, extra);
    (workspace, folder, records)
}

/// The steps of the quick and docs forms the full gate covers: the Quick
/// suite, `t2-suite`, `smoke-journeys`, xtask's codegen tests and changed
/// docs-samples (covered by Pre-merge), `counts-fast` (covered by `counts`),
/// and `lint-documents` (covered by `lint`).
fn covered_in_the_full_gate() -> BTreeSet<String> {
    BTreeSet::from([
        "codegen-tests".to_owned(),
        "counts-fast".to_owned(),
        "docs-samples-changed".to_owned(),
        "lint-documents".to_owned(),
        "quick".to_owned(),
        "smoke-journeys".to_owned(),
        "t2-suite".to_owned(),
    ])
}

/// A first run on the fixture's `change` head, with perf, TLC and the
/// Pre-merge suite green and the Kennel's checks red. It runs every step
/// but those the Pre-merge suite covers.
fn first_run(workspace: &Workspace, records: &Path) -> String {
    let first = plan(workspace, records);
    assert_eq!(first.previous, "none");
    assert!(first.steps.values().all(|(action, _)| action == "run"));
    assert_eq!(first.covered, covered_in_the_full_gate());
    for (step, status) in [
        ("perf", "pass"),
        ("tlc", "pass"),
        ("visual", "pass"),
        ("pre-merge", "pass"),
        ("kennel", "fail"),
    ] {
        record(workspace, records, &first.head, step, status);
    }
    close_run(workspace, records, &first.head);
    first.head
}

/// The members `xtask affected` selects for the change from `base` to HEAD.
fn affected_members(workspace: &Workspace, base: &str) -> BTreeSet<String> {
    let affected = workspace.xtask(&["affected", "--base", base, "--head", "HEAD"]);
    ["crates", "vitest-packages", "pytest-packages"]
        .iter()
        .flat_map(|key| {
            value(&affected, key)
                .split(' ')
                .filter(|member| !member.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn a_later_run_reruns_what_the_change_since_the_first_reaches_and_every_red_result() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = first_run(&workspace, &records);
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
        b"\"\"\"Changed.\"\"\"\n",
    );
    commit_all(&workspace, "Change the Python client");

    let second = plan(&workspace, &records);

    assert_eq!(second.previous, first);
    // What `xtask affected` selects, plus the pnpm packages, which
    // Vitest and Playwright rerun in the head's order in every run.
    let mut expected = affected_members(&workspace, &first);
    assert_eq!(
        expected,
        BTreeSet::from([
            "sdks/python/collie-client".to_owned(),
            "sdks/python/foxhound".to_owned()
        ])
    );
    expected.extend([
        "sdks/typescript/collie-client".to_owned(),
        "sdks/typescript/foxhound".to_owned(),
    ]);
    assert_eq!(action(&second, "pre-merge").0, "part");
    assert_eq!(members(&second, "pre-merge"), expected);
    assert!(
        second.why["pre-merge"].contains("in the head's test order"),
        "{}",
        second.why["pre-merge"]
    );
    // Green, and reached by nothing that changed.
    assert_eq!(action(&second, "perf").0, "reuse");
    assert_eq!(action(&second, "tlc").0, "reuse");
    // Red on the first head: never reused.
    assert_eq!(action(&second, "kennel"), ("run", "-"));
    // Covered by the Pre-merge suite's units, whatever the records hold.
    assert_eq!(second.covered, covered_in_the_full_gate());
    // Never recorded on the first head.
    assert_eq!(action(&second, "msrv"), ("run", "-"));
    for step in [
        "dco",
        "commit-messages",
        "floor-guard",
        "lint",
        "audit",
        "commit-leaks",
        "notices",
    ] {
        assert_eq!(action(&second, step).0, "run", "{step}");
    }
}

/// A crate whose build read a changed file outside its folder, as
/// `include_str!("../../TESTING.md")` does, reruns, with its dependants
/// (the review's F5); a crate with no dep-info reruns too.
#[test]
fn the_evidence_of_what_a_crate_read_reruns_it_and_missing_evidence_fails_closed() {
    let (workspace, _folder, records) = gated_repository(&[("goodfetch-engine", "TESTING.md")]);
    workspace.write("TESTING.md", b"# Testing\n");
    commit_all(&workspace, "Add the testing guide");
    first_run(&workspace, &records);
    std::fs::remove_file(target(&records).join("debug/deps/goodfetch_sink_s3-0.d")).unwrap();
    workspace.write("TESTING.md", b"# Testing, reworded\n");
    commit_all(&workspace, "Reword the testing guide");

    let second = plan(&workspace, &records);

    let rerun = members(&second, "pre-merge");
    for krate in [
        "goodfetch-engine",
        "goodfetch-frontier",
        "goodfetch-sink-s3",
    ] {
        assert!(rerun.contains(krate), "{krate} not in {rerun:?}");
    }
    assert!(!rerun.contains("goodfetch-proving-ground"), "{rerun:?}");
    let why = &second.why["pre-merge"];
    assert!(why.contains("its build read TESTING.md"), "{why}");
    assert!(why.contains("no dep-info"), "{why}");
}

/// A test that reads a file no member owns at run time names it in a string
/// literal: its member reruns when the file changes.
#[test]
fn a_member_whose_files_name_a_changed_file_in_a_literal_reruns() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Reads the docs.\npub const INDEX: &str = \"docs/index.md\";\n",
    );
    commit_all(&workspace, "Read the docs' index");
    first_run(&workspace, &records);
    workspace.write("docs/index.md", b"# Changed\n");
    commit_all(&workspace, "Change the docs' index");

    let second = plan(&workspace, &records);

    let rerun = members(&second, "pre-merge");
    assert!(rerun.contains("goodfetch-conformance"), "{rerun:?}");
    let why = &second.why["pre-merge"];
    assert!(!rerun.contains("goodfetch-engine"), "{rerun:?} {why}");
    assert!(
        second.why["pre-merge"].contains("names docs/index.md"),
        "{}",
        second.why["pre-merge"]
    );
}

/// The fixture with an `xtask` crate of its own, as the repository has, and
/// its dep-info: a first run green on every step.
fn green_run_with_xtask(workspace: &Workspace, records: &Path) {
    add_xtask(workspace, records);
    let first = plan(workspace, records);
    record_plan(workspace, records, &first, &[]);
}

/// Adds an `xtask` crate to the fixture, as the repository has, with the
/// dep-info of its executable and its tests.
fn add_xtask(workspace: &Workspace, records: &Path) {
    workspace.edit(
        "Cargo.toml",
        "\"proving-ground\",",
        "\"proving-ground\",\n  \"xtask\",",
    );
    workspace.write(
        "xtask/Cargo.toml",
        b"[package]\nname = \"xtask\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    workspace.write("xtask/src/main.rs", b"fn main() {}\n");
    workspace.write("xtask/tests/it/main.rs", b"//! Its tests.\n");
    commit_all(workspace, "Add xtask");
    let deps = target(records).join("debug/deps");
    for (name, source) in [
        ("xtask", "xtask/src/main.rs"),
        ("it", "xtask/tests/it/main.rs"),
    ] {
        let file = deps.join(format!("{name}-0.d"));
        let source = workspace.path().join(source);
        std::fs::write(&file, format!("{}: {}\n", file.display(), source.display())).unwrap();
    }
}

/// The steps of `plan` that run whatever a change reaches (including
/// `docs-site-axe` in the full gate, which always bypasses cached
/// accessibility verdicts).
const EVERY_RUN: [&str; 14] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "lint",
    "feature-combinations",
    "semver-checks",
    "fuzz-check",
    "proofs",
    "journeys-tasks",
    "features-tests",
    "docs-site-axe",
];

/// The members Vitest, Playwright and pytest test in the fixture: every run
/// reruns them in the head's order.
const SHUFFLED: [&str; 4] = [
    "sdks/python/collie-client",
    "sdks/python/foxhound",
    "sdks/typescript/collie-client",
    "sdks/typescript/foxhound",
];

/// #2090's F4: a file of the gate's inputs reaches the steps that read it and
/// no other. An xtask test file reaches xtask's own tests and, since the
/// Linux-only tests are partly xtask's, `just linux`; a `ci/` file its
/// steps; one no gate step runs, or that only a step every run reruns reads,
/// reaches nothing more.
#[rstest::rstest]
#[case::xtask_test_file("xtask/tests/it/stress.rs", &["linux"], true)]
#[case::xtask_fixture("xtask/tests/it/fixtures/empty/README.md", &["linux"], true)]
#[case::xtask_modules("xtask/modules.toml", &["linux"], true)]
#[case::ci_egress_endpoints("ci/egress/endpoints.toml", &["linux"], true)]
#[case::ci_deslop_please_allow("ci/deslop-please.allow", &[], false)]
#[case::ci_no_gate_step_runs("ci/coverage.sh", &[], false)]
#[case::ci_read_by_a_step_every_run_reruns("ci/gitleaks.toml", &[], false)]
#[case::ci_known_failures("ci/known-failures.toml", &[], false)]
#[case::ci_proof("ci/proofs/msrv/Cargo.toml", &[], false)]
#[case::ci_perf("ci/perf.sh", &["counts", "perf"], false)]
#[case::ci_quality_register("ci/quality-register.toml", &["counts", "perf"], false)]
#[case::ci_linux("ci/linux.sh", &["linux"], false)]
#[case::ci_visual("ci/visual/run.sh", &["visual"], false)]
#[case::ci_container(
    "ci/container.sh",
    &["counts", "cross-compile", "linux", "perf", "visual", "windows"],
    false
)]
#[case::ci_msrv("ci/msrv.sh", &["msrv"], false)]
#[case::ci_miri("ci/miri.toml", &["miri"], false)]
#[case::ci_loom("ci/loom.toml", &["loom"], false)]
#[case::ci_windows("ci/windows.sh", &["windows"], false)]
#[case::ci_windows_image("ci/windows/Containerfile", &["cross-compile", "windows"], false)]
#[case::ci_windows_skips("ci/windows/skips.toml", &["cross-compile", "windows"], false)]
#[case::ci_windows_xwin_env("ci/windows/xwin-env.sh", &["cross-compile", "windows"], false)]
fn a_gate_input_the_map_names_reaches_only_the_steps_that_read_it(
    #[case] path: &str,
    #[case] steps: &[&str],
    #[case] reaches_xtask: bool,
) {
    let (workspace, _folder, records) = gated_repository(&[]);
    green_run_with_xtask(&workspace, &records);
    workspace.write(path, b"# Changed.\n");
    commit_all(&workspace, "Change one input");

    let second = plan(&workspace, &records);

    let ran: BTreeSet<&str> = second
        .steps
        .iter()
        .filter(|(_, (action, _))| action == "run")
        .map(|(step, _)| step.as_str())
        .collect();
    let expected: BTreeSet<&str> = EVERY_RUN.iter().chain(steps).copied().collect();
    assert_eq!(ran, expected, "{:?}", second.why);
    let mut rerun: BTreeSet<String> = SHUFFLED.iter().map(|member| (*member).to_owned()).collect();
    if reaches_xtask {
        rerun.insert("xtask".to_owned());
    }
    for step in ["pre-merge", "stress"] {
        assert_eq!(action(&second, step).0, "part", "{step}: {:?}", second.why);
        assert_eq!(members(&second, step), rerun, "{step}: {:?}", second.why);
    }
}

/// A `ci/` file a member's test names still reaches that member, by the
/// string-literal evidence: a test may run it.
#[test]
fn a_ci_file_a_test_names_reaches_that_tests_member() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "xtask/tests/it/coverage.rs",
        b"const SCRIPT: &str = \"../ci/coverage.sh\";\n",
    );
    workspace.write("ci/coverage.sh", b"#!/bin/sh\n");
    green_run_with_xtask(&workspace, &records);
    workspace.write("ci/coverage.sh", b"#!/bin/sh\nexit 0\n");
    commit_all(&workspace, "Change the coverage script");

    let second = plan(&workspace, &records);

    assert!(
        members(&second, "pre-merge").contains("xtask"),
        "{:?}",
        second.why
    );
    assert!(
        second.why["pre-merge"].contains("names ci/coverage.sh"),
        "{}",
        second.why["pre-merge"]
    );
    // Its evidence reaches xtask's tests alone, which no crate depends on.
    for step in [
        "perf",
        "counts",
        "msrv",
        "miri",
        "loom",
        "simulation",
        "windows",
        "tlc",
        "visual",
        "kennel",
    ] {
        assert_eq!(action(&second, step).0, "reuse", "{step}: {:?}", second.why);
    }
}

/// Any path of the gate's inputs the map does not name still reruns every
/// step, as does `xtask/src/`, which decides the plan. The reason names the
/// changed input first.
#[rstest::rstest]
#[case::justfile("justfile")]
#[case::a_script_every_step_needs("ci/pre-merge.sh")]
#[case::a_new_ci_file("ci/a-new-script.sh")]
#[case::a_new_ci_folder("ci/a-new-folder/settings.toml")]
#[case::xtask_source("xtask/src/gate/plan.rs")]
#[case::xtask_manifest("xtask/Cargo.toml")]
fn a_gate_input_the_map_does_not_name_reruns_every_step(#[case] path: &str) {
    let (workspace, _folder, records) = gated_repository(&[]);
    green_run_with_xtask(&workspace, &records);
    let mut contents = workspace.read(path).unwrap_or_default();
    contents.extend_from_slice(b"\n# Changed.\n");
    workspace.write(path, &contents);
    commit_all(&workspace, "Change one input");

    let second = plan(&workspace, &records);

    assert!(
        second.steps.values().all(|(action, _)| action == "run"),
        "{:?}",
        second.steps
    );
    assert!(
        second.why["perf"].starts_with(&format!("{path} changed since ")),
        "{}",
        second.why["perf"]
    );
}

/// Resolves the active keyed `<head>--<tag>.<ext>` (or legacy `<head>.<ext>`)
/// ledger file for `head` in `records`.
fn ledger_file(records: &Path, head: &str, ext: &str) -> PathBuf {
    let active = records.join(format!("{head}.active"));
    if let Ok(tag) = std::fs::read_to_string(&active) {
        let tag = tag.trim();
        if !tag.is_empty() {
            return records.join(format!("{head}--{tag}.{ext}"));
        }
    }
    let legacy = records.join(format!("{head}.{ext}"));
    if legacy.exists() {
        return legacy;
    }
    if let Ok(entries) = std::fs::read_dir(records) {
        let prefix = format!("{head}--");
        let suffix = format!(".{ext}");
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.starts_with(&prefix)
                && name.ends_with(&suffix)
            {
                return path;
            }
        }
    }
    legacy
}

#[test]
fn a_tree_with_uncommitted_changes_reuses_and_records_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = first_run(&workspace, &records);
    let record_file = ledger_file(&records, &first, "tsv");
    let recorded = std::fs::read_to_string(&record_file).unwrap();
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Changed.\n");

    let dirty = plan(&workspace, &records);
    let late = record_outcome(&workspace, &records, &first, "perf");

    assert_eq!(dirty.previous, "none");
    assert_eq!(dirty.head, "none");
    assert!(!dirty.steps.is_empty());
    assert!(
        dirty.steps.values().all(|(action, _)| action == "run"),
        "{:?}",
        dirty.steps
    );
    assert_eq!(late.code, 0, "{}", late.stderr);
    assert_eq!(std::fs::read_to_string(&record_file).unwrap(), recorded);
}

/// A result is recorded only for the head the plan was made for, on a clean
/// tree: a checkout or an edit during the run refuses it and drops the plan
/// (the review's F6).
#[test]
fn a_result_for_another_head_or_a_changed_tree_is_refused() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = plan(&workspace, &records).head;
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Changed.\n");
    commit_all(&workspace, "Move HEAD during the run");

    let moved = record_outcome(&workspace, &records, &first, "perf");

    assert_ne!(moved.code, 0, "{}", moved.stdout);
    assert!(!ledger_file(&records, &first, "plan").exists());
    let second = plan(&workspace, &records).head;
    workspace.write(
        "crates/goodfetch-engine/src/lib.rs",
        b"//! Edited mid-run.\n",
    );

    let edited = record_outcome(&workspace, &records, &second, "perf");

    assert_ne!(edited.code, 0, "{}", edited.stdout);
    assert!(!ledger_file(&records, &second, "plan").exists());
    for head in [&first, &second] {
        let recorded = std::fs::read_to_string(ledger_file(&records, head, "tsv")).unwrap();
        assert!(!recorded.contains("\nperf\t"), "{recorded}");
    }
}

/// The checks a run on the tree of their green result reuses.
const TREE_ONLY: [&str; 5] = [
    "lint",
    "feature-combinations",
    "semver-checks",
    "fuzz-check",
    "proofs",
];

/// The fixture as a repository whose head holds what lint reads again: a
/// Quality register with one Exception, which expires on `expires`, and a
/// quarantine list with no test.
fn gated_with_a_register(expires: &str) -> (Workspace, tempfile::TempDir, PathBuf) {
    let (workspace, folder, records) = gated_repository(&[]);
    workspace.write(
        "ci/quality-register.toml",
        crate::common::helpers::CLEAN_MANIFEST
            .replace("2027-01-30", expires)
            .as_bytes(),
    );
    workspace.write("quarantine.toml", b"# No test is quarantined.\n");
    commit_all(
        &workspace,
        "Add the Quality register and the quarantine list",
    );
    (workspace, folder, records)
}

/// [`gated_with_a_register`], where a first run at [`NOW`] (2027-01-15,
/// 08:00 UTC) recorded each of [`TREE_ONLY`] green.
fn gated_with_a_green_lint(expires: &str) -> (Workspace, tempfile::TempDir, PathBuf, Plan) {
    let (workspace, folder, records) = gated_with_a_register(expires);
    let first = plan(&workspace, &records);
    for step in TREE_ONLY {
        record(&workspace, &records, &first.head, step, "pass");
    }
    close_run(&workspace, &records, &first.head);
    (workspace, folder, records, first)
}

/// A run on the tree of a green run reuses the checks whose result follows
/// from the tree and the host (#2090's F7).
#[test]
fn a_run_on_the_same_tree_reuses_the_checks_that_follow_from_the_tree_and_the_host() {
    let (workspace, _folder, records, first) = gated_with_a_green_lint("2027-01-30");

    let again = plan(&workspace, &records);

    assert_eq!(again.previous, first.head);
    for step in TREE_ONLY {
        assert_eq!(action(&again, step).0, "reuse", "{step}");
    }
}

/// The duplicate-run check (`xtask gate duplicates`) passes on the records of
/// a run on the tree of a green run that reused its results, and fails,
/// naming both layers, once a full run on that tree reruns one of them.
#[test]
fn the_duplicate_run_check_passes_on_reuse_and_fails_on_a_unit_run_twice_on_one_tree() {
    let (workspace, _folder, records, first) = gated_with_a_green_lint("2027-01-30");
    let duplicates = || {
        workspace.xtask(&[
            "gate",
            "duplicates",
            "--records",
            &records.to_string_lossy(),
        ])
    };
    workspace.git(&["commit", "--quiet", "--allow-empty", "--message", "Again"]);
    let again = plan(&workspace, &records);
    assert_eq!(action(&again, "lint").0, "reuse");

    let reuse_only = duplicates();

    assert_eq!(
        reuse_only.code, 0,
        "{}{}",
        reuse_only.stdout, reuse_only.stderr
    );

    workspace.git(&["commit", "--quiet", "--allow-empty", "--message", "In full"]);
    let full = plan_with(&workspace, &records, "CI=", &["--full"]);
    let outcome = workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "preflight",
        "--records",
        &records.to_string_lossy(),
        "--head",
        &full.head,
        // A minute after the first run's results, so the check reads which
        // ran first.
        "--now",
        "1800000060",
        "--step",
        "lint",
        "--status",
        "pass",
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);

    let twice = duplicates();

    assert_eq!(twice.code, 1, "{}{}", twice.stdout, twice.stderr);
    assert_eq!(
        twice.findings(),
        [crate::common::workspace::finding("duplicate-run", "lint")]
    );
    assert!(
        twice.stdout.contains(&format!(
            "by preflight on {}, after merge on {}",
            &full.head[..10],
            &first.head[..10]
        )),
        "{}",
        twice.stdout
    );
}

/// Runs `xtask gate quick <command>` on the records in `records`, as the
/// `_quick-held` and `_quick-record` recipes do, for `head`'s run of the form
/// `form` against `base`, at `now`, in the run's environment `environment`,
/// with these arguments added.
#[expect(
    clippy::too_many_arguments,
    reason = "each is part of the key the recipes give"
)]
fn quick_run(
    workspace: &Workspace,
    records: &Path,
    command: &str,
    head: &str,
    base: &str,
    form: &str,
    now: &str,
    environment: &str,
    extra: &[&str],
) -> Outcome {
    let records = records.to_string_lossy();
    let mut args = vec![
        "gate",
        "quick",
        command,
        "--records",
        &records,
        "--head",
        head,
        "--base",
        base,
        "--form",
        form,
        "--now",
        now,
        "--environment",
        environment,
    ];
    args.extend(extra);
    workspace.xtask(&args)
}

/// Whether `just quick` in the form `form` is held on `head` against `base`
/// at `now` in `environment`: its outcome, which exits 0 when it is held and
/// 1 when it is due.
fn held(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    base: &str,
    form: &str,
    now: &str,
    environment: &str,
) -> Outcome {
    let outcome = quick_run(
        workspace,
        records,
        "held",
        head,
        base,
        form,
        now,
        environment,
        &[],
    );
    assert!(
        matches!(outcome.code, 0 | 1),
        "{}{}",
        outcome.stdout,
        outcome.stderr
    );
    outcome
}

/// Records `head`'s run of `just quick` in the changed form against `base`,
/// by the layer `by`, at `now`, as `status`.
fn quick_recorded(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    base: &str,
    by: &str,
    now: &str,
    status: &str,
) -> Outcome {
    let outcome = quick_run(
        workspace,
        records,
        "record",
        head,
        base,
        "changed",
        now,
        "CI=",
        &["--by", by, "--status", status],
    );
    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    outcome
}

/// A ticket's commit on the fixture with the register: returns its base, the
/// commit it went off, and its head.
fn a_ticket_on_a_register(workspace: &Workspace) -> (String, String) {
    let base = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! The ticket.\n");
    commit_all(workspace, "The ticket");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    (base, head)
}

/// `just quick` is held, and runs no lint or suite again, only by the latest
/// run with its whole key: the tree, the form, the merge base with its base,
/// the host fingerprint with the run's variables but those only a launcher
/// reads, a day at most, and lint's other reads unchanged. A red run after a
/// green one is the latest (ADR 0135's amendment of 2026-11-22).
#[test]
fn just_quick_is_held_by_a_green_run_with_its_whole_key_alone() {
    let (workspace, _folder, records) = gated_with_a_register("2027-01-30");
    let (base, head) = a_ticket_on_a_register(&workspace);
    let is_held = |base: &str, form: &str, now: &str, environment: &str| {
        held(&workspace, &records, &head, base, form, now, environment)
    };

    let before = is_held(&base, "changed", NOW, "CI=");
    assert_eq!(before.code, 1);
    assert!(
        before.stdout.contains("`just quick` is due: no run"),
        "{}",
        before.stdout
    );

    let recorded = quick_recorded(&workspace, &records, &head, &base, "quick", NOW, "pass");
    assert!(
        recorded.stdout.contains("recorded its green run"),
        "{}",
        recorded.stdout
    );

    let after = is_held(&base, "changed", NOW, "CI=");
    assert_eq!(after.code, 0, "{}", after.stdout);
    assert!(
        after
            .stdout
            .contains(&format!("green by quick on {}", &head[..10])),
        "{}",
        after.stdout
    );
    let launched = "CI=\nGOODFETCH_GATE_LAYER=pre-push\nGOODFETCH_QUICK_BASE=origin/spec\nGOODFETCH_STEPS_DIR=/steps";
    assert_eq!(is_held(&base, "changed", NOW, launched).code, 0);
    for (why, base, form, now, environment) in [
        ("another base", "HEAD", "changed", NOW, "CI="),
        ("the other form", base.as_str(), "all", NOW, "CI="),
        (
            "another environment",
            base.as_str(),
            "changed",
            NOW,
            "CI=true",
        ),
        ("a day later", base.as_str(), "changed", "1800086401", "CI="),
    ] {
        assert_eq!(is_held(base, form, now, environment).code, 1, "{why}");
    }
    let online = quick_run(
        &workspace,
        &records,
        "held",
        &head,
        &base,
        "changed",
        NOW,
        "CI=",
        &["--zizmor-online"],
    );
    assert_eq!(online.code, 1, "{}", online.stdout);

    quick_recorded(
        &workspace,
        &records,
        &head,
        &base,
        "pre-push",
        "1800000060",
        "fail",
    );
    let red = is_held(&base, "changed", "1800000060", "CI=");
    assert_eq!(red.code, 1);
    assert!(
        red.stdout
            .contains(&format!("by pre-push on {}, was red", &head[..10])),
        "{}",
        red.stdout
    );
}

/// A run is recorded only for the head it checked, on a clean tree, and not
/// when lint's zizmor read GitHub with the run's token.
#[test]
fn a_run_on_another_head_on_uncommitted_changes_or_reading_github_records_nothing() {
    let (workspace, _folder, records) = gated_with_a_register("2027-01-30");
    let (base, head) = a_ticket_on_a_register(&workspace);
    let record = |head: &str, extra: &[&str]| {
        let mut args = vec!["--by", "quick", "--status", "pass"];
        args.extend(extra);
        quick_run(
            &workspace, &records, "record", head, &base, "changed", NOW, "CI=", &args,
        )
    };

    let another_head = record(&base, &[]);
    let online = record(&head, &["--zizmor-online"]);
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Edited.\n");
    let uncommitted = record(&head, &[]);

    for outcome in [another_head, online, uncommitted] {
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        assert!(
            outcome.stdout.contains("`just quick` records no run"),
            "{}",
            outcome.stdout
        );
    }
    assert!(!records.join("quick-runs").exists());
}

/// The no-double-run walk of the local layers (spec 3373's Testing
/// Decisions): the implementer's `just quick` on the ticket, the pre-push
/// hook on the same head, a merge of `main`'s new tip, the implementer's and
/// the hook's again, `just preflight` and the full gate on the merge. No
/// unit runs twice on one tree, and the duplicate-run check passes; a hook
/// that ran `just quick` again where it was held fails it, naming both
/// layers.
#[test]
fn no_unit_runs_twice_on_one_tree_across_the_local_layers() {
    let (workspace, _folder, records) = gated_with_a_register("2027-01-30");
    let (base, ticket) = a_ticket_on_a_register(&workspace);
    let duplicates = || {
        workspace.xtask(&[
            "gate",
            "duplicates",
            "--records",
            &records.to_string_lossy(),
        ])
    };

    let held_at =
        |head: &str, now: &str| held(&workspace, &records, head, &base, "changed", now, "CI=").code;
    let quick_at = |head: &str, by: &str, now: &str| {
        quick_recorded(&workspace, &records, head, &base, by, now, "pass");
    };

    assert_eq!(held_at(&ticket, NOW), 1);
    quick_at(&ticket, "quick", NOW);
    assert_eq!(held_at(&ticket, NOW), 0, "the pre-push hook");

    workspace.git(&["switch", "--quiet", "--create", "main-tip", &base]);
    workspace.write("docs/main.md", b"# Main moved\n");
    commit_all(&workspace, "Main moves");
    workspace.git(&["switch", "--quiet", "-"]);
    workspace.git(&["merge", "--quiet", "--no-edit", "main-tip"]);
    let merged = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(held_at(&merged, NOW), 1, "a new tree");
    quick_at(&merged, "quick", "1800000060");
    assert_eq!(held_at(&merged, "1800000060"), 0, "the pre-push hook");

    let preflight = plan_at(&workspace, &records, "1800000120");
    for step in ["counts", "stress"] {
        let outcome = workspace.xtask(&[
            "gate",
            "record",
            "--by",
            "preflight",
            "--records",
            &records.to_string_lossy(),
            "--head",
            &preflight.head,
            "--now",
            "1800000120",
            "--step",
            step,
            "--status",
            "pass",
        ]);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    }
    close_run(&workspace, &records, &preflight.head);
    let full = plan_at(&workspace, &records, "1800000180");
    assert_eq!(full.previous, merged);
    assert_eq!(action(&full, "counts").0, "reuse");
    assert!(full.covered.contains("quick"), "{:?}", full.covered);
    for (step, (action, _)) in &full.steps {
        if action != "reuse" {
            record(&workspace, &records, &full.head, step, "pass");
        }
    }

    let once = duplicates();

    assert_eq!(once.code, 0, "{}{}", once.stdout, once.stderr);

    quick_at(&merged, "pre-push", "1800000240");

    let twice = duplicates();

    assert_eq!(twice.code, 1, "{}{}", twice.stdout, twice.stderr);
    let fork = workspace.git(&["merge-base", &merged, &base]);
    assert_eq!(
        twice.findings(),
        [crate::common::workspace::finding(
            "duplicate-run",
            &format!("just-quick:{}", fork.trim())
        )]
    );
    assert!(
        twice.stdout.contains(&format!(
            "by pre-push on {}, after quick on {}",
            &merged[..10],
            &merged[..10]
        )),
        "{}",
        twice.stdout
    );
}

/// The repository whose own pull requests' hosted runs count.
const REPOSITORY: &str = "goodfetch/goodfetch";

/// The steps of the quick form the hosted tier owns (spec 3373).
const HOSTED_OWNED: [&str; 4] = ["lint", "quick", "journeys-tasks", "codegen-tests"];

/// The quick form's steps (`xtask gate steps --form quick`): the plan lists
/// every step, and `ci/pre-merge.sh quick` runs these.
const QUICK_FORM: [&str; 11] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "quick",
    "journeys-tasks",
    "codegen-tests",
];

/// Each unit a layer ran, `<step>` or `<step>:<member>`, with the tree it
/// ran on: the layers that ran it.
type Ran = BTreeMap<(String, String), Vec<String>>;

/// The units of `step` that `plan` runs, in full or in part: the Quick and
/// Pre-merge suites' one a member, every member of the head's when it runs
/// in full.
fn units(plan: &Plan, step: &str) -> BTreeSet<String> {
    let (action, members) = action(plan, step);
    match action {
        "run" | "part" if step != "quick" && step != "pre-merge" => {
            BTreeSet::from([step.to_owned()])
        }
        "run" if members == "-" => plan
            .head_members
            .iter()
            .map(|member| format!("{step}:{member}"))
            .collect(),
        "run" | "part" => members
            .split(' ')
            .map(|member| format!("{step}:{member}"))
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// Adds to `ran` the units of `steps` that `plan` runs on the tree of its
/// head, as run by `layer`.
fn add_ran(workspace: &Workspace, ran: &mut Ran, plan: &Plan, steps: &[&str], layer: &str) {
    let tree = workspace.git(&["rev-parse", &format!("{}^{{tree}}", plan.head)]);
    for step in steps {
        for unit in units(plan, step) {
            ran.entry((unit, tree.trim().to_owned()))
                .or_default()
                .push(layer.to_owned());
        }
    }
}

/// The fixture with the CI image pinned and a batch's commit on it: returns
/// the commit the batch went off.
fn a_batch_pinning_the_ci_image(workspace: &Workspace) -> String {
    workspace.write("ci/image/Containerfile", b"FROM scratch\n");
    commit_all(workspace, "Pin the CI image");
    a_ticket_on_a_register(workspace).0
}

/// The hosted tier's run `run` on the head checked out, in the gate's form
/// `form`, as the pull-request workflow runs it: its planning job plans by
/// the layer `hosted` from the records in `downloaded` of the head's
/// ancestors' runs, and a job a step the plan schedules runs it green and
/// uploads its record, which lands in `downloaded/<run>/gate-record-<step>/`
/// as `ci/hosted-records.sh` downloads it. Only the jobs of `finished` end;
/// the others are cancelled with the run and upload nothing. Returns the
/// planning job's plan.
fn hosted_run(
    workspace: &Workspace,
    folder: &Path,
    downloaded: &Path,
    (run, form): (&str, &str),
    finished: &[&str],
    ran: &mut Ran,
) -> Plan {
    let downloaded_arg = downloaded.to_string_lossy();
    let hosted = [
        "--form",
        form,
        "--layer",
        "hosted",
        "--head-repository",
        REPOSITORY,
        "--runner-image",
        "ubuntu24/20261116.1",
        "--hosted-records",
        &downloaded_arg,
    ];
    let job = |name: &str| {
        plan_with(
            workspace,
            &folder.join(format!("hosted-{run}-{name}")),
            "CI=true",
            &hosted,
        )
    };
    let planning = job("plan");
    for &step in finished {
        if units(&planning, step).is_empty() {
            continue;
        }
        let records = folder.join(format!("hosted-{run}-{step}"));
        let plan = job(step);
        add_ran(workspace, ran, &plan, &[step], "hosted");
        let outcome = workspace.xtask(&[
            "gate",
            "record",
            "--by",
            "hosted",
            "--records",
            &records.to_string_lossy(),
            "--head",
            &plan.head,
            "--now",
            NOW,
            "--step",
            step,
            "--status",
            "pass",
        ]);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        let artifact = downloaded.join(run).join(format!("gate-record-{step}"));
        std::fs::create_dir_all(&artifact).unwrap();
        let src = ledger_file(&records, &plan.head, "tsv");
        let file = format!("{}.tsv", plan.head);
        std::fs::copy(&src, artifact.join(&file)).unwrap();
    }
    planning
}

/// `just merge`'s gate in the quick form on the head checked out, reading
/// the hosted runs' records in `downloaded`: it runs each step it plans to
/// green, and returns its plan.
fn merge_gate(workspace: &Workspace, records: &Path, downloaded: &Path, ran: &mut Ran) -> Plan {
    let plan = plan_with(
        workspace,
        records,
        "CI=",
        &[
            "--form",
            "quick",
            "--head-repository",
            REPOSITORY,
            "--hosted-records",
            &downloaded.to_string_lossy(),
        ],
    );
    add_ran(workspace, ran, &plan, &QUICK_FORM, "merge");
    for step in QUICK_FORM {
        if !units(&plan, step).is_empty() {
            record(workspace, records, &plan.head, step, "pass");
        }
    }
    plan
}

/// Every unit in `ran` ran once, on one layer, for its tree.
fn ran_once(ran: &Ran) {
    let twice: Vec<_> = ran.iter().filter(|(_, layers)| layers.len() > 1).collect();
    assert!(twice.is_empty(), "units run twice on one tree: {twice:?}");
}

/// The no-double-run walk of the hosted tier (spec 3373's Testing
/// Decisions; the local layers' walk is the test above): the hosted run on
/// a batch's head, `just merge`'s merge of `main`'s new tip, the hosted run
/// on that merge, which plans from the head's records and runs only what
/// the merge reaches, and the gate on the merge, which reads both runs and
/// runs none of the hosted-owned units. No unit runs twice on one tree, nor
/// on two layers, and each step the quick form needs is run or reused.
#[test]
fn no_unit_runs_twice_on_one_tree_across_the_hosted_and_local_layers() {
    let (workspace, folder, records) = gated_with_a_register("2027-01-30");
    let downloaded = folder.path().join("downloaded");
    let base = a_batch_pinning_the_ci_image(&workspace);
    let mut ran = Ran::new();

    let first = hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("1", "quick"),
        &HOSTED_OWNED,
        &mut ran,
    );
    for step in HOSTED_OWNED {
        assert_eq!(action(&first, step).0, "run", "{step}");
    }
    workspace.git(&["switch", "--quiet", "--create", "main-tip", &base]);
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Main moved.\n",
    );
    commit_all(&workspace, "Main moves");
    workspace.git(&["update-ref", "refs/remotes/origin/main", "main-tip"]);
    workspace.git(&["switch", "--quiet", "-"]);
    workspace.git(&["merge", "--quiet", "--no-edit", "main-tip"]);
    let second = hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("2", "quick"),
        &HOSTED_OWNED,
        &mut ran,
    );
    let gate = merge_gate(&workspace, &records, &downloaded, &mut ran);

    ran_once(&ran);
    let (first_quick, second_quick) = (units(&first, "quick"), units(&second, "quick"));
    assert!(
        !second_quick.is_empty()
            && second_quick.is_subset(&first_quick)
            && second_quick != first_quick,
        "the merge's hosted run reruns only what main's tip reaches: {second_quick:?} of {first_quick:?}"
    );
    assert_eq!(gate.head, second.head);
    for step in HOSTED_OWNED {
        assert_eq!(action(&gate, step).0, "reuse", "{step}");
        assert!(
            gate.why[step].contains("by hosted"),
            "{step}: {}",
            gate.why[step]
        );
    }
    for step in QUICK_FORM {
        assert!(
            matches!(action(&gate, step).0, "run" | "part" | "reuse"),
            "{step}: {:?}",
            action(&gate, step)
        );
    }
}

/// The walk's fallback: a hosted run cancelled at its cap leaves the units
/// of its jobs that had not ended to the gate, whose local run is their
/// only run, and the gate reuses what the ended jobs ran.
#[test]
fn a_hosted_run_cancelled_at_its_cap_leaves_the_gate_the_only_run_of_its_unfinished_units() {
    let (workspace, folder, records) = gated_with_a_register("2027-01-30");
    let downloaded = folder.path().join("downloaded");
    a_batch_pinning_the_ci_image(&workspace);
    let mut ran = Ran::new();

    hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("1", "quick"),
        &["lint"],
        &mut ran,
    );
    let gate = merge_gate(&workspace, &records, &downloaded, &mut ran);

    ran_once(&ran);
    assert_eq!(action(&gate, "lint").0, "reuse");
    for step in ["quick", "journeys-tasks", "codegen-tests"] {
        assert_eq!(action(&gate, step).0, "run", "{step}");
        for unit in units(&gate, step) {
            let tree = workspace.git(&["rev-parse", "HEAD^{tree}"]);
            assert_eq!(ran[&(unit, tree.trim().to_owned())], ["merge"]);
        }
    }
}

/// The full form's steps the hosted tier owns (spec 3373's Step ownership):
/// a hosted run in the full form holds those its change
/// reaches.
const HOSTED_OWNED_FULL: [&str; 8] = [
    "visual",
    "lint",
    "proofs",
    "pre-merge",
    "journeys-tasks",
    "features-tests",
    "kennel",
    "msrv",
];

/// The full form's steps the gate runs itself: those that judge the whole
/// change, perf, the Linux-only tests, which the Pre-merge suite runs on a
/// Linux runner and `ci/linux.sh` skips on the Linux gate host, and the
/// steps no 4-vCPU hosted job finishes within ADR 0061's 30-minute cap
/// (#3382), and the Simulation, built under a cfg of its own (issue 359).
const RUN_BY_THE_FULL_GATE: [&str; 20] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "perf",
    "linux",
    "tlc",
    "miri",
    "loom",
    "simulation",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "windows",
    "feature-combinations",
    "semver-checks",
    "fuzz-check",
];

/// `just preflight` on the head: its plan, whose units of the stress run and
/// the counts it adds to `ran` and records green by the layer `preflight`.
fn preflight_run(workspace: &Workspace, records: &Path, ran: &mut Ran) -> Plan {
    let preflight = plan_with(
        workspace,
        records,
        "CI=",
        &["--form", "preflight", "--layer", "preflight"],
    );
    add_ran(
        workspace,
        ran,
        &preflight,
        &["counts", "stress"],
        "preflight",
    );
    for step in ["counts", "stress"] {
        let outcome = workspace.xtask(&[
            "gate",
            "record",
            "--by",
            "preflight",
            "--records",
            &records.to_string_lossy(),
            "--head",
            &preflight.head,
            "--now",
            NOW,
            "--step",
            step,
            "--status",
            "pass",
        ]);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    }
    close_run(workspace, records, &preflight.head);
    preflight
}

/// The no-double-run walk of a full gate's pull request (#3382):
/// `just preflight` records the stress run and the counts on the head, the
/// hosted run in the full form runs each hosted-owned step its change
/// reaches, and `just merge`'s full gate reads both. It reuses every unit
/// they ran, runs perf and the steps it owns, and no unit runs twice on
/// one tree. Then the Release suite's dispatch on the merge on `main`, whose
/// tree is the head's (#3384): its Linux x64 cell runs again only the
/// Pre-merge units whose tests the Release suite selects otherwise, and
/// its log names the hosted run's head each reused unit was green on.
#[test]
fn no_unit_runs_twice_on_one_tree_across_preflight_the_hosted_run_the_full_gate_and_the_release_suite()
 {
    let (workspace, folder, records) = gated_with_a_register("2027-01-30");
    let downloaded = folder.path().join("downloaded");
    a_crate_test_reading_the_suite(&workspace);
    a_batch_pinning_the_ci_image(&workspace);
    let mut ran = Ran::new();

    let preflight = preflight_run(&workspace, &records, &mut ran);
    let hosted = hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("1", "all"),
        &HOSTED_OWNED_FULL,
        &mut ran,
    );
    let full = plan_with(
        &workspace,
        &records,
        "CI=",
        &[
            "--head-repository",
            REPOSITORY,
            "--hosted-records",
            &downloaded.to_string_lossy(),
        ],
    );
    let steps: Vec<&str> = full.steps.keys().map(String::as_str).collect();
    add_ran(&workspace, &mut ran, &full, &steps, "merge");
    for &step in &steps {
        if !units(&full, step).is_empty() {
            record(&workspace, &records, &full.head, step, "pass");
        }
    }

    let duplicates = workspace.xtask(&[
        "gate",
        "duplicates",
        "--records",
        &records.to_string_lossy(),
        "--hosted-records",
        &downloaded.to_string_lossy(),
    ]);

    assert_eq!(
        duplicates.code, 0,
        "{}{}",
        duplicates.stdout, duplicates.stderr
    );
    ran_once(&ran);
    for step in RUN_BY_THE_FULL_GATE.into_iter().chain(["counts", "stress"]) {
        assert!(units(&hosted, step).is_empty(), "{step} runs hosted");
    }
    for step in HOSTED_OWNED_FULL {
        if step == "pre-merge" {
            assert!(!units(&hosted, step).is_empty(), "{step}");
        }
        if units(&hosted, step).is_empty() {
            assert!(
                units(&full, step).is_empty(),
                "{step}: {:?}",
                action(&full, step)
            );
            continue;
        }
        assert_eq!(action(&full, step).0, "reuse", "{step}: {}", full.why[step]);
        assert!(
            full.why[step].contains("by hosted"),
            "{step}: {}",
            full.why[step]
        );
    }
    for step in ["counts", "stress"] {
        if !units(&preflight, step).is_empty() {
            assert_eq!(action(&full, step).0, "reuse", "{step}: {}", full.why[step]);
            assert!(
                full.why[step].contains("by preflight"),
                "{step}: {}",
                full.why[step]
            );
        }
    }
    let run_here: BTreeSet<&str> = steps
        .iter()
        .copied()
        .filter(|step| !units(&full, step).is_empty())
        .collect();
    assert!(
        run_here.is_subset(&BTreeSet::from(RUN_BY_THE_FULL_GATE)),
        "{run_here:?}"
    );
    assert!(
        run_here.contains("perf") && run_here.contains("linux"),
        "{run_here:?}"
    );

    workspace.git(&["switch", "--quiet", "main"]);
    workspace.git(&["merge", "--quiet", "--no-ff", "--no-edit", "change"]);
    release_runs_again_only_what_its_suite_selects_otherwise(
        &workspace,
        folder.path(),
        &downloaded,
        &hosted.head,
        &mut ran,
    );
}

/// The Release suite's dispatch on the merged commit, after the walk above
/// (#3384): its Linux x64 cell runs again only the units `RELEASE_RERUNS`
/// names, each of which only the hosted run ran before it, and leaves every
/// other step to its own steps.
fn release_runs_again_only_what_its_suite_selects_otherwise(
    workspace: &Workspace,
    folder: &Path,
    downloaded: &Path,
    hosted_head: &str,
    ran: &mut Ran,
) {
    let (release, log) = release_cell(workspace, folder, downloaded);
    add_ran(workspace, ran, &release, &["pre-merge"], "release");

    let rerun: BTreeSet<String> = RELEASE_RERUNS.map(str::to_owned).into();
    assert_eq!(
        action(&release, "pre-merge").0,
        "part",
        "{}",
        release.why["pre-merge"]
    );
    assert_eq!(members(&release, "pre-merge"), rerun);
    for why in [
        "the Release suite runs its tests on each Node line and each CPython",
        "its tests read the running suite",
    ] {
        assert!(
            release.why["pre-merge"].contains(why),
            "{}",
            release.why["pre-merge"]
        );
    }
    let twice: BTreeMap<_, _> = ran.iter().filter(|(_, layers)| layers.len() > 1).collect();
    assert_eq!(
        twice
            .keys()
            .map(|(unit, _)| unit.clone())
            .collect::<BTreeSet<_>>(),
        rerun
            .iter()
            .map(|member| format!("pre-merge:{member}"))
            .collect(),
        "{twice:?}"
    );
    assert!(
        twice
            .values()
            .all(|layers| **layers == ["hosted", "release"]),
        "{twice:?}"
    );
    assert!(
        log.contains(&format!("green on {} by hosted", &hosted_head[..10])),
        "{log}"
    );
    for (step, (action, _)) in &release.steps {
        if step != "pre-merge" {
            assert_eq!(action, "left", "{step}: {}", release.why[step]);
        }
    }
}

/// The members of the fixture whose Pre-merge unit the Release suite runs
/// again on a tree a hosted run passed (#3384): the packages Vitest,
/// Playwright and pytest test, which it runs on each Node line and each
/// CPython, and the crate a test of whose reads the running suite.
const RELEASE_RERUNS: [&str; 5] = [
    "goodfetch-frontier",
    "sdks/python/collie-client",
    "sdks/python/foxhound",
    "sdks/typescript/collie-client",
    "sdks/typescript/foxhound",
];

/// A test of goodfetch-frontier's that reads the running suite, as its
/// at-scale tests do, which count a million entries in the Release suite.
fn a_crate_test_reading_the_suite(workspace: &Workspace) {
    workspace.write(
        "crates/foxhound/goodfetch-frontier/tests/it/at_scale.rs",
        b"//! At scale.\n\nfn entries(env: &Env) -> u64 {\n    match env.suite() {\n        Suite::Release => 1_000_000,\n        _ => 1_000,\n    }\n}\n",
    );
}

/// The Release suite's Linux x64 cell on the head checked out, as
/// `ci/release/reuse.sh` plans it (#3384): by the layer `release`, from no
/// record of its own and the hosted runs' records in `downloaded`. Returns
/// its plan and its log.
fn release_cell(workspace: &Workspace, folder: &Path, downloaded: &Path) -> (Plan, String) {
    let outcome = planned(
        workspace,
        &folder.join("release"),
        "CI=true",
        &[
            "--dry-run",
            "--layer",
            "release",
            "--head-repository",
            REPOSITORY,
            "--hosted-records",
            &downloaded.to_string_lossy(),
        ],
    );
    (parse(&outcome), outcome.stderr)
}

/// The Release suite reuses a hosted unit of the tree it tests alone
/// (#3384): on a merge whose tree the batch's hosted run never tested, as
/// when `main` moved, its cell runs every Pre-merge unit.
#[test]
fn the_release_suite_reuses_no_hosted_unit_of_another_tree() {
    let (workspace, folder, _records) = gated_with_a_register("2027-01-30");
    let downloaded = folder.path().join("downloaded");
    a_batch_pinning_the_ci_image(&workspace);
    let hosted = hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("1", "all"),
        &["pre-merge"],
        &mut Ran::new(),
    );
    assert_eq!(action(&hosted, "pre-merge").0, "run");
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Main moved.\n",
    );
    commit_all(&workspace, "Main moves");
    workspace.git(&["merge", "--quiet", "--no-edit", "change"]);

    let (release, _) = release_cell(&workspace, folder.path(), &downloaded);

    assert_eq!(
        action(&release, "pre-merge").0,
        "run",
        "{}",
        release.why["pre-merge"]
    );
    assert!(
        release.why["pre-merge"].contains("reuses a hosted unit of its own tree alone"),
        "{}",
        release.why["pre-merge"]
    );
}

/// The Release cell's step before the deny (`ci/release/reuse.sh`, #3384):
/// it downloads the records of the pull-request workflow's runs on the
/// commit and on its parents of the same tree, from this repository's pull
/// requests alone, names each run it reads with its page, and gives the
/// step's output the crates whose Pre-merge unit it reuses, which the
/// cell's Rust step then skips.
#[cfg(unix)]
#[test]
fn the_release_cells_reuse_step_names_each_hosted_run_it_reads_and_outputs_the_crates_it_reuses() {
    let (workspace, folder, _records) = gated_with_a_register("2027-01-30");
    let downloaded = folder.path().join("downloaded");
    a_batch_pinning_the_ci_image(&workspace);
    let hosted = hosted_run(
        &workspace,
        folder.path(),
        &downloaded,
        ("41", "all"),
        &["pre-merge"],
        &mut Ran::new(),
    );
    // A fork's run on the same commit, whose records name the fork: never
    // downloaded.
    std::fs::create_dir_all(downloaded.join("42")).unwrap();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.git(&["merge", "--quiet", "--no-ff", "--no-edit", "change"]);
    let run = |id: u64, repository: &str| {
        serde_json::json!({
            "id": id,
            "status": "completed",
            "conclusion": "success",
            "head_sha": hosted.head,
            "path": ".github/workflows/pull-request.yml",
            "event": "pull_request",
            "head_repository": { "full_name": repository },
            "run_started_at": "2027-01-01T00:00:00Z",
            "html_url": format!("https://github.com/{REPOSITORY}/actions/runs/{id}"),
        })
    };
    let runs = folder.path().join("runs.json");
    std::fs::write(
        &runs,
        serde_json::json!({ "workflow_runs": [run(41, REPOSITORY), run(42, "a-fork/goodfetch")] })
            .to_string(),
    )
    .unwrap();
    let stand_in = folder.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let calls = folder.path().join("calls");
    write_executable(
        &stand_in.join("gh"),
        &format!(
            "#!/bin/sh\necho \"gh $*\" >>\"{calls}\"\n\
             if [ \"$1\" = api ]; then exec jq -r \"$4\" \"{runs}\"; fi\n\
             if [ \"$1 $2\" = \"run download\" ]; then\n\
               artifacts=\"{downloaded}/$3\"\n\
               while [ $# -gt 0 ]; do if [ \"$1\" = --dir ]; then into=$2; fi; shift; done\n\
               mkdir -p \"$into\" && cp -R \"$artifacts/.\" \"$into/\"\n\
             fi\n",
            calls = calls.display(),
            runs = runs.display(),
            downloaded = downloaded.display(),
        ),
    );
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = run ] || exit 2\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"{}\" \"$@\"\n",
            env!("CARGO_BIN_EXE_xtask")
        ),
    );
    let output = folder.path().join("github-output");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/release/reuse.sh");
    let path = format!("{}:{}", stand_in.display(), std::env::var("PATH").unwrap());

    let outcome = workspace
        .command(script)
        .arg(REPOSITORY)
        .env("PATH", path)
        .env("GITHUB_OUTPUT", &output)
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&outcome.stdout);
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert!(outcome.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.contains(&format!(
            "The hosted run 41 on {} (https://github.com/{REPOSITORY}/actions/runs/41), success: its gate records are read",
            hosted.head
        )),
        "{stdout}"
    );
    assert!(!stdout.contains("runs/42"), "{stdout}");
    assert!(
        stderr.contains(&format!("green on {} by hosted", &hosted.head[..10])),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "reused=goodfetch-conformance goodfetch-engine goodfetch-frontier goodfetch-proving-ground goodfetch-sink-s3\n"
    );
    let calls = std::fs::read_to_string(&calls).unwrap();
    assert!(
        calls.contains(&format!("head_sha={}", hosted.head)),
        "{calls}"
    );
}

/// The cell's Rust step skips the tests and the doctests of the crates the
/// reuse step output (`GOODFETCH_RELEASE_REUSED`, #3384), and still runs the
/// quarantine's skips.
#[cfg(unix)]
#[test]
fn the_release_cells_rust_step_skips_the_tests_and_doctests_of_the_reused_crates() {
    let checkout = tempfile::tempdir().unwrap();
    let release = checkout.path().join("ci/release");
    std::fs::create_dir_all(&release).unwrap();
    let script = release.join("cell.sh");
    // The script works in the checkout it lies in, so it runs from a copy.
    for path in ["ci/release/cell.sh", "ci/order-seed.sh"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path),
            checkout.path().join(path),
        )
        .unwrap();
    }
    std::fs::create_dir_all(checkout.path().join("target/release-suite")).unwrap();
    std::fs::write(
        checkout.path().join("target/release-suite/quarantine.json"),
        r#"{"nextest": ["--", "--skip", "a_quarantined_test"]}"#,
    )
    .unwrap();
    let stand_in = checkout.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let calls = checkout.path().join("calls");
    write_executable(
        &stand_in.join("cargo"),
        &format!("#!/bin/sh\necho \"cargo $*\" >>\"{}\"\n", calls.display()),
    );
    let path = format!("{}:{}", stand_in.display(), std::env::var("PATH").unwrap());

    let outcome = std::process::Command::new(&script)
        .arg("rust")
        .current_dir(checkout.path())
        .env("PATH", path)
        .env("CELL", "linux-x64-gnu")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("GOODFETCH_ORDER_SEED", "1")
        .env(
            "GOODFETCH_RELEASE_REUSED",
            "goodfetch-engine goodfetch-sink-s3",
        )
        .env_remove("GOODFETCH_SKIP_DOCTESTS")
        .env_remove("SHARD")
        .output()
        .unwrap();

    assert!(
        outcome.status.success(),
        "{}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    let calls = std::fs::read_to_string(&calls).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    let Some(rest) = lines[0].strip_prefix(
        "cargo nextest run --archive-file target/release-suite/tests.tar.zst --extract-to ",
    ) else {
        panic!("expected --extract-to prefix in nextest call: {}", lines[0]);
    };
    let Some(extract_dir) = rest.strip_suffix(
        " --workspace-remap . \
         --profile ci --partition hash:1/1 -E not (package(goodfetch-engine) | package(goodfetch-sink-s3)) \
         -- --skip a_quarantined_test",
    ) else {
        panic!(
            "expected reused-crate filter and quarantine skips in nextest call: {}",
            lines[0]
        );
    };
    assert!(
        !extract_dir.is_empty() && !extract_dir.contains(char::is_whitespace),
        "unexpected --extract-to path in nextest call: {}",
        lines[0]
    );
    assert!(
        !Path::new(extract_dir).exists(),
        "cell.sh should remove temporary extract_dir after nextest: {extract_dir}"
    );
    assert_eq!(
        lines[1],
        "cargo test --workspace --exclude goodfetch-engine --exclude goodfetch-sink-s3 --locked --doc \
         --target x86_64-unknown-linux-gnu --profile ci-test",
    );
}

/// Lint's register check reads the day: an Exception past its expiry fails
/// it (ADR 0140). A green lint from the Exception's last day is reused until
/// midnight UTC, and lint runs again from the day after.
#[test]
fn lint_reruns_on_the_same_tree_once_an_exception_of_the_register_has_expired() {
    let (workspace, _folder, records, _first) = gated_with_a_green_lint("2027-01-15");

    let at_the_days_last_second = plan_at(&workspace, &records, "1800057599");
    close_run(&workspace, &records, &at_the_days_last_second.head);
    let at_midnight = plan_at(&workspace, &records, "1800057600");

    assert_eq!(action(&at_the_days_last_second, "lint").0, "reuse");
    assert_eq!(action(&at_midnight, "lint").0, "run");
    assert_eq!(
        at_midnight.why["lint"],
        "lint's register check: X1: it expired on 2027-01-15: remove the gap, or ask the owner to extend it"
    );
}

/// With a GitHub token in the run's environment, lint's zizmor also runs
/// its online audits, which read GitHub: the gate's plan is told so
/// (`--zizmor-online`), and a green lint is not reused.
#[test]
fn lint_reruns_on_the_same_tree_when_its_zizmor_audits_online() {
    let (workspace, _folder, records, _first) = gated_with_a_green_lint("2027-01-30");

    let online = plan_with(&workspace, &records, "CI=", &["--zizmor-online"]);

    assert_eq!(action(&online, "lint").0, "run");
    assert_eq!(
        online.why["lint"],
        "lint's zizmor audits online with the run's GitHub token, so lint reads more than the tree"
    );
}

const ISSUE: &str = "/repos/goodfetch/goodfetch/issues/1601";

/// Lint's quarantine check reads each quarantined test's issue from GitHub
/// (ADR 0064): a green lint is not reused once that issue is closed.
#[test]
fn lint_reruns_on_the_same_tree_once_a_quarantined_tests_issue_is_closed() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "ci/quality-register.toml",
        crate::common::helpers::CLEAN_MANIFEST.as_bytes(),
    );
    workspace.write(
        "quarantine.toml",
        b"[[test]]\nrunner = \"nextest\"\nid = \"goodfetch-engine tests::flaky\"\nissue = 1601\ndate = 2026-11-13\n",
    );
    commit_all(&workspace, "Quarantine a test");
    let open = GitHub::serving(&[(
        ISSUE,
        r#"{ "number": 1601, "state": "open", "labels": [ { "name": "flaky-test" } ] }"#,
    )]);
    let closed = GitHub::serving(&[(
        ISSUE,
        r#"{ "number": 1601, "state": "closed", "labels": [ { "name": "flaky-test" } ] }"#,
    )]);
    let first = plan_reading_issues(&workspace, &records, &open);
    record(&workspace, &records, &first.head, "lint", "pass");
    close_run(&workspace, &records, &first.head);

    let while_open = plan_reading_issues(&workspace, &records, &open);
    close_run(&workspace, &records, &while_open.head);
    let after_the_close = plan_reading_issues(&workspace, &records, &closed);

    assert_eq!(action(&while_open, "lint").0, "reuse");
    assert_eq!(action(&after_the_close, "lint").0, "run");
    assert_eq!(
        after_the_close.why["lint"],
        "lint's quarantine check: goodfetch-engine tests::flaky: issue #1601 is closed; a quarantined test needs its open `flaky-test` issue (ADR 0064)"
    );
}

/// The plan reads the quarantined tests' issues only for a green lint it
/// would otherwise reuse: a run on another tree, which reruns lint whatever
/// they read, asks GitHub nothing.
#[test]
fn a_run_that_reruns_lint_reads_no_quarantined_tests_issue() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "ci/quality-register.toml",
        crate::common::helpers::CLEAN_MANIFEST.as_bytes(),
    );
    workspace.write(
        "quarantine.toml",
        b"[[test]]\nrunner = \"nextest\"\nid = \"goodfetch-engine tests::flaky\"\nissue = 1601\ndate = 2026-11-13\n",
    );
    commit_all(&workspace, "Quarantine a test");
    let github = GitHub::serving(&[(
        ISSUE,
        r#"{ "number": 1601, "state": "open", "labels": [ { "name": "flaky-test" } ] }"#,
    )]);
    let first = plan_reading_issues(&workspace, &records, &github);
    record(&workspace, &records, &first.head, "lint", "pass");
    close_run(&workspace, &records, &first.head);
    workspace.write("docs/index.md", b"# Changed\n");
    commit_all(&workspace, "Change the docs");

    let second = plan_reading_issues(&workspace, &records, &github);

    assert_eq!(action(&second, "lint").0, "run");
    assert_eq!(github.requests().len(), 0, "{:?}", github.requests());
}

/// A run whose environment differs (another test profile, selection or
/// engine) reuses nothing (the re-review's N1).
#[test]
fn a_run_in_another_environment_reuses_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    first_run(&workspace, &records);

    let second = plan_in(&workspace, &records, "CI=1");

    assert!(
        second.steps.values().all(|(action, _)| action == "run"),
        "{:?}",
        second.steps
    );
}

/// The host fingerprint covers the tools the gate's steps run that no
/// package of the system holds: a result recorded with one of them at one
/// version is not reused with it at another, whichever step ran it. A
/// stand-in first on `PATH` (and before Cargo's own folder, where Cargo
/// looks for its subcommands) gives the other version.
#[rstest::rstest]
#[case::just("just")]
#[case::rustups_toolchains("rustup")]
#[case::typos("typos")]
#[case::zizmor("zizmor")]
#[case::actionlint("actionlint")]
#[case::gitleaks("gitleaks")]
#[case::osv_scanner("osv-scanner")]
#[case::cargo_deny("cargo-deny")]
#[case::cargo_shear("cargo-shear")]
#[case::cargo_hakari("cargo-hakari")]
#[case::cargo_hack("cargo-hack")]
#[case::cargo_fuzz("cargo-fuzz")]
#[case::cargo_audit("cargo-audit")]
#[case::cargo_insta("cargo-insta")]
#[cfg(unix)]
fn a_run_with_a_tool_at_another_version_reuses_nothing(#[case] tool: &str) {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = first_run(&workspace, &records);
    let stand_in = tempfile::tempdir().unwrap();
    write_executable(
        &stand_in.path().join(tool),
        "#!/bin/sh\necho 'another version'\n",
    );
    let path = path_starting_with(stand_in.path());

    let second = parse(&planned_at(
        &workspace,
        &records,
        NOW,
        "CI=",
        &[],
        &[("PATH", &path)],
    ));

    assert_eq!(second.previous, first);
    assert!(
        second.steps.values().all(|(action, _)| action == "run"),
        "{:?}",
        second.steps
    );
    assert!(
        second.why["perf"].starts_with(&host_changed_since(&first)),
        "{}",
        second.why["perf"]
    );
}

/// `PATH` with `folder` first, then Cargo's own folder, where Cargo looks
/// for its subcommands before `PATH`, then the host's.
#[cfg(unix)]
fn path_starting_with(folder: &Path) -> std::ffi::OsString {
    let cargo_home = std::env::var_os("CARGO_HOME").map_or_else(
        || Path::new(&std::env::var_os("HOME").unwrap()).join(".cargo"),
        PathBuf::from,
    );
    std::env::join_paths(
        [folder.to_owned(), cargo_home.join("bin")]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

/// The reason every step gives after the host changed since the run on
/// `head`.
fn host_changed_since(head: &str) -> String {
    format!(
        "the host or its tools changed since the run on {}",
        &head[..10]
    )
}

/// The stand-ins above change the host by what they answer, never by
/// standing first on `PATH`: a command no step runs, put there the same way,
/// leaves the gate's results reused.
#[test]
#[cfg(unix)]
fn a_command_no_step_runs_first_on_the_path_keeps_the_gates_results() {
    let (workspace, _folder, records) = gated_repository(&[]);
    first_run(&workspace, &records);
    let stand_in = tempfile::tempdir().unwrap();
    write_executable(
        &stand_in.path().join("no-tool-of-the-gate"),
        "#!/bin/sh\necho 'another version'\n",
    );
    let path = path_starting_with(stand_in.path());

    let second = parse(&planned_at(
        &workspace,
        &records,
        NOW,
        "CI=",
        &[],
        &[("PATH", &path)],
    ));

    assert_eq!(action(&second, "perf").0, "reuse");
}

/// The proofs run Miri with no skip, so they fail on a toolchain without
/// its `miri` component: a result recorded with it is not reused once a
/// toolchain rustup holds has other components. `rustup` is a stand-in
/// that lists one toolchain and, as its components, the file beside it.
#[test]
#[cfg(unix)]
fn a_run_after_a_toolchain_lost_a_component_reuses_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let stand_in = tempfile::tempdir().unwrap();
    let components = stand_in.path().join("components");
    write_executable(
        &stand_in.path().join("rustup"),
        &format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n'toolchain list') echo 'nightly-2026-10-05-x86_64-unknown-linux-gnu' ;;\n'component list') cat '{}' ;;\nesac\n",
            components.display()
        ),
    );
    std::fs::write(&components, "miri-x86_64-unknown-linux-gnu\nrust-src\n").unwrap();
    let path = path_starting_with(stand_in.path());
    let plan_now = || {
        parse(&planned_at(
            &workspace,
            &records,
            NOW,
            "CI=",
            &[],
            &[("PATH", &path)],
        ))
    };
    let first = plan_now();
    record(&workspace, &records, &first.head, "perf", "pass");
    close_run(&workspace, &records, &first.head);
    assert_eq!(action(&plan_now(), "perf").0, "reuse");

    std::fs::write(&components, "rust-src\n").unwrap();
    let after = plan_now();

    assert_eq!(action(&after, "perf").0, "run");
    assert!(
        after.why["perf"].starts_with(&host_changed_since(&first.head)),
        "{}",
        after.why["perf"]
    );
}

/// Lint's pyright and mypy, and the suites' pytest, run on the Python of
/// the project's environment, which no file of the tree pins and the
/// system's `python3` need not be: a result recorded with the environment
/// on one Python is not reused with it on another.
#[test]
fn a_run_with_the_python_environment_on_another_python_reuses_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    // The environment is no part of the tree, as in the repository.
    workspace.write(".git/info/exclude", b".venv/\n");
    workspace.write(".venv/pyvenv.cfg", b"version_info = 3.12.12\n");
    let first = first_run(&workspace, &records);
    assert_eq!(action(&plan(&workspace, &records), "perf").0, "reuse");

    workspace.write(".venv/pyvenv.cfg", b"version_info = 3.14.4\n");
    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "perf").0, "run");
    assert!(
        second.why["perf"].starts_with(&host_changed_since(&first)),
        "{}",
        second.why["perf"]
    );
}

/// The folder `ci/gate-records.sh` prints in `folder`, a checkout of a
/// repository, without `GOODFETCH_GATE_RECORDS` set.
#[cfg(unix)]
fn shared_records(folder: &Path) -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/gate-records.sh");
    let output = std::process::Command::new(script)
        .current_dir(folder)
        .env_remove("GOODFETCH_GATE_RECORDS")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end())
}

/// Every worktree of a repository records into one folder of its common
/// directory, so a unit any local layer recorded green on a tree, in
/// whichever worktree, runs on that tree no more: the counted rows
/// `just preflight` recorded in one worktree are reused by a plan in another
/// on the same tree, and its log names the record and the layer (ADR 0135's
/// amendment of 2026-11-22).
#[test]
#[cfg(unix)]
fn a_result_recorded_in_one_worktree_is_reused_in_another_on_the_same_tree() {
    let workspace = repository();
    let other = tempfile::tempdir().unwrap();
    let second_worktree = other.path().join("slot");
    workspace.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        &second_worktree.to_string_lossy(),
        "HEAD",
    ]);
    let records = shared_records(workspace.path());
    assert_eq!(shared_records(&second_worktree), records);
    assert!(
        records.ends_with(".git/goodfetch-gate-runs"),
        "{}",
        records.display()
    );
    dep_info(&workspace, &records, &[]);
    let first = plan(&workspace, &records);
    let outcome = workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "preflight",
        "--records",
        &records.to_string_lossy(),
        "--head",
        &first.head,
        "--now",
        NOW,
        "--step",
        "counts",
        "--status",
        "pass",
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    close_run(&workspace, &records, &first.head);

    let output = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(&second_worktree)
        .env("GOODFETCH_GATE_KEY", Workspace::gate_key_path())
        .env("CARGO_NET_OFFLINE", "true")
        .args([
            "gate",
            "plan",
            "--records",
            &records.to_string_lossy(),
            "--now",
            NOW,
            "--target-dir",
            &target(&records).to_string_lossy(),
            "--environment",
            "CI=",
        ])
        .output()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    let second = parse(&Outcome {
        code: 0,
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: log.clone(),
    });

    assert_eq!(second.previous, first.head);
    assert_eq!(action(&second, "counts").0, "reuse", "{log}");
    assert_eq!(action(&second, "perf").0, "run", "{log}");
    let record = ledger_file(&records, &first.head, "tsv");
    assert!(
        log.contains(&format!("recorded in {}", record.display())),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "counts: reused, green on {} by preflight",
            &first.head[..10]
        )),
        "{log}"
    );
}

/// A nearer record of another host fingerprint has nothing a plan may
/// reuse, so the plan passes over it, says so, and plans from the nearest
/// record of its own host.
#[test]
fn a_nearer_record_of_another_host_is_passed_over_for_this_hosts() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = plan(&workspace, &records);
    record(&workspace, &records, &first.head, "perf", "pass");
    close_run(&workspace, &records, &first.head);
    workspace.write("docs/elsewhere.md", b"# Elsewhere\n");
    commit_all(&workspace, "A change gated on another host");
    let elsewhere = plan_in(&workspace, &records, "CI=1");
    record(&workspace, &records, &elsewhere.head, "perf", "pass");
    close_run(&workspace, &records, &elsewhere.head);
    workspace.write("docs/here.md", b"# Here\n");
    commit_all(&workspace, "A change gated here");

    let outcome = planned(&workspace, &records, "CI=", &[]);
    let third = parse(&outcome);

    assert_eq!(third.previous, first.head);
    assert_eq!(action(&third, "perf").0, "reuse", "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains(&format!(
            "the record {} (by merge) is of another host fingerprint, so its results cannot be reused: it is passed over.",
            ledger_file(&records, &elsewhere.head, "tsv").display()
        )),
        "{}",
        outcome.stderr
    );
}

/// Git also ignores what two files outside the tree name: the repository's
/// own `info/exclude` and the user's. Lint's check of `.gitignore`
/// (ci/ignored-sources.sh) and the tools that skip ignored files read them,
/// so a result recorded under one of them is not reused once it changed.
#[test]
fn a_run_after_the_ignore_file_of_the_repository_changed_reuses_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = first_run(&workspace, &records);

    workspace.write(".git/info/exclude", b"/target\n");
    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "perf").0, "run");
    assert!(
        second.why["perf"].starts_with(&host_changed_since(&first)),
        "{}",
        second.why["perf"]
    );
}

#[test]
fn a_run_after_the_ignore_file_of_the_user_changed_reuses_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let user = tempfile::tempdir().unwrap();
    let ignore = user.path().join("ignore");
    let config = user.path().join("gitconfig");
    std::fs::write(
        &config,
        format!(
            "[core]\n\texcludesFile = {}\n",
            ignore.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    std::fs::write(&ignore, "*.orig\n").unwrap();
    let plan_now = || {
        parse(&planned_at(
            &workspace,
            &records,
            NOW,
            "CI=",
            &[],
            &[("GIT_CONFIG_GLOBAL", config.as_os_str())],
        ))
    };
    let first = plan_now();
    record(&workspace, &records, &first.head, "perf", "pass");
    close_run(&workspace, &records, &first.head);
    assert_eq!(action(&plan_now(), "perf").0, "reuse");

    std::fs::write(&ignore, "*.orig\n/target\n").unwrap();
    let after = plan_now();

    assert_eq!(action(&after, "perf").0, "run");
    assert!(
        after.why["perf"].starts_with(&host_changed_since(&first.head)),
        "{}",
        after.why["perf"]
    );
}

/// The gate removes the caller's thread and job caps before any step
/// (`ci/pre-merge.sh`, #2090's F1), so no step of a planned run reads them
/// and the host fingerprint leaves them out (F5): a plan made by hand in a
/// shell that caps them reuses what the gate recorded.
#[test]
fn a_run_in_a_shell_that_caps_threads_and_jobs_reuses_the_gates_results() {
    let (workspace, _folder, records) = gated_repository(&[]);
    first_run(&workspace, &records);

    let capped = plan_in(
        &workspace,
        &records,
        "CARGO_BUILD_JOBS=4\nCI=\nNEXTEST_TEST_THREADS=4",
    );

    for step in ["perf", "tlc", "visual"] {
        assert_eq!(action(&capped, step).0, "reuse", "{step}");
    }
}

/// A crate is judged by the dep-info of each of its test targets: one with
/// none reruns, though another target's dep-info exists (the re-review's N3).
#[test]
fn a_crate_with_a_test_target_whose_dep_info_is_missing_reruns() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write("crates/goodfetch-engine/tests/it.rs", b"//! Its tests.\n");
    commit_all(&workspace, "Add the engine's integration tests");
    first_run(&workspace, &records);
    workspace.write("docs/index.md", b"# Changed\n");
    commit_all(&workspace, "Change the docs");

    let second = plan(&workspace, &records);

    let rerun = members(&second, "pre-merge");
    assert!(rerun.contains("goodfetch-engine"), "{rerun:?}");
    assert!(
        second.why["pre-merge"].contains("no dep-info of its test target `it`"),
        "{}",
        second.why["pre-merge"]
    );
}

/// A change to a crate's `tests/` folder after a recorded run reruns that
/// crate's tests alone: its test target's dep-info shows the target read
/// the file, and no library, executable or benchmark build did, so neither
/// its dependant nor perf reruns (#2238).
#[test]
fn a_change_to_a_crates_tests_folder_reruns_its_tests_alone() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write("crates/goodfetch-engine/tests/it.rs", b"//! Its tests.\n");
    commit_all(&workspace, "Add the engine's integration tests");
    let file = target(&records).join("debug/deps/it-0.d");
    let source = workspace.path().join("crates/goodfetch-engine/tests/it.rs");
    std::fs::write(&file, format!("{}: {}\n", file.display(), source.display())).unwrap();
    first_run(&workspace, &records);
    workspace.write(
        "crates/goodfetch-engine/tests/it.rs",
        b"//! Its tests, reworded.\n",
    );
    commit_all(&workspace, "Reword the engine's integration tests");

    let second = plan(&workspace, &records);

    let mut expected: BTreeSet<String> =
        SHUFFLED.iter().map(|member| (*member).to_owned()).collect();
    expected.insert("goodfetch-engine".to_owned());
    assert_eq!(
        (
            action(&second, "pre-merge").0,
            members(&second, "pre-merge")
        ),
        ("part", expected),
        "{}",
        second.why["pre-merge"]
    );
    assert_eq!(action(&second, "perf").0, "reuse", "{}", second.why["perf"]);
}

/// A changed file of a crate's `tests/` folder that a file outside it names
/// reruns the crate with its dependants, and the log gives that reason, not
/// the narrower one its integration tests' dep-info gives (#2238).
#[test]
fn a_tests_file_another_file_names_reruns_its_crate_with_its_dependants() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write("crates/goodfetch-engine/tests/it.rs", b"//! Its tests.\n");
    workspace.write(
        "shared/runners.toml",
        b"runner = \"crates/goodfetch-engine/tests/it.rs::every_case\"\n",
    );
    commit_all(
        &workspace,
        "Add the engine's integration tests and their runners",
    );
    let file = target(&records).join("debug/deps/it-0.d");
    let source = workspace.path().join("crates/goodfetch-engine/tests/it.rs");
    std::fs::write(&file, format!("{}: {}\n", file.display(), source.display())).unwrap();
    first_run(&workspace, &records);
    workspace.write(
        "crates/goodfetch-engine/tests/it.rs",
        b"//! Its tests, reworded.\n",
    );
    commit_all(&workspace, "Reword the engine's integration tests");

    let second = plan(&workspace, &records);

    let rerun = members(&second, "pre-merge");
    assert!(rerun.contains("goodfetch-frontier"), "{rerun:?}");
    let why = &second.why["pre-merge"];
    assert!(
        why.contains("shared/runners.toml names crates/goodfetch-engine/tests/it.rs"),
        "{why}"
    );
}

/// A nextest JUnit file of `cases`, each `(binary ID, test name, passed)`,
/// as nextest writes it, or, when not `whole`, one that declares a case
/// more than it holds, as a run stopped while writing it leaves it.
fn nextest_junit(cases: &[(&str, &str, bool)], whole: bool) -> String {
    use std::fmt::Write as _;
    let failures = cases.iter().filter(|(_, _, passed)| !passed).count();
    let declared = cases.len() + usize::from(!whole);
    let mut text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"nextest-run\" tests=\"{declared}\" failures=\"{failures}\" errors=\"0\">\n"
    );
    for (binary, name, passed) in cases {
        let _ = writeln!(text, "<testsuite name=\"{binary}\" tests=\"1\">");
        if *passed {
            let _ = writeln!(text, "<testcase name=\"{name}\" classname=\"{binary}\"/>");
        } else {
            let _ = writeln!(
                text,
                "<testcase name=\"{name}\" classname=\"{binary}\"><failure message=\"failed\">failed</failure></testcase>"
            );
        }
        text.push_str("</testsuite>\n");
    }
    text.push_str("</testsuites>\n");
    text
}

/// Records a step's result with the evidence `arguments` add.
fn record_with(workspace: &Workspace, records: &Path, head: &str, step: &str, arguments: &[&str]) {
    let records = records.to_string_lossy();
    let mut command = vec![
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records,
        "--head",
        head,
        "--now",
        NOW,
        "--step",
        step,
        "--status",
        "fail",
    ];
    command.extend(arguments);
    let outcome = workspace.xtask(&command);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// Records the first run's Pre-merge suite red with `junit` as its nextest
/// file, beside the records, and perf, TLC and visual green; then commits a
/// change that reaches no member.
fn red_pre_merge_suite_then_a_docs_change(workspace: &Workspace, records: &Path, junit: &str) {
    let first = plan(workspace, records);
    for step in ["perf", "tlc", "visual"] {
        record(workspace, records, &first.head, step, "pass");
    }
    let file = records.with_file_name("pre-merge-junit.xml");
    std::fs::write(&file, junit).unwrap();
    record_with(
        workspace,
        records,
        &first.head,
        "pre-merge",
        &["--junit", &file.to_string_lossy()],
    );
    close_run(workspace, records, &first.head);
    workspace.write("docs/index.md", b"# Changed\n");
    commit_all(workspace, "Change the docs");
}

/// A red Pre-merge suite, red in nextest alone, records red the crates with
/// a failing test and those holding insta snapshots, which cargo-insta
/// judges unreferenced only once every test passed, and green the others,
/// so the next run reuses them where the change since does not reach them
/// (the test-gate audit's options 4 and 4b).
#[test]
fn a_red_pre_merge_suite_records_green_each_crate_that_passed_in_full_but_one_holding_snapshots() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "crates/goodfetch-conformance/tests/snapshots/it__a_case.snap",
        b"---\nsource: tests/it.rs\n---\na case\n",
    );
    commit_all(&workspace, "Add a snapshot");
    red_pre_merge_suite_then_a_docs_change(
        &workspace,
        &records,
        &nextest_junit(
            &[
                ("goodfetch-engine", "dispatch::routes", false),
                ("goodfetch-frontier", "claim::slices", true),
                ("goodfetch-conformance::it", "a_case", true),
            ],
            true,
        ),
    );

    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "pre-merge").0, "part");
    let rerun = members(&second, "pre-merge");
    for red in ["goodfetch-engine", "goodfetch-conformance"] {
        assert!(rerun.contains(red), "{red} reused: {rerun:?}");
    }
    for passed in [
        "goodfetch-frontier",
        "goodfetch-sink-s3",
        "goodfetch-proving-ground",
    ] {
        assert!(!rerun.contains(passed), "{passed} reran: {rerun:?}");
    }
}

/// When the step's nextest file does not account for its failure, every
/// member records red, as without the file: no test failed in it, so the
/// failure was elsewhere; it is unfinished; or a failing test is of a crate
/// the step did not run.
#[rstest::rstest]
#[case::no_failing_test(&[("goodfetch-engine", "dispatch::routes", true)], true)]
#[case::unfinished(&[("goodfetch-engine", "dispatch::routes", false)], false)]
#[case::a_crate_the_step_did_not_run(&[("goodfetch-elsewhere", "a::test", false)], true)]
fn a_red_pre_merge_suite_its_file_does_not_account_for_records_every_member_red(
    #[case] cases: &[(&str, &str, bool)],
    #[case] whole: bool,
) {
    let (workspace, _folder, records) = gated_repository(&[]);
    red_pre_merge_suite_then_a_docs_change(&workspace, &records, &nextest_junit(cases, whole));

    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "pre-merge"), ("run", "-"));
}

/// A red stress run records green each crate whose every selected test
/// passed its count of times, and red the crate of a test that failed or
/// ran fewer times, across the run's files and its iterations' suites.
#[test]
fn a_red_stress_run_records_green_each_crate_whose_selected_tests_all_passed_their_count() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = plan(&workspace, &records);
    for step in ["perf", "tlc", "visual", "pre-merge"] {
        record(&workspace, &records, &first.head, step, "pass");
    }
    let folder = records.with_file_name("repeat-3");
    std::fs::create_dir_all(&folder).unwrap();
    let red = records.with_file_name("stress-red-commands.tsv");
    std::fs::write(&red, NEXTEST_TEST_FAILED).unwrap();
    let selection = records.with_file_name("stress-selection.tsv");
    std::fs::write(
        &selection,
        "3\tnextest\tgoodfetch-engine dispatch::routes\n\
         3\tnextest\tgoodfetch-frontier::it claim::slices\n\
         3\tvitest\tsdk > a case\n",
    )
    .unwrap();
    // The engine's test passed twice of three times; the frontier's three
    // times, its iterations in a batch file of their own.
    let engine = [
        ("goodfetch-engine@stress-0", "dispatch::routes", true),
        ("goodfetch-engine@stress-1", "dispatch::routes", true),
        ("goodfetch-engine@stress-2", "dispatch::routes", false),
    ];
    let frontier = [
        ("goodfetch-frontier::it@stress-0", "claim::slices", true),
        ("goodfetch-frontier::it@stress-1", "claim::slices", true),
        ("goodfetch-frontier::it@stress-2", "claim::slices", true),
    ];
    std::fs::write(
        folder.join("nextest-ci.1.xml"),
        nextest_junit(&engine, true),
    )
    .unwrap();
    std::fs::write(
        folder.join("nextest-ci.2.xml"),
        nextest_junit(&frontier, true),
    )
    .unwrap();
    record_with(
        &workspace,
        &records,
        &first.head,
        "stress",
        &[
            "--selection",
            &selection.to_string_lossy(),
            "--red-commands",
            &red.to_string_lossy(),
            "--started",
            STARTED,
            "--junit",
            &folder.to_string_lossy(),
        ],
    );
    close_run(&workspace, &records, &first.head);
    workspace.write("docs/index.md", b"# Changed\n");
    commit_all(&workspace, "Change the docs");

    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "stress").0, "part");
    let rerun = members(&second, "stress");
    assert!(rerun.contains("goodfetch-engine"), "{rerun:?}");
    assert!(!rerun.contains("goodfetch-frontier"), "{rerun:?}");
}

/// The stress run of the fixture's `xtask`, engine and frontier tests, and a
/// Vitest test, each its 20 times.
const SELECTION: &str = "20\tnextest\txtask::it a::flaky\n\
                         20\tnextest\tgoodfetch-engine b::steady\n\
                         20\tnextest\tgoodfetch-frontier::it c::steady\n\
                         20\tvitest\tsdk > a case\n";

/// What `just repeat --until-red` says of a nextest run with a failing test.
const NEXTEST_TEST_FAILED: &str = "nextest\t100\n";

/// When the fixture's stress runs begin: before `NOW`, when they are recorded.
const STARTED: &str = "1799999000";

/// Records `plan`'s stress run red with `selection`, each of `iterations` the
/// nextest cases one iteration ran, as `just repeat --until-red` keeps them.
fn red_stress_run(
    workspace: &Workspace,
    records: &Path,
    plan: &Plan,
    selection: &str,
    iterations: &[Vec<(&str, &str, bool)>],
) {
    red_stress_run_saying(
        workspace,
        records,
        plan,
        Some(selection),
        iterations,
        Some(NEXTEST_TEST_FAILED),
    );
}

/// As [`red_stress_run`], with the commands the run says went red, if it says,
/// and its selection, if it left one.
fn red_stress_run_saying(
    workspace: &Workspace,
    records: &Path,
    plan: &Plan,
    selection: Option<&str>,
    iterations: &[Vec<(&str, &str, bool)>],
    red_commands: Option<&str>,
) {
    let folder = records.with_file_name(format!("repeat-of-{}", plan.head));
    std::fs::create_dir_all(&folder).unwrap();
    for (iteration, cases) in iterations.iter().enumerate() {
        std::fs::write(
            folder.join(format!("nextest-ci.1.{iteration}.xml")),
            nextest_junit(cases, true),
        )
        .unwrap();
    }
    let file = folder.with_extension("selection");
    if let Some(selection) = selection {
        std::fs::write(&file, selection).unwrap();
    }
    let red = folder.with_extension("red");
    if let Some(red_commands) = red_commands {
        std::fs::write(&red, red_commands).unwrap();
    }
    record_with(
        workspace,
        records,
        &plan.head,
        "stress",
        &[
            "--selection",
            &file.to_string_lossy(),
            "--red-commands",
            &red.to_string_lossy(),
            "--started",
            STARTED,
            "--junit",
            &folder.to_string_lossy(),
        ],
    );
    close_run(workspace, records, &plan.head);
}

/// The iterations of a run on SELECTION that went red on xtask's test on the
/// last of `passes` + 1: the engine's and the frontier's passed each time.
fn red_on_xtask_after(passes: usize) -> Vec<Vec<(&'static str, &'static str, bool)>> {
    (0..=passes)
        .map(|iteration| {
            vec![
                ("xtask::it@stress-0", "a::flaky", iteration < passes),
                ("goodfetch-engine@stress-0", "b::steady", true),
                ("goodfetch-frontier::it@stress-0", "c::steady", true),
            ]
        })
        .collect()
}

/// The fixture with xtask, on a first run with every step green but the stress
/// run, red on xtask's test on its 7th pass; then a fix to that test's file.
/// Returns the first head.
fn red_on_xtask_then_its_fix(workspace: &Workspace, records: &Path) -> String {
    add_xtask(workspace, records);
    let first = plan(workspace, records);
    for step in first.steps.keys() {
        if step != "stress" {
            record(workspace, records, &first.head, step, "pass");
        }
    }
    red_stress_run(
        workspace,
        records,
        &first,
        SELECTION,
        &red_on_xtask_after(6),
    );
    workspace.write("xtask/tests/it/stress.rs", b"//! The fix.\n");
    commit_all(workspace, "Fix the flaky test");
    first.head
}

/// The earned file of the run on `head`, as `<member> <origin> <passes> <test>`
/// lines, or none.
fn earned(records: &Path, head: &str) -> Vec<String> {
    std::fs::read_to_string(ledger_file(records, head, "earned"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [member, origin, _at, passes, test] = fields.as_slice() else {
                panic!("an earned line has five fields, not {line:?}");
            };
            format!("{member} {origin} {passes} {test}")
        })
        .collect()
}

/// #2233, as on #2223's gate at f5841c69f: one test failed in xtask on the
/// 7th pass. The fix's plan reruns the members it reaches and those short of
/// their passes, each of which keeps the clean passes it has; the member with
/// the red test keeps none, and the Vitest member, which runs in the head's
/// order, none. Nothing else reruns.
#[test]
fn a_red_stress_run_leaves_its_clean_members_their_passes_and_the_fix_reruns_what_it_reaches() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = red_on_xtask_then_its_fix(&workspace, &records);

    let second = plan(&workspace, &records);

    assert_eq!(action(&second, "stress").0, "part", "{:?}", second.why);
    let mut rerun: BTreeSet<String> = SHUFFLED.iter().map(|member| (*member).to_owned()).collect();
    rerun.extend(["xtask", "goodfetch-engine", "goodfetch-frontier"].map(str::to_owned));
    assert_eq!(members(&second, "stress"), rerun);
    assert_eq!(
        earned(&records, &second.head),
        [
            format!("goodfetch-engine {first} 7 goodfetch-engine b::steady"),
            format!("goodfetch-frontier {first} 7 goodfetch-frontier::it c::steady"),
        ]
    );
    // The fix reaches xtask's tests alone in the Pre-merge suite.
    let mut suites: BTreeSet<String> = SHUFFLED.iter().map(|member| (*member).to_owned()).collect();
    suites.insert("xtask".to_owned());
    assert_eq!(members(&second, "pre-merge"), suites);
    for step in [
        "perf",
        "visual",
        "tlc",
        "kennel",
        "msrv",
        "miri",
        "loom",
        "simulation",
        "windows",
    ] {
        assert_eq!(action(&second, step).0, "reuse", "{step}: {:?}", second.why);
    }
}

/// A later red run adds a clean member's passes to what it had, keeping the
/// head and the time of its earliest; a member that went red in it loses
/// them, so a planted failure both turns the run red and starts the member's
/// count again.
#[test]
fn a_later_red_run_adds_to_clean_passes_and_a_red_test_takes_its_members_away() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = red_on_xtask_then_its_fix(&workspace, &records);
    let second = plan(&workspace, &records);
    let cases = |engine: bool| {
        vec![
            ("goodfetch-engine@stress-0", "b::steady", engine),
            ("goodfetch-frontier::it@stress-0", "c::steady", true),
        ]
    };
    // The 13 passes they owe; the engine's test, planted red, fails the 4th.
    red_stress_run(
        &workspace,
        &records,
        &second,
        "13\tnextest\tgoodfetch-engine b::steady\n13\tnextest\tgoodfetch-frontier::it c::steady\n",
        &[cases(true), cases(true), cases(true), cases(false)],
    );

    assert_eq!(
        earned(&records, &second.head),
        [format!(
            "goodfetch-frontier {first} 11 goodfetch-frontier::it c::steady"
        )]
    );
    let third = plan(&workspace, &records);
    assert!(members(&third, "stress").contains("goodfetch-engine"));
    assert_eq!(
        earned(&records, &third.head),
        [format!(
            "goodfetch-frontier {first} 11 goodfetch-frontier::it c::steady"
        )],
        "{:?}",
        third.why
    );
}

/// A red run whose files do not account for its failure records every member
/// red, and with no clean pass it can vouch for: the passes it was handed go,
/// and the crate behind a crash keeps nothing. Nextest went red with no failing
/// test in its files, or exited as no test failure does, or the run says
/// nothing of what went red, or its selection is gone.
#[rstest::rstest]
#[case::nextest_red_and_no_failing_test(Some("nextest\t100\n"), true, false)]
#[case::nextest_ended_as_no_failure_does(Some("nextest\t101\n"), true, false)]
#[case::another_batch_ended_as_no_failure_does(Some("nextest\t100\nnextest\t101\n"), true, true)]
#[case::no_word_of_what_went_red(None, true, false)]
#[case::no_selection(Some("nextest\t100\n"), false, true)]
fn a_red_stress_run_its_files_do_not_account_for_leaves_no_earned_passes(
    #[case] red_commands: Option<&str>,
    #[case] has_selection: bool,
    #[case] a_test_failed: bool,
) {
    let (workspace, _folder, records) = gated_repository(&[]);
    red_on_xtask_then_its_fix(&workspace, &records);
    let second = plan(&workspace, &records);
    assert_ne!(earned(&records, &second.head), Vec::<String>::new());
    let cases = vec![
        ("goodfetch-engine@stress-0", "b::steady", true),
        (
            "goodfetch-frontier::it@stress-0",
            "c::steady",
            !a_test_failed,
        ),
    ];

    red_stress_run_saying(
        &workspace,
        &records,
        &second,
        has_selection.then_some(
            "13\tnextest\tgoodfetch-engine b::steady\n13\tnextest\tgoodfetch-frontier::it c::steady\n",
        ),
        &[cases.clone(), cases],
        red_commands,
    );

    assert_eq!(earned(&records, &second.head), Vec::<String>::new());
    let third = plan(&workspace, &records);
    assert_eq!(earned(&records, &third.head), Vec::<String>::new());
    assert!(
        members(&third, "stress").contains("goodfetch-engine"),
        "{:?}",
        third.why
    );
}

/// Vitest, Playwright and pytest run after nextest and each in its own process,
/// so a red one says nothing of the crates: each that passed its count records
/// green, and one a later count left short keeps what it has.
#[test]
fn a_red_run_of_another_runner_leaves_the_crates_what_their_files_show() {
    let (workspace, _folder, records) = gated_repository(&[]);
    add_xtask(&workspace, &records);
    let first = plan(&workspace, &records);
    for step in first.steps.keys() {
        if step != "stress" {
            record(&workspace, &records, &first.head, step, "pass");
        }
    }
    let cases = vec![("goodfetch-engine@stress-0", "b::steady", true)];

    red_stress_run_saying(
        &workspace,
        &records,
        &first,
        Some(
            "2\tnextest\tgoodfetch-engine b::steady\n2\tvitest\tsdk > a case\n\
             20\tnextest\tgoodfetch-frontier::it c::steady\n",
        ),
        &[cases.clone(), cases],
        Some("vitest\t1\n"),
    );

    let recorded = std::fs::read_to_string(ledger_file(&records, &first.head, "tsv")).unwrap();
    let status = |member: &str| {
        let unit = format!("stress:{member}\t");
        recorded
            .lines()
            .rfind(|line| line.starts_with(&unit))
            .map(|line| line.split('\t').nth(1).unwrap().to_owned())
    };
    assert_eq!(status("goodfetch-engine").as_deref(), Some("pass"));
    assert_eq!(status("goodfetch-frontier").as_deref(), Some("fail"));
}

/// An earned file that cannot be read earns nothing: the plan still runs, and
/// the members run their whole count.
#[test]
fn an_unreadable_earned_file_earns_nothing() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = red_on_xtask_then_its_fix(&workspace, &records);
    std::fs::write(ledger_file(&records, &first, "earned"), "not a line\n").unwrap();

    let second = plan(&workspace, &records);

    assert!(
        members(&second, "stress").contains("goodfetch-engine"),
        "{:?}",
        second.why
    );
    assert_eq!(earned(&records, &second.head), Vec::<String>::new());
}

/// `xtask stress select` reads the file the plan wrote; a green run then
/// records each member that kept passes green, with the start of the first run
/// that gave one and the head it ran on, so the age limit counts from it and
/// the backstop finds it.
#[test]
fn a_green_run_keeps_where_its_earned_passes_came_from() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = red_on_xtask_then_its_fix(&workspace, &records);
    let second = plan(&workspace, &records);

    record(&workspace, &records, &second.head, "stress", "pass");

    let recorded = std::fs::read_to_string(ledger_file(&records, &second.head, "tsv")).unwrap();
    let line = recorded
        .lines()
        .rfind(|line| line.starts_with("stress:goodfetch-engine\t"))
        .unwrap();
    let fields: Vec<&str> = line.split('\t').collect();
    assert_eq!(fields[1], "pass", "{line}");
    assert_eq!(fields[2], second.head, "{line}");
    assert_eq!(fields[4], STARTED, "{line}");
    assert_eq!(fields[5], "merge", "{line}");
    assert_eq!(fields[6], first, "{line}");
    assert_eq!(earned(&records, &second.head), Vec::<String>::new());
}

/// The age limit counts from the start of the run that gave the first pass,
/// which is no later than the pass, not from the end of that run: a run that
/// began past the limit and ended within it leaves nothing to count.
#[test]
fn earned_passes_age_from_the_start_of_the_run_that_gave_them() {
    let (workspace, _folder, records) = gated_repository(&[]);
    add_xtask(&workspace, &records);
    let first = plan(&workspace, &records);
    for step in first.steps.keys() {
        if step != "stress" {
            record(&workspace, &records, &first.head, step, "pass");
        }
    }
    let folder = records.with_file_name("repeat-of-first");
    std::fs::create_dir_all(&folder).unwrap();
    for (iteration, cases) in red_on_xtask_after(6).iter().enumerate() {
        std::fs::write(
            folder.join(format!("nextest-ci.1.{iteration}.xml")),
            nextest_junit(cases, true),
        )
        .unwrap();
    }
    let selection = folder.with_extension("selection");
    std::fs::write(&selection, SELECTION).unwrap();
    let red = folder.with_extension("red");
    std::fs::write(&red, NEXTEST_TEST_FAILED).unwrap();
    let a_day_and_more_ago = NOW.parse::<u64>().unwrap() - 24 * 60 * 60 - 1;

    record_with(
        &workspace,
        &records,
        &first.head,
        "stress",
        &[
            "--selection",
            &selection.to_string_lossy(),
            "--red-commands",
            &red.to_string_lossy(),
            "--started",
            &a_day_and_more_ago.to_string(),
            "--junit",
            &folder.to_string_lossy(),
        ],
    );
    assert_ne!(earned(&records, &first.head), Vec::<String>::new());
    workspace.write("xtask/tests/it/stress.rs", b"//! The fix.\n");
    commit_all(&workspace, "Fix the flaky test");

    let second = plan(&workspace, &records);

    assert_eq!(earned(&records, &second.head), Vec::<String>::new());
}

/// The selection counted the earned file `xtask gate plan` wrote, and only the
/// record can mark a green result as resting on those passes for the backstop:
/// a file that can no longer be read, or that lost a member the plan kept, fails
/// the record, and no green result lands without its mark.
#[rstest::rstest]
#[case::cannot_be_read(Some("not a line\n"))]
#[case::is_gone(None)]
fn a_stress_result_is_not_recorded_when_its_earned_file_no_longer_says(
    #[case] now_holds: Option<&str>,
) {
    let (workspace, _folder, records) = gated_repository(&[]);
    red_on_xtask_then_its_fix(&workspace, &records);
    let second = plan(&workspace, &records);
    let file = ledger_file(&records, &second.head, "earned");
    match now_holds {
        Some(text) => std::fs::write(&file, text).unwrap(),
        None => std::fs::remove_file(&file).unwrap(),
    }

    let outcome = workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        &second.head,
        "--now",
        NOW,
        "--step",
        "stress",
        "--status",
        "pass",
    ]);

    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    let recorded = std::fs::read_to_string(ledger_file(&records, &second.head, "tsv")).unwrap();
    assert!(
        !recorded
            .lines()
            .any(|line| line.starts_with("stress:goodfetch-engine\t")),
        "{recorded}"
    );
}

/// The backstop: a full run on main's head stresses nothing, since its base is
/// that head, so its green says nothing of a result that counted passes from an
/// earlier head. The comparison lists each one, with the base its run compared
/// with, for the backstop to stress again.
#[test]
fn a_full_run_lists_each_result_that_counted_earlier_passes() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let first = red_on_xtask_then_its_fix(&workspace, &records);
    let second = plan(&workspace, &records);
    record_plan(&workspace, &records, &second, &[]);
    workspace.git(&["commit", "--quiet", "--allow-empty", "--message", "Merge"]);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);

    let compared = compare(&workspace, &backstop, &records, &full.head);

    assert_eq!(compared.code, 0, "{}", compared.stderr);
    let base = workspace.git(&["rev-parse", "origin/main"]);
    assert_eq!(
        found_in(&compared),
        ["goodfetch-engine", "goodfetch-frontier"].map(|member| serde_json::json!({
            "kind": "earned", "unit": format!("stress:{member}"), "step": "stress",
            "member": member, "run": second.head, "origin": first, "base": base.trim(),
        })),
        "{}",
        compared.stdout
    );
}

fn found_in(compared: &Outcome) -> Vec<serde_json::Value> {
    serde_json::from_str(&compared.stdout).unwrap()
}

/// `head`, on `trunk`'s line, merged as `gh pr merge --merge` merges: a merge
/// commit whose second parent is the gated head.
fn merged(workspace: &Workspace, head: &str) -> String {
    workspace.git(&["merge", "--quiet", "--no-ff", "--message", "Merge", head]);
    workspace.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

/// Pull request A merges with earned passes, then pull request B merges on
/// another tree before the backstop runs, carrying A's results. Those results
/// are listed from any full run after it, until a green backstop run holds A's
/// merge, however many merges or skipped days came between; a head that never
/// merged is not.
#[test]
fn a_full_run_lists_the_earned_passes_of_every_merge_since_the_last_green_run() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let before_a = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let first = red_on_xtask_then_its_fix(&workspace, &records);
    let a = plan(&workspace, &records);
    record_plan(&workspace, &records, &a, &[]);
    // `trunk` starts where A's branch left the fixture, before xtask's commits.
    workspace.git(&["switch", "--quiet", "--create", "trunk", &before_a]);
    let merged_a = merged(&workspace, &a.head);
    let a_tree = workspace.git(&["rev-parse", "HEAD^{tree}"]);
    // Pull request B, on another tree, with nothing earned.
    workspace.git(&["switch", "--quiet", "--create", "b"]);
    workspace.write("docs/b.md", b"# B\n");
    commit_all(&workspace, "Change B");
    let b = plan(&workspace, &records);
    record_plan(&workspace, &records, &b, &[]);
    workspace.git(&["switch", "--quiet", "trunk"]);
    merged(&workspace, &b.head);
    assert_ne!(workspace.git(&["rev-parse", "HEAD^{tree}"]), a_tree);
    // A head with earned passes that never merged.
    workspace.git(&["switch", "--quiet", "--create", "never-merged"]);
    workspace.write("docs/never.md", b"# Never\n");
    commit_all(&workspace, "Change never merged");
    let never = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    write_signed_record(
        &workspace,
        &records,
        &never,
        &[
            "base\tb",
            "host\th",
            &format!("stress:goodfetch-conformance\tpass\t{never}\tt\t{NOW}\tmerge\t{first}"),
        ],
    );
    workspace.git(&["switch", "--quiet", "trunk"]);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);
    let listed = |since: Option<&str>| -> Vec<(String, String)> {
        let outcome = compare_since(&workspace, &backstop, &records, &full.head, since);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        found_in(&outcome)
            .iter()
            .filter(|found| found["kind"] == "earned")
            .map(|found| {
                (
                    found["run"].as_str().unwrap().to_owned(),
                    found["member"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    // The last green run was before A merged, or the backstop never ran green.
    let of_a_and_b_carrying_them: Vec<(String, String)> = [&a.head, &b.head]
        .into_iter()
        .flat_map(|run| {
            ["goodfetch-engine", "goodfetch-frontier"]
                .map(|member| (run.clone(), member.to_owned()))
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(listed(Some(&before_a)), of_a_and_b_carrying_them);
    assert_eq!(listed(None), of_a_and_b_carrying_them);
    // A green run holds A's merge: those passes are done with, B's carrying them
    // included.
    assert_eq!(listed(Some(&merged_a)), []);
}

/// A pull request pushed again over its first head: the head that merged carries
/// a result that counted earned passes from the first, which `main` never held.
/// No green run stressed those passes again, so the result is listed.
#[test]
fn a_result_carried_from_a_head_main_never_held_is_listed() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let before = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write("docs/pushed.md", b"# First push\n");
    commit_all(&workspace, "First push");
    let first_push = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["switch", "--quiet", "--create", "second-push", &before]);
    workspace.write("docs/pushed.md", b"# Second push\n");
    commit_all(&workspace, "Second push");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    write_signed_record(
        &workspace,
        &records,
        &head,
        &[
            "base\tb",
            "host\th",
            &format!("stress:goodfetch-conformance\tpass\t{first_push}\tt\t{NOW}\tmerge\t{before}"),
        ],
    );
    workspace.git(&["switch", "--quiet", "--create", "trunk", &before]);
    merged(&workspace, &head);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);

    let compared = compare_since(&workspace, &backstop, &records, &full.head, Some(&before));

    assert_eq!(compared.code, 0, "{}", compared.stderr);
    assert!(
        found_in(&compared)
            .iter()
            .any(|found| found["kind"] == "earned"
                && found["run"] == head.as_str()
                && found["member"] == "goodfetch-conformance"),
        "{}",
        compared.stdout
    );
}

/// How `ci/merge-pr.sh` opens the message of a merge a full gate passed, and of
/// one a quick gate passed, which `merge_pr` holds it to.
const FULL_GATE_MERGE: &str = "Merged on the local gate: `just pre-merge all`, which starts with `just quick all`'s lint and runs the Quick suite's tests in its Pre-merge suite, passed.";
const QUICK_GATE_MERGE: &str = "Merged on the local gate: `just pre-merge quick` (no test, benchmark, model, container or Evaluation reads the change) passed.";

/// A commit on a branch of its own from `from`, merged nowhere yet: its head.
fn change_from(workspace: &Workspace, from: &str, name: &str) -> String {
    workspace.git(&["switch", "--quiet", "--create", name, from]);
    workspace.write(&format!("docs/{name}.md"), b"# A change\n");
    commit_all(workspace, name);
    workspace.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

/// `head` merged on `trunk` with `message`, as `just merge` words its merge.
fn merged_saying(workspace: &Workspace, head: &str, message: &str) -> String {
    workspace.git(&["switch", "--quiet", "trunk"]);
    workspace.git(&["merge", "--quiet", "--no-ff", "--message", message, head]);
    workspace.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

/// How `ci/merge-pr.sh` opens the message of a merge the quick gate passed on a
/// change a test reads. No plan reads a merge's message.
const QUICK_GATE_MERGE_A_TEST_READS: &str =
    "Merged on the local gate: `just pre-merge quick` (a test reads the change) passed.";

/// A pull request from `main`'s head, on the branch `name`, checked out: it
/// adds a test of that name to `source`. Its head.
fn pull_request_adding_a_test(workspace: &Workspace, name: &str, source: &str) -> String {
    workspace.git(&["switch", "--quiet", "--create", name, "main"]);
    workspace.append(
        source,
        &format!("#[test]\nfn {}() {{}}\n", name.replace('-', "_")),
    );
    commit_all(workspace, name);
    workspace.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

/// `head` merged into `main` with `message`, as `just merge` merges, and
/// `origin/main` moved to the merge.
fn merged_into_main(workspace: &Workspace, head: &str, message: &str) {
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.git(&["merge", "--quiet", "--no-ff", "--message", message, head]);
    workspace.git(&["update-ref", "refs/remotes/origin/main", "main"]);
}

/// A pull request that adds a test to the engine, its full gate recorded green
/// on its head and that head merged into `main`: the gated head.
fn full_gate_merged(workspace: &Workspace, records: &Path) -> String {
    let head = pull_request_adding_a_test(
        workspace,
        "full-gated",
        "crates/goodfetch-engine/src/lib.rs",
    );
    let gate = plan(workspace, records);
    record_plan(workspace, records, &gate, &[]);
    merged_into_main(workspace, &head, FULL_GATE_MERGE);
    head
}

/// What `main` took since its last full gate, and the next pull request to
/// take one: a full gate recorded green on a head that then merged; two pull
/// requests merged on the quick gate since, each adding a test, which leaves
/// no record; and a third pull request, which adds a test too, checked out.
/// The repository, its records' folder with what holds it, and the head the
/// full gate ran on.
pub(crate) fn quick_merges_since_a_full_gate() -> (Workspace, tempfile::TempDir, PathBuf, String) {
    let (workspace, folder, records) = gated_repository(&[]);
    let full_gate = full_gate_merged(&workspace, &records);
    for (name, source) in [
        ("first-quick-merge", "crates/goodfetch-engine/src/lease.rs"),
        (
            "second-quick-merge",
            "crates/goodfetch-conformance/src/lib.rs",
        ),
    ] {
        let head = pull_request_adding_a_test(&workspace, name, source);
        merged_into_main(&workspace, &head, QUICK_GATE_MERGE_A_TEST_READS);
    }
    pull_request_adding_a_test(
        &workspace,
        "third-pull-request",
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
    );
    (workspace, folder, records, full_gate)
}

/// Cumulative `stress.base` walkback is retired (spec #4186, #4205): re-gating
/// a PR after a fix reuses earlier results without walking `stress` back to an
/// older full gate on `main`.
#[test]
fn a_run_on_the_pull_requests_own_earlier_head_is_not_where_its_stress_run_starts() {
    let (workspace, _folder, records, full_gate) = quick_merges_since_a_full_gate();
    let first = plan(&workspace, &records);
    record_plan(&workspace, &records, &first, &["stress"]);
    workspace.write("docs/fix.md", b"# A fix\n");
    commit_all(&workspace, "Fix what the first gate found");

    let second = planned(&workspace, &records, "CI=", &[]);
    let parsed = parse(&second);

    assert_eq!(parsed.previous, first.head);
    assert!(
        !second.stdout.contains("stress.base="),
        "cumulative stress.base walkback must be retired:\n{}",
        second.stdout
    );
    assert_eq!(first.perf_base, full_gate);
    assert_eq!(parsed.perf_base, full_gate);
}

/// Cumulative `stress.base` walkback is retired (spec #4186, #4205): an earlier
/// red or incomplete full gate on `main` never widens the next PR's stress base.
#[rstest::rstest]
#[case::red(Some("fail"))]
#[case::never_ended(None)]
fn a_full_gate_whose_stress_run_did_not_pass_is_not_where_the_next_stress_run_starts(
    #[case] stress: Option<&str>,
) {
    let (workspace, _folder, records) = gated_repository(&[]);
    let _passed = full_gate_merged(&workspace, &records);
    pull_request_adding_a_test(
        &workspace,
        "gated-red",
        "crates/goodfetch-engine/src/lease.rs",
    );
    let red = plan(&workspace, &records);
    for step in red.steps.keys().filter(|step| *step != "stress") {
        record(&workspace, &records, &red.head, step, "pass");
    }
    if let Some(status) = stress {
        record(&workspace, &records, &red.head, "stress", status);
    }
    workspace.write("docs/fix.md", b"# A fix\n");
    commit_all(&workspace, "Fix what the full gate found");
    let fixed = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    merged_into_main(&workspace, &fixed, QUICK_GATE_MERGE_A_TEST_READS);
    pull_request_adding_a_test(
        &workspace,
        "next-full-gate",
        "crates/goodfetch-conformance/src/lib.rs",
    );

    let next = planned(&workspace, &records, "CI=", &[]);

    assert!(!next.stdout.contains("stress.base="), "{}", next.stdout);
}

/// With cumulative `stress.base` retired (#4205), the plan never emits a
/// cumulative `stress.base=` override after docs-only merges either.
#[test]
fn with_nothing_a_test_reads_merged_since_the_last_full_gate_the_stress_run_keeps_its_base() {
    let (workspace, _folder, records) = gated_repository(&[]);
    full_gate_merged(&workspace, &records);
    let documents = change_from(&workspace, "main", "documents");
    merged_into_main(&workspace, &documents, QUICK_GATE_MERGE);
    pull_request_adding_a_test(
        &workspace,
        "next-full-gate",
        "crates/goodfetch-conformance/src/lib.rs",
    );

    let next = planned(&workspace, &records, "CI=", &[]);

    assert!(!next.stdout.contains("stress.base="), "{}", next.stdout);
}

/// With no record of a full gate on a head `main` holds, the stress run keeps
/// the PR's own base without emitting `stress.base=`.
#[test]
fn with_no_full_gate_recorded_the_stress_run_keeps_its_base() {
    let (workspace, _folder, records, _) = quick_merges_since_a_full_gate();
    std::fs::remove_dir_all(&records).unwrap();

    let next = planned(&workspace, &records, "CI=", &[]);

    assert_eq!(parse(&next).previous, "none");
    assert!(!next.stdout.contains("stress.base="), "{}", next.stdout);
}

/// What the retired walkback log used to print.
const NO_FULL_GATE_RECORDED: &str =
    "no record of an earlier full gate whose stress run passed is on the base's history";

/// With cumulative `stress.base` walkback retired (#4205), the plan no longer
/// emits walkback warnings about unrelated quick merges on `main`.
#[test]
fn with_no_full_gate_recorded_the_plans_log_emits_no_stress_base_walkback_note() {
    let (workspace, _folder, records, _) = quick_merges_since_a_full_gate();
    std::fs::remove_dir_all(&records).unwrap();

    let next = planned(&workspace, &records, "CI=", &[]);

    assert!(
        !next.stderr.contains(NO_FULL_GATE_RECORDED),
        "{}",
        next.stderr
    );
}

/// With cumulative `stress.base` walkback retired (#4205), the plan emits no
/// `stress.base=` line and no walkback log note.
#[test]
fn with_a_full_gate_recorded_the_plans_log_does_not_say_the_stress_run_leaves_tests_out() {
    let (workspace, _folder, records) = gated_repository(&[]);
    full_gate_merged(&workspace, &records);
    let documents = change_from(&workspace, "main", "documents");
    merged_into_main(&workspace, &documents, QUICK_GATE_MERGE);
    pull_request_adding_a_test(
        &workspace,
        "next-full-gate",
        "crates/goodfetch-conformance/src/lib.rs",
    );

    let next = planned(&workspace, &records, "CI=", &[]);

    assert!(!next.stdout.contains("stress.base="), "{}", next.stdout);
    assert!(
        !next.stderr.contains(NO_FULL_GATE_RECORDED),
        "{}",
        next.stderr
    );
}

/// A run on `main` itself emits no `stress.base=` line.
#[test]
fn a_run_on_main_itself_keeps_the_stress_runs_base() {
    let (workspace, _folder, records, _) = quick_merges_since_a_full_gate();
    workspace.git(&["switch", "--quiet", "--detach", "main"]);

    let on_main = planned(&workspace, &records, "CI=", &["--full"]);

    assert!(
        !on_main.stdout.contains("stress.base="),
        "{}",
        on_main.stdout
    );
}

/// The runs the comparison says have no record, `""` for the whole folder.
fn missing_in(compared: &Outcome) -> Vec<String> {
    assert_eq!(compared.code, 0, "{}", compared.stderr);
    found_in(compared)
        .iter()
        .filter(|found| found["kind"] == "missing")
        .map(|found| found["run"].as_str().unwrap().to_owned())
        .collect()
}

/// A full gate leaves a record that may hold earned passes, so a merge it passed
/// since the last green run must have one: without it, the day could not say what
/// the merge earned. A quick or docs gate leaves none, and a merge the last green
/// run holds is done with. With no green run there is no range to hold them to:
/// history holds merges whose records went long ago.
#[test]
fn a_full_gates_merge_since_the_last_green_run_needs_its_record() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let before = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let earlier = change_from(&workspace, &before, "earlier");
    let kept = change_from(&workspace, &before, "kept");
    let lost = change_from(&workspace, &before, "lost");
    let quick = change_from(&workspace, &before, "quick");
    write_signed_record(&workspace, &records, &kept, &["base\tb", "host\th"]);
    workspace.git(&["switch", "--quiet", "--create", "trunk", &before]);
    let last_green = merged_saying(&workspace, &earlier, FULL_GATE_MERGE);
    merged_saying(&workspace, &kept, FULL_GATE_MERGE);
    merged_saying(&workspace, &lost, FULL_GATE_MERGE);
    merged_saying(&workspace, &quick, QUICK_GATE_MERGE);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);

    let since = compare_since(
        &workspace,
        &backstop,
        &records,
        &full.head,
        Some(&last_green),
    );
    let first_run = compare_since(&workspace, &backstop, &records, &full.head, None);

    assert_eq!(missing_in(&since), [lost]);
    assert_eq!(missing_in(&first_run), Vec::<String>::new());
}

/// With `just merge`'s records gone, nothing can say what the merges since the
/// last green run earned, and no green run says so for any merge at all. With
/// nothing merged since the last green run, nothing rests on them.
#[rstest::rstest]
#[case::merges_since_the_last_green_run("before", true)]
#[case::no_green_run_yet("none", true)]
#[case::nothing_merged_since("head", false)]
fn a_records_folder_that_is_gone_is_missing(#[case] since: &str, #[case] is_missing: bool) {
    let (workspace, _folder, records) = gated_repository(&[]);
    let before = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let change = change_from(&workspace, &before, "a-change");
    workspace.git(&["switch", "--quiet", "--create", "trunk", &before]);
    let head = merged_saying(&workspace, &change, QUICK_GATE_MERGE);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);
    let gone = records.with_file_name("no-such-folder");
    let since = match since {
        "before" => Some(before.as_str()),
        "head" => Some(head.as_str()),
        _ => None,
    };

    let compared = compare_since(&workspace, &backstop, &gone, &full.head, since);

    let expected: &[&str] = if is_missing { &[""] } else { &[] };
    assert_eq!(missing_in(&compared), expected);
}

/// A merged head whose record cannot be read may have counted earned passes, so
/// the comparison says so instead of dropping it, and the backstop counts it as
/// a miss. An unmerged head's is only logged, as before.
#[test]
fn a_merged_head_whose_record_cannot_be_read_is_listed() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let before = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write("docs/a.md", b"# A\n");
    commit_all(&workspace, "Change A");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["switch", "--quiet", "--create", "trunk", &before]);
    merged(&workspace, &head);
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(format!("{head}.tsv")), "not a record\n").unwrap();
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &[]);

    let compared = compare_since(&workspace, &backstop, &records, &full.head, Some(&before));

    assert_eq!(compared.code, 0, "{}", compared.stderr);
    let found = found_in(&compared);
    assert!(
        found
            .iter()
            .any(|found| found["kind"] == "unreadable" && found["run"] == head.as_str()),
        "{}",
        compared.stdout
    );
}

/// Records every step its plan runs as `ci/pre-merge.sh` does, green but
/// for `red`.
fn record_plan(workspace: &Workspace, records: &Path, plan: &Plan, red: &[&str]) {
    for step in plan.steps.keys().map(String::as_str) {
        if action(plan, step).0 == "reuse" {
            continue;
        }
        let status = if red.contains(&step) { "fail" } else { "pass" };
        record(workspace, records, &plan.head, step, status);
    }
    close_run(workspace, records, &plan.head);
}

/// A full green gate run on HEAD, then a change that reaches the Python
/// client, and the incremental run on it, green: their heads.
fn green_runs(workspace: &Workspace, records: &Path) -> (String, String) {
    let first = plan(workspace, records);
    record_plan(workspace, records, &first, &[]);
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
        b"\"\"\"Changed.\"\"\"\n",
    );
    commit_all(workspace, "Change the Python client");
    let second = plan(workspace, records);
    assert_eq!(action(&second, "perf").0, "reuse", "{}", second.why["perf"]);
    record_plan(workspace, records, &second, &[]);
    (first.head, second.head)
}

/// Compares the full run on `full`, recorded in `records`, with the runs in
/// `runs`.
fn compare(workspace: &Workspace, records: &Path, runs: &Path, full: &str) -> Outcome {
    compare_since(workspace, records, runs, full, None)
}

/// As [`compare`], since the backstop's last green run on `since`.
fn compare_since(
    workspace: &Workspace,
    records: &Path,
    runs: &Path,
    full: &str,
    since: Option<&str>,
) -> Outcome {
    let records = records.to_string_lossy();
    let runs = runs.to_string_lossy();
    let mut command = vec![
        "gate",
        "compare",
        "--records",
        &records,
        "--runs",
        &runs,
        "--full",
        full,
    ];
    if let Some(since) = since {
        command.extend(["--since", since]);
    }
    workspace.xtask(&command)
}

/// The backstop (ADR 0135; the test-gate audit's option 7): a full run, in
/// its own worktree's records, on a commit whose tree an incremental run of
/// `just merge` gated finds each result that run reused and the full run
/// found red, a selection miss; a red step run per member is only a
/// suspect, since the members the incremental run reran may hold the red.
#[test]
fn a_full_run_finds_each_reused_result_it_finds_red() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let (first, second) = green_runs(&workspace, &records);
    // The merge of the gated head: a commit with its tree.
    workspace.git(&["commit", "--quiet", "--allow-empty", "--message", "Merge"]);
    let backstop = records.with_file_name("backstop-runs");
    let full = plan_with(&workspace, &backstop, "CI=", &["--full"]);
    record_plan(&workspace, &backstop, &full, &["perf", "pre-merge"]);

    let compared = compare(&workspace, &backstop, &records, &full.head);

    assert_eq!(compared.code, 0, "{}", compared.stderr);
    let found: Vec<serde_json::Value> = serde_json::from_str(&compared.stdout).unwrap();
    let base = workspace.git(&["rev-parse", "origin/main"]);
    let base = base.trim();
    assert!(
        found.contains(&serde_json::json!({
            "kind": "miss", "unit": "perf", "step": "perf", "member": null,
            "run": second, "origin": first, "base": base,
        })),
        "{}",
        compared.stdout
    );
    assert!(
        found.contains(&serde_json::json!({
            "kind": "suspect", "unit": "pre-merge:goodfetch-engine", "step": "pre-merge",
            "member": "goodfetch-engine", "run": second, "origin": first, "base": base,
        })),
        "{}",
        compared.stdout
    );
    assert!(
        !found.iter().any(|result| result["step"] == "tlc"),
        "{}",
        compared.stdout
    );
}

/// A run that reused something is not a full run to compare with.
#[test]
fn only_a_full_run_is_compared() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let (_, second) = green_runs(&workspace, &records);

    let compared = compare(&workspace, &records, &records, &second);

    assert_eq!(compared.code, 1, "{}", compared.stdout);
    assert!(
        compared.stderr.contains("is not a full run"),
        "{}",
        compared.stderr
    );
}

/// After a `t2-integration` circuit-breaker halt (`--halted`), every crate
/// that completed passing in the collected JUnit XML persists its HMAC-signed
/// green record and is reused on the next gate plan, while failing and unrun
/// crates stay red and are rerun (#4202).
#[test]
fn halted_circuit_breaker_persists_completed_green_crates_and_reuses_them() {
    let (workspace, folder, records) = gated_repository(&[]);
    let first = plan(&workspace, &records);

    // Partial JUnit collected before the circuit breaker halted:
    // `goodfetch-frontier` passed in full, `goodfetch-engine` failed, and
    // `goodfetch-sink-s3` did not run before the halt.
    let junit_path = folder.path().join("t2-junit/chunk-1.xml");
    std::fs::create_dir_all(junit_path.parent().unwrap()).unwrap();
    std::fs::write(
        &junit_path,
        nextest_junit(
            &[
                ("goodfetch-frontier::it", "frontier_ok", true),
                ("goodfetch-engine::it", "engine_boom", false),
            ],
            true,
        ),
    )
    .unwrap();

    record_with(
        &workspace,
        &records,
        &first.head,
        "pre-merge",
        &["--junit", junit_path.to_str().unwrap(), "--halted"],
    );
    close_run(&workspace, &records, &first.head);

    // Next plan on the same tree must reuse `goodfetch-frontier` (completed
    // green before halt) and rerun `goodfetch-engine` (failed) and
    // `goodfetch-sink-s3` (unrun before halt).
    let second = plan(&workspace, &records);
    let rerun = members(&second, "pre-merge");
    assert_eq!(
        action(&second, "pre-merge").0,
        "part",
        "{}",
        second.why["pre-merge"]
    );
    assert!(
        !rerun.contains("goodfetch-frontier"),
        "completed green crate must be reused: {rerun:?}"
    );
    assert!(
        rerun.contains("goodfetch-engine") && rerun.contains("goodfetch-sink-s3"),
        "failing and unrun crates must be rerun: {rerun:?}"
    );
}

/// Host fingerprint digest table (`M3`, #4319): persisted host metadata stores
/// only `(input_name, sha256_digest)` pairs without raw env values, planner
/// stderr names the exact differing input keys when passing over another host
/// fingerprint, and older records lacking stored digest tables degrade cleanly.
#[test]
fn planner_persists_host_digests_without_raw_values_and_explains_differing_keys() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let secret_alpha = "fixture_sentinel_alpha_not_for_logs_111";
    let secret_beta = "fixture_sentinel_beta_not_for_logs_222";
    let env_alpha = format!("CI=1\nSENTINEL_TOKEN={secret_alpha}");
    let env_beta = format!("CI=1\nSENTINEL_TOKEN={secret_beta}");

    let first = plan_in(&workspace, &records, &env_alpha);
    record(&workspace, &records, &first.head, "perf", "pass");

    let hosts_dir = records.join("hosts");
    let host_files: Vec<PathBuf> = std::fs::read_dir(&hosts_dir)
        .expect("records/hosts directory persisted")
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(host_files.len(), 1, "{host_files:?}");
    let persisted = std::fs::read_to_string(&host_files[0]).unwrap();
    assert!(
        persisted.contains("env:SENTINEL_TOKEN\t") && persisted.contains("env:CI\t"),
        "expected env digest entries in:\n{persisted}"
    );
    assert!(
        !persisted.contains(secret_alpha),
        "raw secret leaked into persisted host digests:\n{persisted}"
    );

    workspace.write("docs/second.md", b"# Second\n");
    commit_all(&workspace, "Second commit on another host env");
    let second_outcome = planned(&workspace, &records, &env_beta, &[]);
    assert!(
        second_outcome.stderr.contains("env:SENTINEL_TOKEN"),
        "expected differing key env:SENTINEL_TOKEN in stderr:\n{}",
        second_outcome.stderr
    );
    assert!(
        !second_outcome.stderr.contains("env:CI")
            && !second_outcome.stderr.contains(secret_alpha)
            && !second_outcome.stderr.contains(secret_beta),
        "stderr leaked unchanged key or raw env value:\n{}",
        second_outcome.stderr
    );
    let second = parse(&second_outcome);
    record(&workspace, &records, &second.head, "perf", "pass");

    workspace.write("docs/third.md", b"# Third\n");
    commit_all(&workspace, "Third commit back on first host env");
    let third_outcome = planned(&workspace, &records, &env_alpha, &[]);
    assert!(
        third_outcome.stderr.contains("is passed over.")
            && third_outcome.stderr.contains("env:SENTINEL_TOKEN"),
        "expected passed-over log to name env:SENTINEL_TOKEN:\n{}",
        third_outcome.stderr
    );
    assert!(
        !third_outcome.stderr.contains(secret_alpha) && !third_outcome.stderr.contains(secret_beta),
        "raw secret leaked into passed-over stderr:\n{}",
        third_outcome.stderr
    );

    // Removing persisted digest tables (and third's own carried record) simulates
    // older records lacking M3 metadata when passing over `second`.
    let third = parse(&third_outcome);
    std::fs::remove_file(ledger_file(&records, &third.head, "tsv")).unwrap();
    std::fs::remove_dir_all(&hosts_dir).unwrap();
    let legacy_outcome = planned(&workspace, &records, &env_alpha, &[]);
    assert_eq!(legacy_outcome.code, 0, "{}", legacy_outcome.stderr);
    assert!(
        legacy_outcome.stderr.contains("is passed over."),
        "{}",
        legacy_outcome.stderr
    );
}

/// Per-`(head, host fingerprint)` gate ledger (`E3`, #4322): planning the same
/// commit under a second host fingerprint writes an independent ledger slot
/// without overwriting an earlier red record under the first host fingerprint,
/// re-planning under the first host reuses the same slot without orphaned
/// duplicates, and legacy `<head>.tsv` files coexist cleanly.
#[test]
fn planning_under_second_host_fingerprint_preserves_prior_red_record_on_same_head() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let env_a = "HOST_SLOT=alpha";
    let env_b = "HOST_SLOT=beta";

    // Plan and record red `lint` + green `perf` on (head, fp_a).
    let plan_a1 = plan_in(&workspace, &records, env_a);
    let head = plan_a1.head.clone();
    record(&workspace, &records, &head, "lint", "fail");
    record(&workspace, &records, &head, "perf", "pass");
    close_run(&workspace, &records, &head);
    let file_a = ledger_file(&records, &head, "tsv");
    let contents_a_before = std::fs::read_to_string(&file_a).unwrap();
    assert!(
        contents_a_before.contains("\nlint\tfail\t"),
        "{contents_a_before}"
    );

    // Plan the SAME head under a second host fingerprint fp_b.
    let plan_b = plan_in(&workspace, &records, env_b);
    assert_eq!(plan_b.head, head);
    let file_b = ledger_file(&records, &head, "tsv");
    assert_ne!(
        file_a, file_b,
        "second host fingerprint must use a distinct ledger slot"
    );
    // Earlier red record for (head, fp_a) must remain intact and readable!
    assert_eq!(
        std::fs::read_to_string(&file_a).unwrap(),
        contents_a_before,
        "planning under fp_b must not overwrite fp_a's red record"
    );

    // Re-planning the same head under fp_a reuses fp_a's slot (no orphan dupes),
    // keeps green `perf`, and reruns red `lint`.
    let plan_a2 = plan_in(&workspace, &records, env_a);
    assert_eq!(ledger_file(&records, &head, "tsv"), file_a);
    assert_eq!(action(&plan_a2, "perf").0, "reuse");
    assert_eq!(action(&plan_a2, "lint").0, "run");

    // Only two keyed `.tsv` slots exist for `head` (no orphaned duplicates).
    let tsv_count = std::fs::read_dir(&records)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "tsv"))
        .count();
    assert_eq!(tsv_count, 2, "expected exactly 2 keyed ledger slots");

    // Pre-existing legacy `<head>.tsv` on an ancestor coexists cleanly without crashing.
    let legacy_head = head.clone();
    workspace.write("docs/after-legacy.md", b"# After\n");
    commit_all(&workspace, "Child commit with legacy ancestor record");
    std::fs::write(records.join(format!("{legacy_head}.tsv")), "not valid\n").unwrap();
    let plan_with_legacy = planned(&workspace, &records, env_a, &[]);
    assert_eq!(plan_with_legacy.code, 0, "{}", plan_with_legacy.stderr);
}

/// Editing only the TypeScript SDK plans `t2-suite` to run the Rust crate
/// whose tests declare a `reads` edge to that SDK package, and removing the
/// edge causes `t2-suite` to reuse that crate instead (#4299).
#[test]
fn editing_only_typescript_sdk_plans_t2_suite_for_rust_crate_reading_it() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "crates/foxhound/goodfetch-frontier/Cargo.toml",
        br#"[package]
name = "goodfetch-frontier"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
goodfetch-engine = { path = "../../goodfetch-engine" }

[package.metadata.goodfetch]
reads = ["sdks/typescript/foxhound"]
"#,
    );
    commit_all(&workspace, "Declare TS SDK read edge");

    let first = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    record(&workspace, &records, &first.head, "t2-suite", "pass");
    close_run(&workspace, &records, &first.head);

    workspace.write(
        "sdks/typescript/foxhound/src/generated/types.ts",
        b"export type Changed = true;\n",
    );
    commit_all(&workspace, "Edit only the TypeScript SDK");

    let second = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(second.previous, first.head);
    assert_eq!(
        action(&second, "t2-suite").0,
        "part",
        "{}",
        second.why["t2-suite"]
    );
    let rerun = members(&second, "t2-suite");
    assert!(
        rerun.contains("goodfetch-frontier"),
        "t2-suite must run goodfetch-frontier when its read TS SDK changes: {rerun:?}"
    );
    assert!(
        !rerun.contains("goodfetch-engine"),
        "unrelated Rust crate must be reused: {rerun:?}"
    );

    // Without the read edge, editing only the TypeScript SDK reuses the crate.
    let (without_workspace, _without_folder, without_records) = gated_repository(&[]);
    let base = plan_with(
        &without_workspace,
        &without_records,
        "CI=",
        &["--form", "t2"],
    );
    record(
        &without_workspace,
        &without_records,
        &base.head,
        "t2-suite",
        "pass",
    );
    close_run(&without_workspace, &without_records, &base.head);
    without_workspace.write(
        "sdks/typescript/foxhound/src/generated/types.ts",
        b"export type Changed = true;\n",
    );
    commit_all(&without_workspace, "Edit only TS SDK without read edge");

    let without_second = plan_with(
        &without_workspace,
        &without_records,
        "CI=",
        &["--form", "t2"],
    );
    let without_rerun = members(&without_second, "t2-suite");
    assert!(
        !without_rerun.contains("goodfetch-frontier"),
        "removing the read edge must drop goodfetch-frontier from t2-suite: {without_rerun:?}"
    );
}

/// Regression for K1 & K9 (`E3`): when both legacy `<H>.tsv` (red) and keyed
/// `<H>--<tag>.tsv` (green) exist for the same host, `earlier::nearest` selects
/// the keyed slot and `gate verify` passes; also `gate plan` on a dirty tree
/// for Host B does not delete Host A's `.plan`, and `--host-tag` pins slot
/// selection explicitly.
#[test]
fn keyed_record_beats_legacy_and_dirty_plan_preserves_other_host_plan() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let env_a = "HOST_SLOT=alpha";
    let env_b = "HOST_SLOT=beta";

    let plan_a_out = planned(&workspace, &records, env_a, &["--form", "quick"]);
    let host_tag_a = plan_a_out
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("host.tag="))
        .expect("plan must emit host.tag=")
        .to_owned();
    let plan_a = parse(&plan_a_out);
    let head = plan_a.head.clone();

    // Dirty tree under Host B must NOT delete Host A's `.plan`.
    workspace.write("untracked-dirty.tmp", b"dirty\n");
    let dirty_b = planned(&workspace, &records, env_b, &["--form", "quick"]);
    assert!(dirty_b.stdout.contains("head=none"), "{}", dirty_b.stdout);
    let plan_file_a = records.join(format!("{head}--{host_tag_a}.plan"));
    assert!(
        plan_file_a.is_file(),
        "dirty plan on Host B must not remove Host A's plan {}",
        plan_file_a.display()
    );
    std::fs::remove_file(workspace.path().join("untracked-dirty.tmp")).unwrap();

    // Record green `lint` on Host A using explicit `--host-tag` even if `.active`
    // was overwritten by another host.
    let _plan_b = plan_in(&workspace, &records, env_b);
    let rec_str = records.to_string_lossy().into_owned();
    let rec_out = workspace.xtask(&[
        "gate",
        "record",
        "--records",
        &rec_str,
        "--by",
        "merge",
        "--head",
        &head,
        "--now",
        NOW,
        "--step",
        "lint",
        "--status",
        "pass",
        "--host-tag",
        &host_tag_a,
    ]);
    assert_eq!(rec_out.code, 0, "{}", rec_out.stderr);

    // Verify that `gate verify --host-tag` resolves Host A's keyed slot directly
    // (seeing Host A's green `lint`) even while Host B's slot is `.active`.
    let verify_a = workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        &rec_str,
        "--head",
        &head,
        "--form",
        "quick",
        "--host-tag",
        &host_tag_a,
    ]);
    // All quick steps except lint may be unrun, so verify reports missing steps rather than
    // failing on Host B's active slot; check lint is NOT listed as missing/failed!
    assert!(
        !verify_a.stderr.contains("lint"),
        "verify with explicit --host-tag must see Host A's green lint:\n{}",
        verify_a.stderr
    );
}

/// Regression for K4 (`E1`): `gate record` and `gate circuit-breaker` fail
/// closed on missing `--evidence-dir` manifests.
#[test]
fn evidence_dir_fails_closed_in_record_and_circuit_breaker() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let plan = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    let head = plan.head.clone();
    let rec_str = records.to_string_lossy().into_owned();

    let ev_root = tempfile::tempdir().unwrap();
    let missing_dir = ev_root.path().join("ev-missing");
    std::fs::create_dir_all(&missing_dir).unwrap();
    let missing_str = missing_dir.to_string_lossy().into_owned();

    let cb_missing = workspace.xtask(&[
        "gate",
        "circuit-breaker",
        "--min-free-gb",
        "0",
        "--free-disk-gb",
        "100",
        "--exit-status",
        "100",
        "--evidence-dir",
        &missing_str,
    ]);
    assert_ne!(
        cb_missing.code, 0,
        "circuit-breaker must fail closed on missing manifest"
    );

    let rec_missing = workspace.xtask(&[
        "gate",
        "record",
        "--records",
        &rec_str,
        "--by",
        "merge",
        "--head",
        &head,
        "--now",
        NOW,
        "--step",
        "t2-suite",
        "--status",
        "fail",
        "--evidence-dir",
        &missing_str,
    ]);
    assert_ne!(
        rec_missing.code, 0,
        "gate record must fail closed on missing manifest"
    );
}

/// Regression for K3 (`E1`): `gate record` ignores non-nextest XMLs in
/// manifests so Rust crate attribution succeeds, and `non_test_failures`
/// prevents green attribution.
#[test]
fn record_filters_non_nextest_xmls_and_blocks_non_test_failures() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let plan = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    let head = plan.head.clone();
    let rec_str = records.to_string_lossy().into_owned();
    let ev_root = tempfile::tempdir().unwrap();

    let mixed_dir = ev_root.path().join("ev-mixed");
    std::fs::create_dir_all(&mixed_dir).unwrap();
    std::fs::write(
        mixed_dir.join("nextest.xml"),
        nextest_junit(
            &[
                ("goodfetch-engine::it", "ok_test", true),
                ("goodfetch-frontier::it", "bad_test", false),
            ],
            true,
        ),
    )
    .unwrap();
    std::fs::write(
        mixed_dir.join("vitest.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="sdks/typescript/foxhound/tests/crawl.test.ts" tests="1" failures="0">
    <testcase classname="sdks/typescript/foxhound/tests/crawl.test.ts" name="ts_ok"/>
  </testsuite>
</testsuites>"#,
    )
    .unwrap();
    std::fs::write(
        mixed_dir.join("manifest.json"),
        r#"{"schema_version":1,"invocation_id":"001-mixed","step":"t2-suite","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]}],"non_test_failures":[]}"#,
    )
    .unwrap();
    let mixed_str = mixed_dir.to_string_lossy().into_owned();
    let rec_mixed = workspace.xtask(&[
        "gate",
        "record",
        "--records",
        &rec_str,
        "--by",
        "merge",
        "--head",
        &head,
        "--now",
        NOW,
        "--step",
        "t2-suite",
        "--status",
        "fail",
        "--evidence-dir",
        &mixed_str,
    ]);
    assert_eq!(rec_mixed.code, 0, "{}", rec_mixed.stderr);
    let ledger = std::fs::read_to_string(ledger_file(&records, &head, "tsv")).unwrap();
    assert!(
        ledger.contains("t2-suite:goodfetch-engine\tpass\t"),
        "non-nextest XML must not poison nextest green attribution:\n{ledger}"
    );
    assert!(
        ledger.contains("t2-suite:goodfetch-frontier\tfail\t"),
        "failing crate must remain red:\n{ledger}"
    );

    let ntf_dir = ev_root.path().join("ev-ntf");
    std::fs::create_dir_all(&ntf_dir).unwrap();
    std::fs::copy(mixed_dir.join("nextest.xml"), ntf_dir.join("nextest.xml")).unwrap();
    std::fs::write(
        ntf_dir.join("manifest.json"),
        r#"{"schema_version":1,"invocation_id":"002-ntf","step":"t2-suite","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]}],"non_test_failures":["docs-samples-check:1"]}"#,
    )
    .unwrap();
    let ntf_str = ntf_dir.to_string_lossy().into_owned();
    let rec_ntf = workspace.xtask(&[
        "gate",
        "record",
        "--records",
        &rec_str,
        "--by",
        "merge",
        "--head",
        &head,
        "--now",
        NOW,
        "--step",
        "t2-suite",
        "--status",
        "fail",
        "--evidence-dir",
        &ntf_str,
    ]);
    assert_eq!(rec_ntf.code, 0, "{}", rec_ntf.stderr);
    let ledger_after = std::fs::read_to_string(ledger_file(&records, &head, "tsv")).unwrap();
    let last_engine = ledger_after
        .lines()
        .rfind(|l| l.starts_with("t2-suite:goodfetch-engine\t"))
        .unwrap();
    assert!(
        last_engine.contains("\tfail\t"),
        "non_test_failures must block green attribution: {last_engine}"
    );
}

#[cfg(unix)]
fn record_green_t2_and_close(workspace: &Workspace, records: &Path, planned: &Plan) {
    const T2_STEPS: [&str; 15] = [
        "dco",
        "commit-messages",
        "floor-guard",
        "commit-leaks",
        "audit",
        "notices",
        "cross-compile",
        "lint",
        "counts-fast",
        "tlc",
        "miri",
        "loom",
        "simulation",
        "t2-suite",
        "smoke-journeys",
    ];
    for step in T2_STEPS {
        if matches!(action(planned, step).0, "run" | "part") {
            record(workspace, records, &planned.head, step, "pass");
        }
    }
    close_run(workspace, records, &planned.head);
}

/// `R6` (#4348): under `Form::T2`, editing `ci/egress/endpoints.toml` reruns
/// `lint` and `t2-suite:xtask` only (reusing unrelated Rust crates, non-Rust
/// packages, formal checks, and perf/counts-fast), editing
/// `ci/deslop-please.allow` reuses `t2-suite` in full (all crates and non-Rust
/// packages) and unrelated steps, and adding a literal-reader test in another
/// crate immediately widens `t2-suite` to that crate.
#[cfg(unix)]
#[test]
fn r6_narrowed_policy_files_in_t2_and_literal_reader_widening() {
    const REUSED_T2: [&str; 7] = [
        "cross-compile",
        "counts-fast",
        "smoke-journeys",
        "tlc",
        "miri",
        "loom",
        "simulation",
    ];
    let (workspace, _folder, records) = gated_repository(&[]);
    crate::gate_hardening::install_empty_js_listing_stubs(&workspace);
    add_xtask(&workspace, &records);
    workspace.write("ci/egress/endpoints.toml", b"# endpoints v1\n");
    workspace.write("ci/deslop-please.allow", b"# allow v1\n");
    commit_all(&workspace, "Add policy files");

    let first = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    record_green_t2_and_close(&workspace, &records, &first);

    workspace.write("ci/egress/endpoints.toml", b"# endpoints v2\n");
    commit_all(&workspace, "Update egress endpoints catalog");
    let after_egress = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(action(&after_egress, "lint").0, "run");
    assert_eq!(action(&after_egress, "t2-suite").0, "part");
    assert_eq!(
        members(&after_egress, "t2-suite"),
        BTreeSet::from(["xtask".to_owned()])
    );
    for reused in REUSED_T2 {
        assert_eq!(action(&after_egress, reused).0, "reuse", "{reused}");
    }
    record_green_t2_and_close(&workspace, &records, &after_egress);

    workspace.write("ci/deslop-please.allow", b"# allow v2\n");
    commit_all(&workspace, "Shrink deslop-please allowlist");
    let after_allow = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    for always in ["dco", "commit-messages", "floor-guard", "commit-leaks"] {
        assert_eq!(action(&after_allow, always).0, "run", "{always}");
    }
    assert_eq!(action(&after_allow, "t2-suite").0, "reuse");
    for reused in REUSED_T2 {
        assert_eq!(action(&after_allow, reused).0, "reuse", "{reused}");
    }

    workspace.write(
        "crates/goodfetch-engine/tests/reads_allow.rs",
        b"const ALLOW: &str = \"ci/deslop-please.allow\";\n",
    );
    commit_all(&workspace, "Add test reading deslop-please.allow");
    let with_reader = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    record_green_t2_and_close(&workspace, &records, &with_reader);

    workspace.write("ci/deslop-please.allow", b"# allow v3\n");
    commit_all(&workspace, "Shrink deslop-please allowlist again");
    let after_widened = plan_with(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(action(&after_widened, "t2-suite").0, "part");
    assert!(members(&after_widened, "t2-suite").contains("goodfetch-engine"));
}

#[cfg(unix)]
fn write_stand_in_git_wrapper(
    bin_dir: &Path,
    changed_path: &str,
    fake_base: &str,
    fake_head: &str,
    fake_base_tree: &str,
) {
    let real_git = std::process::Command::new("which")
        .arg("git")
        .output()
        .expect("locate real git");
    assert!(real_git.status.success(), "git must be on PATH");
    let real_git = String::from_utf8(real_git.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
real_git={real_git:?}
changed_path={changed_path:?}
base={fake_base:?}
head={fake_head:?}
base_tree={fake_base_tree:?}
case "${{1:-}}" in
  status) exit 0 ;;
  rev-parse)
    arg="${{*: -1}}"
    case "$arg" in
      HEAD|'HEAD^{{commit}}'|"$head"|"$head"'^{{commit}}') printf '%s\n' "$head"; exit 0 ;;
      "$base"|"$base"'^{{commit}}') printf '%s\n' "$base"; exit 0 ;;
      'HEAD^{{tree}}'|"$head"'^{{tree}}') exec "$real_git" rev-parse --verify 'HEAD^{{tree}}' ;;
      "$base"'^{{tree}}') printf '%s\n' "$base_tree"; exit 0 ;;
    esac
    ;;
  merge-base)
    if [[ "${{2:-}}" == "--is-ancestor" ]]; then exit 0; fi
    printf '%s\n' "$base"; exit 0 ;;
  diff) printf '%s\0' "$changed_path"; exit 0 ;;
  show) path="${{2#*:}}"; exec "$real_git" show "HEAD:$path" ;;
esac
exec "$real_git" "$@"
"#
    );
    write_executable(&bin_dir.join("git"), &script);
}

#[cfg(unix)]
fn write_real_workspace_dep_info(repo_root: &Path, target_dir: &Path) {
    let meta = goodfetch_test_support::child_cargo::command("cargo")
        .current_dir(repo_root)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .expect("run cargo metadata");
    assert!(meta.status.success(), "cargo metadata must succeed");
    let json: serde_json::Value = serde_json::from_slice(&meta.stdout).unwrap();
    let deps = target_dir.join("debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    for (pkg_idx, pkg) in json["packages"].as_array().unwrap().iter().enumerate() {
        for (tgt_idx, target) in pkg["targets"].as_array().unwrap().iter().enumerate() {
            let src_path = target["src_path"].as_str().unwrap();
            let name = target["name"].as_str().unwrap();
            let file = deps.join(format!("{}-{pkg_idx}_{tgt_idx}.d", name.replace('-', "_")));
            std::fs::write(&file, format!("{}: {src_path}\n", file.display())).unwrap();
        }
    }
}

/// Runs `xtask gate plan --dry-run` against the real Goodfetch workspace with a
/// stand-in `git` wrapper that synthesizes a single changed file since a green
/// ancestor, exercising real `cargo -Z unstable-options --unit-graph` parity
/// checks (`SC1`, spec `#4360`) without mutating the repository or running
/// subprocesses inside `-P quick`.
#[cfg(unix)]
fn plan_real_workspace_with_changed_path(changed_path: &str) -> Outcome {
    const FAKE_BASE: &str = "1111111111111111111111111111111111111111";
    const FAKE_HEAD: &str = "2222222222222222222222222222222222222222";
    const FAKE_BASE_TREE: &str = "3333333333333333333333333333333333333333";

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask manifest dir has repo root parent");
    let temp = tempfile::tempdir().unwrap();
    let records_dir = temp.path().join("records");
    let target_dir = temp.path().join("target");
    let bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&records_dir).unwrap();
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_real_workspace_dep_info(repo_root, &target_dir);
    write_stand_in_git_wrapper(&bin_dir, changed_path, FAKE_BASE, FAKE_HEAD, FAKE_BASE_TREE);

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&orig_path));
    let joined_path = std::env::join_paths(paths).unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .env("PATH", joined_path)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTFLAGS")
        .env_remove("RUSTDOCFLAGS")
        .env_remove("CARGO_UNSTABLE_BUILD_STD")
        .env("CARGO_TARGET_DIR", &target_dir)
        .env("GOODFETCH_GATE_RUNTIME_LISTING_CACHE", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "gate",
            "plan",
            "--form",
            "t2",
            "--dry-run",
            "--assume-green",
            FAKE_BASE,
            "--records",
            records_dir.to_str().unwrap(),
            "--now",
            NOW,
            "--target-dir",
            target_dir.to_str().unwrap(),
            "--environment",
            "CI=",
        ])
        .output()
        .expect("run xtask gate plan");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[cfg(unix)]
fn plan_kv(stdout: &str) -> BTreeMap<&str, &str> {
    stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect()
}

/// SC1 (`#4360`): touching leaf crate `goodfetch-bench` exercises `cross-compile`
/// (`test --no-run`, host `check --all-targets`, musl, Windows) and `lint`
/// (`clippy --all-targets --all-features`) unit-graph parity on the real workspace,
/// narrowing or failing closed cleanly with a `Gate (SC1)` diagnostic.
#[cfg(unix)]
#[test]
fn unit_graph_parity_resolves_leaf_crate_cross_compile_and_lint() {
    let outcome = plan_real_workspace_with_changed_path("goodfetch-bench/src/lib.rs");
    assert_eq!(outcome.code, 0, "stderr:\n{}", outcome.stderr);
    let kv = plan_kv(&outcome.stdout);
    if let Some(&packages) = kv.get("cross-compile.scope.packages") {
        assert_eq!(packages, "goodfetch-bench");
        assert_eq!(
            kv.get("cross-compile.scope.skip_benches_examples").copied(),
            Some("true")
        );
    } else {
        assert!(
            outcome
                .stderr
                .contains("Gate (SC1): cross-compile fails closed to --workspace"),
            "expected SC1 fail-closed diagnostic when cross-compile does not narrow:\n{}",
            outcome.stderr
        );
    }
    assert_eq!(
        kv.get("lint.scope.skip_clippy_excluded").copied(),
        Some("true")
    );
    assert_eq!(kv.get("lint.scope.skip_codegen").copied(), Some("true"));
    assert_eq!(kv.get("lint.scope.skip_compat").copied(), Some("true"));
    assert!(
        matches!(
            kv.get("lint.scope.clippy_mode").copied(),
            Some("crates" | "workspace")
        ),
        "expected lint clippy scope to resolve cleanly:\n{}",
        outcome.stdout
    );
}

/// SC1 (`#4360`): touching `goodfetch-crawl` narrows Clippy to the affected
/// crates and Foxhound's build helper, with dynamic workspace-member feature
/// unification (`goodfetch-collie/*`), and verifies all four `cross-compile`
/// probes (narrowing or failing closed cleanly with a `Gate (SC1)` diagnostic).
#[cfg(unix)]
#[test]
fn unit_graph_parity_narrows_goodfetch_crawl_closure_with_workspace_features() {
    const CRAWL_CLOSURE: &str = "goodfetch-bench goodfetch-build-info goodfetch-crawl goodfetch-foxhound goodfetch-foxhound-compile-fail goodfetch-partitioned-crawl";
    let outcome =
        plan_real_workspace_with_changed_path("crates/foxhound/goodfetch-crawl/src/lib.rs");
    assert_eq!(outcome.code, 0, "stderr:\n{}", outcome.stderr);
    let kv = plan_kv(&outcome.stdout);
    assert_eq!(
        kv.get("lint.scope.clippy_mode").copied(),
        Some("crates"),
        "expected lint clippy to narrow on goodfetch-crawl closure:\nstdout:\n{}\nstderr:\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(
        kv.get("lint.scope.clippy_crates").copied(),
        Some(CRAWL_CLOSURE)
    );
    if let Some(&features) = kv.get("lint.scope.clippy_features")
        && features != "-"
    {
        assert!(
            features
                .split_whitespace()
                .all(|f| f.starts_with("goodfetch-collie/")),
            "expected only workspace-member extra features, got `{features}`"
        );
    }
    if let Some(&packages) = kv.get("cross-compile.scope.packages") {
        assert_eq!(packages, CRAWL_CLOSURE);
    } else {
        assert!(
            outcome
                .stderr
                .contains("Gate (SC1): cross-compile fails closed to --workspace"),
            "expected SC1 fail-closed diagnostic when cross-compile does not narrow:\n{}",
            outcome.stderr
        );
    }
}

/// SC1 (`#4360`): touching `xtask` fails closed to `--workspace` in both
/// `cross-compile` and `lint` (never narrowing to `-p xtask` alone).
#[cfg(unix)]
#[test]
fn unit_graph_parity_fails_closed_for_xtask() {
    let outcome = plan_real_workspace_with_changed_path("xtask/src/main.rs");
    assert_eq!(outcome.code, 0, "stderr:\n{}", outcome.stderr);
    let kv = plan_kv(&outcome.stdout);
    assert!(
        !kv.contains_key("cross-compile.scope.packages"),
        "xtask change must fail closed to --workspace for cross-compile:\n{}",
        outcome.stdout
    );
    assert!(
        matches!(
            kv.get("lint.scope.clippy_mode").copied(),
            None | Some("workspace")
        ),
        "xtask change must fail closed to --workspace for lint:\n{}",
        outcome.stdout
    );
}
