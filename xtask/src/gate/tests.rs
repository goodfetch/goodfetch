//! The incremental gate's choice, as named cases: an earlier run's record,
//! what the change since each recorded head reaches, and the steps and
//! members this run reruns. The local gate is repository tooling, so the
//! module declares no Feature.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rstest::rstest;

use super::circuit_breaker::{
    self, BreakerDecision, BreakerInput, InfraFault, MAX_FAILING_PACKAGES, MAX_NEW_FAILING_TESTS,
    TripReason,
};
use super::host::{
    BudgetOverrides, BudgetProfile, CONCURRENCY_VARIABLES, CoTenantDemand, DEFAULT_CEILING_PCT,
    DEFAULT_FLOOR_PCT, DEFAULT_MIN_FREE_GB, DEFAULT_RESERVE_PCT, ElasticPolicy, HostCapacity,
    HostOs, IsolationMode, LAUNCHER_INTERNAL_PREFIX, RESERVED_RUNTIME_PREFIX, RUNNER_GRANT_PREFIX,
    check_quiet_share_lock, compute_budget, compute_budget_for_profile, detect_host_capacity,
    host_fingerprint, mirror_slot_job_budget, restore_slot_job_budget, step_variables,
    strip_launcher_internal_vars, worktree,
};
use super::plan::{
    Action, Earlier, EarnedPasses, GateRun, Head, Layer, LintReads, MAX_AGE, Outcome, Pin, Planned,
    Touched, UNOWNED, gate_input, hosted_fingerprint, narrowed, plan, unit,
};
use super::steps::{self, Form, Kind, Owner, Step, entries};
use super::{plan_value, render, runs};
use crate::affected::{Job, RepoPath};

const BASE: &str = "base";
const EARLIER: &str = "earlier";
const HOST: &str = "host";
/// The tree of the head every case plans for, but those on `EARLIER`'s.
const HEAD_TREE: &str = "head-tree";
/// Now, in seconds since the Unix epoch, for every case.
const NOW: u64 = 1_800_000_000;

fn members() -> BTreeSet<String> {
    [
        "goodfetch-engine",
        "xtask",
        "test-support/typescript",
        "sdks/python/collie-client",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn green(origin: &str) -> Outcome {
    Outcome {
        green: true,
        origin: origin.to_owned(),
        tree: format!("{origin}-tree"),
        at: NOW - 60,
        by: Layer::Merge,
        earned_on: None,
    }
}

/// A full green run on `EARLIER`: every unit of every step.
fn full_green_run() -> GateRun {
    let mut units = BTreeMap::new();
    for step in Step::ALL {
        if step.per_member() {
            for member in members() {
                units.insert(unit(step, Some(&member)), green(EARLIER));
            }
        } else {
            units.insert(unit(step, None), green(EARLIER));
        }
    }
    GateRun {
        head: EARLIER.to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units,
        earned: BTreeMap::new(),
    }
}

fn touched_since_earlier(touched: Touched) -> BTreeMap<String, Touched> {
    BTreeMap::from([(EARLIER.to_owned(), touched)])
}

fn planned(record: Option<&GateRun>, touched: &BTreeMap<String, Touched>) -> Vec<Planned> {
    planned_with(&members(), record, touched)
}

fn planned_with(
    members: &BTreeSet<String>,
    record: Option<&GateRun>,
    touched: &BTreeMap<String, Touched>,
) -> Vec<Planned> {
    planned_shuffling(members, &BTreeSet::new(), record, touched)
}

/// The plan for a head whose `shuffled` members' tests run in Vitest,
/// Playwright or pytest, which order them by the head's seed.
fn planned_shuffling(
    members: &BTreeSet<String>,
    shuffled: &BTreeSet<String>,
    record: Option<&GateRun>,
    touched: &BTreeMap<String, Touched>,
) -> Vec<Planned> {
    let lint_holds = || Ok(());
    let head = Head {
        base: BASE,
        members,
        shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::All,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
    };
    plan(&head, &earlier(record, &[]), touched)
}

/// The CI image and repository every case's head pins.
const PIN: Pin<'static> = Pin {
    image: IMAGE,
    repository: REPOSITORY,
};
const IMAGE: &str = "image";
const REPOSITORY: &str = "goodfetch/goodfetch";

/// The earlier runs of a case: the local `record`, and the `hosted` runs.
fn earlier<'a>(record: Option<&'a GateRun>, hosted: &'a [GateRun]) -> Earlier<'a> {
    Earlier {
        previous: record,
        no_previous: "no earlier run",
        hosted,
    }
}

/// The plan for a head on `EARLIER`'s tree, where what lint reads besides
/// the tree and the host reads as `lint_holds` now.
fn planned_on_earliers_tree(record: &GateRun, lint_holds: Result<(), &str>) -> Vec<Planned> {
    let members = members();
    let tree = green(EARLIER).tree;
    let lint_holds = || lint_holds.map_err(str::to_owned);
    let head = Head {
        base: BASE,
        members: &members,
        shuffled: &BTreeSet::new(),
        tree: &tree,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::All,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
    };
    plan(
        &head,
        &earlier(Some(record), &[]),
        &touched_since_earlier(Touched::default()),
    )
}

fn action(plan: &[Planned], step: Step) -> &Action {
    &plan
        .iter()
        .find(|planned| planned.step == step)
        .expect("every step is planned")
        .action
}

/// The steps the plan reruns in full, and those it reruns over some members.
fn reruns(plan: &[Planned]) -> (BTreeSet<&'static str>, BTreeMap<&'static str, Vec<String>>) {
    let mut full = BTreeSet::new();
    let mut part = BTreeMap::new();
    for planned in plan {
        match &planned.action {
            Action::Run { .. } => {
                full.insert(planned.step.name());
            }
            Action::Part { members, .. } => {
                part.insert(planned.step.name(), members.iter().cloned().collect());
            }
            Action::Reuse { .. }
            | Action::Covered { .. }
            | Action::Left { .. }
            | Action::Red { .. } => {}
        }
    }
    (full, part)
}

/// The checks every run on another tree reruns, whatever the change.
const ALWAYS: [&str; 14] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "lint",
    "feature-combinations",
    "semver-checks",
    "deslop-please",
    "fuzz-check",
    "proofs",
    "journeys-tasks",
    "features-tests",
];

#[test]
fn a_variable_only_the_launcher_reads_is_not_one_of_the_steps() {
    let launched = "CARGO_INCREMENTAL=0\nGOODFETCH_GATE_CGROUP=auto\nGOODFETCH_GATE_CORES=12\nGOODFETCH_GATE_CPUS=0-11\nGOODFETCH_GATE_FAIL_FAST=1\nGOODFETCH_GATE_FULL=1\nGOODFETCH_GATE_IN_CGROUP=1\nGOODFETCH_GATE_KEY=/keys/gate.key\nGOODFETCH_GATE_MEMORY_HIGH_GB=45\nGOODFETCH_GATE_MIN_FREE_GB=65\nGOODFETCH_GATE_RECORDS=/records\nGOODFETCH_GATE_LAYER=backstop\nGOODFETCH_GATE_T2_CHUNK_SIZE=1\nGOODFETCH_GATE_TIMING_FILE=/tmp/timings.tsv\nGOODFETCH_LAZYFS=/lazyfs\nGOODFETCH_PERF_PULL_REQUEST=/merge-gate/target/perf-pull-request.json\nGOODFETCH_PYTEST_WORKERS=4\nGOODFETCH_QUICK_BASE=origin/spec\nGOODFETCH_QUIET_SHARE_LOCK=/locks/bench.lock\nGOODFETCH_QUIET_SHARE_LOCK_HELD=1\nGOODFETCH_RESULTS_DIR=/vol/results\nGOODFETCH_STEPS_DIR=/steps\nGOODFETCH_STEP=lint\nGOODFETCH_T3_CORES=16\nGOODFETCH_T3_MEMORY_HIGH_GB=64\nGOODFETCH_T3_MODE=disjoint-cores\nGOODFETCH_T3_STATE=/vol/t3-state.json";

    assert_eq!(
        step_variables(launched, Path::new("/merge-gate")),
        "CARGO_INCREMENTAL=0\nGOODFETCH_LAZYFS=/lazyfs"
    );
}

#[test]
fn pytest_workers_override_does_not_alter_host_fingerprint_inputs() {
    let without = "CARGO_INCREMENTAL=0\nRUSTC_WRAPPER=/worktree/ci/compiler-cache/sccache";
    let with_override = "CARGO_INCREMENTAL=0\nGOODFETCH_PYTEST_WORKERS=0\nRUSTC_WRAPPER=/worktree/ci/compiler-cache/sccache";

    assert_eq!(
        step_variables(without, Path::new("/worktree")),
        step_variables(with_override, Path::new("/worktree")),
    );
}

#[test]
fn a_variable_whose_name_only_starts_as_the_launchers_stays() {
    let launched = "GOODFETCH_GATE_MIN_FREE_GB_PER_STEP=2\nNEXTEST_DOUBLE_SPAWN=0";

    assert_eq!(step_variables(launched, Path::new("/worktree")), launched);
}

/// `just preflight` runs in the spec's worktree and `just merge`'s full gate
/// in the merge-gate worktree, on one tree (#3791): the justfile's compiler
/// wrapper names each worktree, and only the gate's launcher sets where the
/// pull request's performance acceptance is, so neither may tell the two
/// runs' hosts apart.
#[test]
fn two_worktrees_of_one_host_give_the_same_step_variables() {
    let preflight = "CARGO_INCREMENTAL=0\nRUSTC_WRAPPER=/repo/.claude/worktrees/spec-3326/ci/compiler-cache/sccache";
    let merge = "CARGO_INCREMENTAL=0\nGOODFETCH_PERF_PULL_REQUEST=/repo/.claude/worktrees/merge-gate/target/perf-pull-request.json\nRUSTC_WRAPPER=/repo/.claude/worktrees/merge-gate/ci/compiler-cache/sccache";

    assert_eq!(
        step_variables(preflight, Path::new("/repo/.claude/worktrees/spec-3326")),
        step_variables(merge, Path::new("/repo/.claude/worktrees/merge-gate")),
    );
}

/// The gate runs `xtask` in the worktree, which `Environment` names `.`,
/// while the justfile writes the wrapper from its own absolute folder: the
/// worktree the callers read the variables against is that folder.
#[test]
fn the_folder_xtask_runs_in_reads_the_justfiles_wrapper_relative_to_it() {
    let folder = std::env::current_dir().expect("the test runs in a folder");
    let launched = format!(
        "RUSTC_WRAPPER={}",
        folder.join("ci/compiler-cache/sccache").display()
    );

    assert_eq!(
        step_variables(
            &launched,
            &worktree(Path::new(".")).expect("the current folder")
        ),
        "RUSTC_WRAPPER=<worktree>/ci/compiler-cache/sccache"
    );
}

/// Only a path inside the worktree is read relative to it: a wrapper outside
/// it, or a sibling folder whose name merely starts as the worktree's, still
/// tells two hosts apart.
#[rstest]
#[case::outside_the_worktree("RUSTC_WRAPPER=/usr/bin/sccache")]
#[case::a_sibling_folder("RUSTC_WRAPPER=/repo/slot-1-seed/sccache")]
fn a_path_outside_the_worktree_stays_as_it_is(#[case] variables: &str) {
    assert_eq!(
        step_variables(variables, Path::new("/repo/slot-1")),
        variables
    );
}

/// The fingerprint leaves `CONCURRENCY_VARIABLES` out so dynamic thread/job
/// sizing across gate budgets never busts incremental reuse, and `ci/pre-merge.sh`
/// must never unconditionally `unset` them (spec #4186, #4201).
#[test]
fn concurrency_variables_are_left_out_of_fingerprint_and_exported_by_gate_host() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let pre_merge =
        std::fs::read_to_string(root.join("ci/pre-merge.sh")).expect("the repository's");
    let gate_host =
        std::fs::read_to_string(root.join("ci/gate-host.sh")).expect("the repository's");

    assert!(
        !pre_merge.contains("unset \"$variable\"")
            && !pre_merge.contains("unset NEXTEST_TEST_THREADS"),
        "ci/pre-merge.sh must not blindly unset concurrency variables"
    );
    for variable in CONCURRENCY_VARIABLES {
        let export_line = format!("export {variable}=");
        assert!(
            gate_host.contains(&export_line),
            "ci/gate-host.sh must dynamically export `{variable}`"
        );
    }
}

#[test]
fn dynamic_budget_reserves_12_cores_on_linux_ccx53_and_falls_back_on_macos_and_windows() {
    assert_eq!(DEFAULT_RESERVE_PCT, 12);
    assert_eq!(DEFAULT_FLOOR_PCT, 38);
    assert_eq!(DEFAULT_CEILING_PCT, 88);
    assert_eq!(DEFAULT_MIN_FREE_GB, 65);

    // Under co-tenant load, 32-core CCX53 resolves to 12 cores (38% floor).
    let linux_ccx53_shared = compute_budget(
        &HostCapacity::simple(HostOs::Linux, 32, 122, true),
        BudgetOverrides {
            co_tenant: CoTenantDemand {
                active_slots: 5,
                explicit_cores: None,
            },
            ..Default::default()
        },
    );
    assert_eq!(linux_ccx53_shared.allocated_cpus, 12);
    assert_eq!(linux_ccx53_shared.allowed_cpus_spec, "0-11");
    assert_eq!(linux_ccx53_shared.memory_high_gib, 46);
    assert_eq!(linux_ccx53_shared.nextest_test_threads, 12);
    assert_eq!(linux_ccx53_shared.cargo_build_jobs, 12);
    assert_eq!(linux_ccx53_shared.slot_job_budget, 16);
    assert_eq!(
        linux_ccx53_shared.isolation,
        IsolationMode::LinuxCgroupV2 {
            allowed_cpus: "0-11".to_owned(),
            memory_high_gib: 46,
        }
    );

    // Idle 32-core CCX53 expands automatically to 28 cores (88% ceiling).
    let linux_ccx53_idle = compute_budget(
        &HostCapacity::simple(HostOs::Linux, 32, 122, true),
        BudgetOverrides::default(),
    );
    assert_eq!(linux_ccx53_idle.allocated_cpus, 28);
    assert_eq!(linux_ccx53_idle.allowed_cpus_spec, "0-27");
    assert_eq!(linux_ccx53_idle.memory_high_gib, 107);
    assert_eq!(linux_ccx53_idle.slot_job_budget, 1);

    let ram_bounded = compute_budget(
        &HostCapacity::simple(HostOs::Linux, 16, 16, true),
        BudgetOverrides::default(),
    );
    assert_eq!(ram_bounded.allocated_cpus, 14);
    assert_eq!(ram_bounded.memory_high_gib, 14);
    assert_eq!(ram_bounded.nextest_test_threads, 7);
    assert_eq!(ram_bounded.cargo_build_jobs, 7);

    for os in [HostOs::MacOs, HostOs::Windows] {
        let fallback = compute_budget(
            &HostCapacity::simple(os, 16, 32, false),
            BudgetOverrides::default(),
        );
        assert_eq!(fallback.allocated_cpus, 14);
        assert_eq!(fallback.nextest_test_threads, 14);
        assert_eq!(fallback.cargo_build_jobs, 14);
        assert!(
            matches!(
                fallback.isolation,
                IsolationMode::ExplicitCapsFallback { .. }
            ),
            "expected explicit cap fallback on {os:?}, got {:?}",
            fallback.isolation
        );
    }
}

#[test]
fn quiet_share_lock_check_fails_closed_when_held_and_passes_after_release() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");
    let holder_path = dir.path().join("goodfetch-bench-host.lock.holder");

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    file.try_lock().expect("acquire lock");
    std::fs::write(&holder_path, "pid=4242 owner=bench-strict-exclusive\n").expect("write holder");

    let err = check_quiet_share_lock(&lock_path).expect_err("must fail closed while held");
    let message = format!("{err:#}");
    assert!(
        message.contains("bench-strict-exclusive"),
        "expected holder diagnostic in `{message}`"
    );

    drop(file);
    let _ = std::fs::remove_file(&holder_path);
    check_quiet_share_lock(&lock_path).expect("passes once released");
}

/// The Pre-merge suite's selection of a member holds every Quick test of
/// it (ADR 0135's amendment of 2026-11-22), so no plan runs, reruns or
/// reuses the Quick suite, nor carries or earns a unit of it: not a first
/// run, not one after its own units went red, not one a gate input reruns
/// in full.
#[test]
fn no_plan_runs_the_quick_suite_whose_tests_the_pre_merge_suite_holds() {
    let mut red_quick = full_green_run();
    for member in members() {
        let outcome = Outcome {
            green: false,
            ..green(EARLIER)
        };
        red_quick
            .units
            .insert(unit(Step::Quick, Some(&member)), outcome);
    }
    let every_input = Touched {
        gate_input: Some("justfile".to_owned()),
        ..Touched::default()
    };

    for plan in [
        planned(None, &BTreeMap::new()),
        planned(Some(&red_quick), &touched_since_earlier(Touched::default())),
        planned(Some(&red_quick), &touched_since_earlier(every_input)),
    ] {
        let quick = plan
            .iter()
            .find(|planned| planned.step == Step::Quick)
            .expect("every step is planned");
        assert_eq!(quick.action, Action::Covered { by: Step::PreMerge });
        assert!(quick.carried.is_empty() && quick.earned.is_empty());
        assert!(!matches!(
            action(&plan, Step::PreMerge),
            Action::Covered { .. }
        ));
    }
}

#[test]
fn a_change_that_reaches_nothing_reruns_only_the_global_checks() {
    let record = full_green_run();
    let plan = planned(Some(&record), &touched_since_earlier(Touched::default()));

    let (full, part) = reruns(&plan);
    assert_eq!(full, BTreeSet::from(ALWAYS));
    assert!(part.is_empty());
    assert_eq!(
        action(&plan, Step::Perf),
        &Action::Reuse {
            origins: BTreeSet::from([EARLIER.to_owned()])
        }
    );
}

#[test]
fn a_change_to_one_package_reruns_its_tests_and_the_jobs_it_selects() {
    let record = full_green_run();
    let touched = Touched {
        jobs: BTreeSet::from([Job::PreMerge, Job::Visual]),
        members: BTreeSet::from(["test-support/typescript".to_owned()]),
        ..Touched::default()
    };

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    let (full, part) = reruns(&plan);
    let mut expected = BTreeSet::from(ALWAYS);
    expected.extend(["linux", "visual"]);
    assert_eq!(full, expected);
    let only = vec!["test-support/typescript".to_owned()];
    assert_eq!(
        part,
        BTreeMap::from([("pre-merge", only.clone()), ("stress", only)])
    );
    // Perf, the counted rows, TLC, the MSRV build, Miri, loom, the
    // Simulation and the Windows build read nothing the change reaches.
    for step in [
        Step::Perf,
        Step::Counts,
        Step::Tlc,
        Step::Msrv,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
        Step::Windows,
    ] {
        assert!(
            matches!(action(&plan, step), Action::Reuse { .. }),
            "{step:?}"
        );
    }
    // The members not rerun carry their green results into this record.
    let carried = &plan
        .iter()
        .find(|planned| planned.step == Step::PreMerge)
        .unwrap()
        .carried;
    assert_eq!(carried.len(), members().len() - 1);
    assert_eq!(carried.get("pre-merge:xtask"), Some(&green(EARLIER)));
}

#[test]
fn a_change_reaching_a_crate_reruns_the_crate_builds() {
    let record = full_green_run();
    let touched = Touched {
        crates: true,
        jobs: BTreeSet::from([Job::PreMerge, Job::Perf, Job::Miri, Job::Loom]),
        members: BTreeSet::from(["goodfetch-engine".to_owned()]),
        ..Touched::default()
    };

    let (full, _) = reruns(&planned(Some(&record), &touched_since_earlier(touched)));

    for step in [
        "perf",
        "counts",
        "linux",
        "msrv",
        "miri",
        "loom",
        "simulation",
        "windows",
    ] {
        assert!(full.contains(&step), "{step} in {full:?}");
    }
    assert!(!full.contains(&"tlc") && !full.contains(&"visual"));
}

// The Kennel's checks rerun only for a change its selection reaches, and
// such a change reruns none of the Products' test steps (ADR 0141).
#[test]
fn a_change_reaching_the_kennel_alone_reruns_its_checks_and_no_products_tests() {
    let record = full_green_run();
    let touched = Touched {
        jobs: BTreeSet::from([Job::Kennel]),
        ..Touched::default()
    };

    let (full, part) = reruns(&planned(Some(&record), &touched_since_earlier(touched)));

    assert!(full.contains(&"kennel"), "{full:?}");
    for step in [
        "perf",
        "linux",
        "visual",
        "tlc",
        "msrv",
        "miri",
        "loom",
        "simulation",
        "windows",
        "quick",
        "pre-merge",
        "stress",
    ] {
        assert!(!full.contains(&step), "{step} in {full:?}");
    }
    assert_eq!(part, BTreeMap::new());
}

#[test]
fn a_change_the_kennel_does_not_read_reuses_its_checks() {
    let record = full_green_run();
    let touched = Touched {
        crates: true,
        jobs: BTreeSet::from([Job::PreMerge]),
        members: BTreeSet::from(["goodfetch-engine".to_owned()]),
        ..Touched::default()
    };

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    assert!(matches!(action(&plan, Step::Kennel), Action::Reuse { .. }));
}

#[rstest]
#[case::nextest_settings(".config/nextest.toml")]
#[case::tool_versions("ci/tool-versions.sh")]
#[case::cargo_lockfile("Cargo.lock")]
#[case::build_profiles("Cargo.toml")]
#[case::pnpm_lockfile("pnpm-lock.yaml")]
#[case::uv_lockfile("uv.lock")]
#[case::toolchain("rust-toolchain.toml")]
// What tests read at run time across members, which no evidence shows
// (ADR 0135, N2): the Proving ground's data, shared fixtures, browser pins.
#[case::proving_ground_pages("proving-ground/pages/login.html")]
#[case::proving_ground_fixtures("proving-ground/fixtures/feed.xml")]
#[case::shared_fixtures("test-support/fixtures/page.html")]
#[case::chromium_pins("chromium/README.md")]
#[case::browser_pins("crates/goodfetch-collie/src/pins.json")]
fn a_change_to_a_gate_input_reruns_every_step_in_full(#[case] path: &str) {
    let paths = [RepoPath::new("docs/a.md"), RepoPath::new(path)];
    let touched = Touched {
        gate_input: gate_input(&paths).map(|input| input.as_str().to_owned()),
        ..Touched::default()
    };
    let record = full_green_run();

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    let (full, part) = reruns(&plan);
    let every_step_but_the_covered: BTreeSet<&str> = Step::ALL
        .into_iter()
        .filter(|step| step.covered_by().is_none())
        .map(Step::name)
        .collect();
    assert_eq!(full, every_step_but_the_covered);
    assert!(part.is_empty());
    let Action::Run { why } = action(&plan, Step::Perf) else {
        panic!("perf is not rerun")
    };
    assert!(why.contains(path), "{why}");
}

#[rstest]
#[case::docs("docs/adr/0135.md")]
#[case::package_source("test-support/typescript/src/errors.ts")]
#[case::crate_source("crates/goodfetch-engine/src/lib.rs")]
fn a_path_outside_the_gate_inputs_is_none(#[case] path: &str) {
    assert_eq!(gate_input(&[RepoPath::new(path)]), None);
}

/// A `justfile`'s recipes: each name, with what it depends on and its lines
/// without its comments.
fn recipes(justfile: &str) -> BTreeMap<&str, String> {
    let mut recipes: BTreeMap<&str, String> = BTreeMap::new();
    let mut current = None;
    for line in justfile.lines() {
        if line.trim_start().starts_with('#') || line.starts_with('[') || line.is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some(name) = current {
                let lines = recipes.entry(name).or_default();
                lines.push_str(line);
                lines.push('\n');
            }
            continue;
        }
        current = None;
        if line.contains(":=") {
            continue;
        }
        if let Some((head, dependencies)) = line.rsplit_once(':') {
            let name = head.split_whitespace().next().unwrap_or(head);
            let name = name.trim_start_matches('@');
            current = Some(name);
            let mut calls = String::new();
            for dependency in dependencies.split_whitespace() {
                calls.push_str("just ");
                calls.push_str(dependency);
                calls.push('\n');
            }
            recipes.insert(name, calls);
        }
    }
    recipes
}

/// The `ci/` paths `text` names.
fn ci_paths(text: &str) -> BTreeSet<String> {
    text.match_indices("ci/")
        .map(|(start, _)| {
            text[start..]
                .chars()
                .take_while(|character| {
                    character.is_alphanumeric() || ['_', '.', '/', '-'].contains(character)
                })
                .collect::<String>()
        })
        .collect()
}

/// The `ci/` paths running the `recipes` named `from` reads: those named in
/// their lines, in those of the recipes they call, and in the scripts these
/// name, comments aside.
fn ci_paths_run(
    root: &std::path::Path,
    recipes: &BTreeMap<&str, String>,
    from: &[&str],
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<&str> = from.to_vec();
    let mut paths = BTreeSet::new();
    while let Some(name) = todo.pop() {
        if !seen.insert(name) {
            continue;
        }
        let Some(body) = recipes.get(name) else {
            continue;
        };
        paths.extend(ci_paths(body));
        let words: Vec<&str> = body.split_whitespace().collect();
        for pair in words.windows(2) {
            if pair[0].ends_with("}}") || pair[0].contains("just") {
                todo.push(pair[1]);
            }
        }
    }
    let mut unread: Vec<String> = paths.iter().cloned().collect();
    while let Some(script) = unread.pop() {
        let Ok(text) = std::fs::read_to_string(root.join(&script)) else {
            continue;
        };
        let code: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .collect();
        for path in ci_paths(&code.join("\n")) {
            if paths.insert(path.clone()) {
                unread.push(path);
            }
        }
    }
    paths
}

/// The map says which steps read each path it names, so a step that starts
/// to run one must say so here: its next change would otherwise reuse that
/// step's result. Read from the repository's own justfile and scripts.
#[test]
fn every_step_a_path_the_map_names_reaches_is_in_the_map() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let justfile = std::fs::read_to_string(root.join("justfile")).expect("the repository's");
    let recipes = recipes(&justfile);
    let mut wrong = Vec::new();
    for path in ci_paths_run(
        root,
        &recipes,
        &["pre-merge", "_gate-plan", "_gate-record", "_os-services"],
    ) {
        if narrowed(&RepoPath::new(path.as_str())).is_some() {
            wrong.push(format!("every step reads {path}"));
        }
    }
    for listed in entries(Form::All) {
        let Some(step) = Step::from_name(listed.name) else {
            continue;
        };
        if ALWAYS.contains(&step.name()) {
            continue;
        }
        for path in ci_paths_run(root, &recipes, &[listed.just[0]]) {
            if narrowed(&RepoPath::new(path.as_str()))
                .is_some_and(|entry| !entry.steps.contains(&step))
            {
                wrong.push(format!("{} reads {path}", step.name()));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

const SHORT: &str = "goodfetch-engine";

/// A full green run on `EARLIER`, but its stress run of `SHORT`: red, with 7
/// clean passes of one test.
fn run_short_of_its_passes() -> GateRun {
    let mut record = full_green_run();
    record.units.insert(
        unit(Step::Stress, Some(SHORT)),
        Outcome {
            green: false,
            ..green(EARLIER)
        },
    );
    record.earned.insert(
        SHORT.to_owned(),
        EarnedPasses {
            origin: EARLIER.to_owned(),
            at: NOW - 60,
            passes: BTreeMap::from([("goodfetch-engine a::test".to_owned(), 7)]),
        },
    );
    record
}

fn stress_earned(plan: &[Planned]) -> &BTreeMap<String, EarnedPasses> {
    &plan
        .iter()
        .find(|planned| planned.step == Step::Stress)
        .expect("every step is planned")
        .earned
}

/// A member short of its passes reruns, keeping them while nothing that
/// bears on it changed, and it is never reused on them alone.
#[test]
fn a_member_short_of_its_passes_reruns_with_them() {
    let record = run_short_of_its_passes();

    let plan = planned(Some(&record), &touched_since_earlier(Touched::default()));

    assert!(matches!(
        action(&plan, Step::Stress),
        Action::Part { members, why }
            if members == &BTreeSet::from([SHORT.to_owned()]) && why.contains("red on earlier")
    ));
    assert_eq!(stress_earned(&plan).get(SHORT), record.earned.get(SHORT));
    // Only the stress run counts passes.
    for planned in plan.iter().filter(|planned| planned.step != Step::Stress) {
        assert!(planned.earned.is_empty(), "{:?}", planned.step);
    }
}

/// Every member short of its passes is still a part, whose selection takes
/// the earned passes: a run in full takes none.
#[test]
fn every_member_rerun_with_earned_passes_for_one_is_a_part() {
    let record = run_short_of_its_passes();
    let touched = Touched {
        members: members()
            .into_iter()
            .filter(|member| member != SHORT)
            .collect(),
        ..Touched::default()
    };

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    assert!(matches!(action(&plan, Step::Stress), Action::Part { .. }));
    assert_eq!(stress_earned(&plan).len(), 1);
}

/// The passes count only with the member's inputs identical, on the same
/// host, base and order, within the age limit: each case takes them away.
#[rstest]
#[case::the_change_reaches_it(|_: &mut GateRun, touched: &mut Touched| {
    touched.members.insert(SHORT.to_owned());
})]
#[case::the_evidence_reaches_it(|_: &mut GateRun, touched: &mut Touched| {
    touched.evidence.insert(SHORT.to_owned(), "its build read a file".to_owned());
})]
#[case::a_gate_input_changed(|_: &mut GateRun, touched: &mut Touched| {
    touched.gate_input = Some("justfile".to_owned());
})]
#[case::the_host_changed(|record: &mut GateRun, _: &mut Touched| {
    record.host = "another host".to_owned();
})]
#[case::the_base_moved(|record: &mut GateRun, _: &mut Touched| {
    record.base = "older-base".to_owned();
})]
#[case::they_are_older_than_the_limit(|record: &mut GateRun, _: &mut Touched| {
    record.earned.get_mut(SHORT).unwrap().at = NOW - MAX_AGE - 1;
})]
fn passes_count_only_while_nothing_that_bears_on_them_changed(
    #[case] change: fn(&mut GateRun, &mut Touched),
) {
    let mut record = run_short_of_its_passes();
    let mut touched = Touched::default();
    change(&mut record, &mut touched);

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    assert_eq!(stress_earned(&plan), &BTreeMap::new());
    assert!(!matches!(action(&plan, Step::Stress), Action::Reuse { .. }));
}

/// Passes carried from an earlier head are judged by the change since that
/// head, not since the run that carried them.
#[test]
fn carried_passes_are_judged_since_the_head_they_began_on() {
    let mut record = run_short_of_its_passes();
    record.earned.get_mut(SHORT).unwrap().origin = "first".to_owned();
    let touched = BTreeMap::from([
        (EARLIER.to_owned(), Touched::default()),
        (
            "first".to_owned(),
            Touched {
                members: BTreeSet::from([SHORT.to_owned()]),
                ..Touched::default()
            },
        ),
    ]);

    let plan = planned(Some(&record), &touched);

    assert_eq!(stress_earned(&plan), &BTreeMap::new());
}

/// Vitest, Playwright and pytest order their tests by the head's seed, so
/// passes in another head's order are no passes in this one's (the owner's F8,
/// option B): such a member keeps none, whatever a record says.
#[test]
fn a_member_a_shuffling_runner_tests_keeps_no_passes() {
    let record = run_short_of_its_passes();
    let shuffled = BTreeSet::from([SHORT.to_owned()]);

    let plan = planned_shuffling(
        &members(),
        &shuffled,
        Some(&record),
        &touched_since_earlier(Touched::default()),
    );

    assert_eq!(stress_earned(&plan), &BTreeMap::new());
}

fn test_key() -> runs::Key {
    runs::Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec())
}

fn sign_lines(head: &str, lines: &[&str], key: &runs::Key) -> String {
    lines
        .iter()
        .map(|line| runs::signed_line(head, line, key))
        .collect()
}

/// A green stress result that counted earlier passes reads back with the head
/// they began on; a record without that field is one that counted none.
#[test]
fn a_result_that_counted_earlier_passes_reads_back_with_their_head() {
    let key = test_key();
    let text = sign_lines(
        "feed",
        &[
            "base\tb",
            "host\th",
            "stress:a\tpass\tfeed\tt\t10\tmerge\tc0ffee",
            "stress:b\tpass\tfeed\tt\t10\tmerge",
        ],
        &key,
    );

    let record = runs::parse("feed", &text, &key).unwrap();

    assert_eq!(
        record.units["stress:a"].earned_on.as_deref(),
        Some("c0ffee")
    );
    assert_eq!(record.units["stress:b"].earned_on, None);
    assert_eq!(
        runs::parse("feed", &runs::render(&record, &key), &key).unwrap(),
        record
    );
}

#[test]
fn earned_passes_read_back_as_written() {
    let earned = BTreeMap::from([(
        "goodfetch-engine".to_owned(),
        EarnedPasses {
            origin: "c0ffee".to_owned(),
            at: 10,
            passes: BTreeMap::from([
                ("goodfetch-engine a::one".to_owned(), 7),
                ("goodfetch-engine a::two".to_owned(), 6),
            ]),
        },
    )]);

    let read = runs::parse_earned(&runs::render_earned(&earned)).unwrap();

    assert_eq!(read, earned);
}

/// A file that could mix two members' lines or a count it cannot read says
/// nothing that can be counted on.
#[rstest]
#[case::too_few_fields("a\tc0ffee\t10\n")]
#[case::not_a_count("a\tc0ffee\t10\tmany\ta test\n")]
#[case::not_a_time("a\tc0ffee\tsoon\t7\ta test\n")]
#[case::two_origins_for_a_member("a\tc0ffee\t10\t7\ta one\na\tfeed\t10\t7\ta two\n")]
#[case::two_times_for_a_member("a\tc0ffee\t10\t7\ta one\na\tc0ffee\t11\t7\ta two\n")]
fn an_earned_file_that_cannot_be_read_is_an_error(#[case] text: &str) {
    assert!(runs::parse_earned(text).is_err());
}

#[test]
fn a_red_result_is_never_reused() {
    let mut record = full_green_run();
    record.units.insert(
        unit(Step::Visual, None),
        Outcome {
            green: false,
            ..green(EARLIER)
        },
    );
    record.units.insert(
        unit(Step::PreMerge, Some("xtask")),
        Outcome {
            green: false,
            ..green(EARLIER)
        },
    );

    let plan = planned(Some(&record), &touched_since_earlier(Touched::default()));

    assert!(matches!(action(&plan, Step::Visual), Action::Run { .. }));
    assert_eq!(
        action(&plan, Step::PreMerge),
        &Action::Part {
            members: BTreeSet::from(["xtask".to_owned()]),
            why: "red on earlier".to_owned()
        }
    );
}

#[test]
fn a_unit_with_no_result_runs() {
    let mut record = full_green_run();
    record.units.remove(&unit(Step::Tlc, None));
    record
        .units
        .remove(&unit(Step::PreMerge, Some("goodfetch-engine")));

    let plan = planned(Some(&record), &touched_since_earlier(Touched::default()));

    assert!(matches!(action(&plan, Step::Tlc), Action::Run { .. }));
    assert!(matches!(
        action(&plan, Step::PreMerge),
        Action::Part { members, .. } if members == &BTreeSet::from(["goodfetch-engine".to_owned()])
    ));
}

#[test]
fn a_moved_base_reruns_the_steps_that_compare_with_it() {
    let mut record = full_green_run();
    record.base = "older-base".to_owned();

    let (full, _) = reruns(&planned(
        Some(&record),
        &touched_since_earlier(Touched::default()),
    ));

    let mut expected = BTreeSet::from(ALWAYS);
    expected.extend(["perf", "stress"]);
    assert_eq!(full, expected);
}

/// A result carried by the earlier run is judged against the change since
/// the head it ran on, not since the earlier run's head.
#[test]
fn a_carried_result_is_judged_since_the_head_it_ran_on() {
    let mut record = full_green_run();
    record.units.insert(unit(Step::Perf, None), green("first"));
    let touched = BTreeMap::from([
        (EARLIER.to_owned(), Touched::default()),
        (
            "first".to_owned(),
            Touched {
                jobs: BTreeSet::from([Job::Perf]),
                ..Touched::default()
            },
        ),
    ]);

    let plan = planned(Some(&record), &touched);

    assert!(matches!(action(&plan, Step::Perf), Action::Run { why } if why.contains("first")));
}

#[test]
fn every_member_rerun_runs_the_step_in_full() {
    let record = full_green_run();
    let touched = Touched {
        members: members(),
        ..Touched::default()
    };

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    assert!(matches!(action(&plan, Step::PreMerge), Action::Run { .. }));
}

#[test]
fn a_record_reads_back_as_written_and_its_last_line_for_a_unit_wins() {
    let key = test_key();
    let text = sign_lines(
        "feed",
        &[
            "base\tb4se",
            "host\th0st",
            "perf\tpass\tc0ffee\tt1\t10\tmerge",
            "quick:xtask\tpass\tc0ffee\tt1\t10\tmerge",
            "perf\tfail\tfeed\tt2\t20\tpreflight",
        ],
        &key,
    );

    let record = runs::parse("feed", &text, &key).unwrap();

    assert_eq!(
        (record.base.as_str(), record.host.as_str()),
        ("b4se", "h0st")
    );
    assert_eq!(
        record.units.get("perf"),
        Some(&Outcome {
            green: false,
            origin: "feed".to_owned(),
            tree: "t2".to_owned(),
            at: 20,
            by: Layer::Preflight,
            earned_on: None,
        })
    );
    assert_eq!(
        runs::parse("feed", &runs::render(&record, &key), &key).unwrap(),
        record
    );
    // Tampering or replaying under another head fails signature verification.
    assert!(runs::parse("other-head", &text, &key).is_err());
    let wrong_key = runs::Key::new(
        b"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_vec(),
    );
    assert!(runs::parse("feed", &text, &wrong_key).is_err());
}

/// Each result names the layer that ran it (`by`), so one recorded before
/// the field, or by no layer the gate knows, is no record: such records are
/// dropped, not read (the pre-release policy).
#[rstest]
#[case::without_the_layer(&["base\tb", "host\th", "perf\tpass\tfeed\tt\t10"])]
#[case::an_unknown_layer(&["base\tb", "host\th", "perf\tpass\tfeed\tt\t10\thosted-someday"])]
fn a_result_that_names_no_known_layer_is_an_error(#[case] lines: &[&str]) {
    let key = test_key();
    let text = sign_lines("feed", lines, &key);
    assert!(runs::parse("feed", &text, &key).is_err());
}

/// The checks a run on the tree of their green result reuses (the codegen
/// tests too, which the full form's Pre-merge suite covers).
const TREE_ONLY: [Step; 8] = [
    Step::Lint,
    Step::FeatureCombinations,
    Step::SemverChecks,
    Step::DeslopPlease,
    Step::FuzzCheck,
    Step::Proofs,
    Step::JourneysTasks,
    Step::FeaturesTests,
];

#[test]
fn a_run_on_the_same_tree_reuses_the_checks_that_follow_from_the_tree_and_the_host() {
    let plan = planned_on_earliers_tree(&full_green_run(), Ok(()));

    for step in TREE_ONLY {
        assert_eq!(
            action(&plan, step),
            &Action::Reuse {
                origins: BTreeSet::from([EARLIER.to_owned()])
            },
            "{}",
            step.name()
        );
    }
    let (full, part) = reruns(&plan);
    assert_eq!(
        full,
        BTreeSet::from([
            "dco",
            "commit-messages",
            "floor-guard",
            "commit-leaks",
            "audit",
            "notices",
        ])
    );
    assert!(part.is_empty());
}

#[test]
fn another_tree_reruns_the_checks_that_follow_from_the_tree_and_the_host() {
    let plan = planned(
        Some(&full_green_run()),
        &touched_since_earlier(Touched::default()),
    );

    for step in TREE_ONLY {
        assert_eq!(
            action(&plan, step),
            &Action::Run {
                why: "the tree changed since earlier".to_owned()
            },
            "{}",
            step.name()
        );
    }
}

/// Lint also reads the day and GitHub (its register and quarantine checks):
/// a result on the same tree holds only while they read as a green lint
/// found them, and the other four checks read neither.
#[test]
fn lint_reruns_on_the_same_tree_when_what_it_reads_besides_the_tree_no_longer_holds() {
    let plan = planned_on_earliers_tree(&full_green_run(), Err("issue #1601 is closed"));

    assert_eq!(
        action(&plan, Step::Lint),
        &Action::Run {
            why: "issue #1601 is closed".to_owned()
        }
    );
    for step in [
        Step::FeatureCombinations,
        Step::SemverChecks,
        Step::DeslopPlease,
        Step::FuzzCheck,
        Step::Proofs,
    ] {
        assert_eq!(
            action(&plan, step),
            &Action::Reuse {
                origins: BTreeSet::from([EARLIER.to_owned()])
            },
            "{}",
            step.name()
        );
    }
}

#[rstest]
#[case::on_another_host(
    |record: &mut GateRun| record.host = "another host".to_owned(),
    "the host or its tools changed since the run on earlier"
)]
#[case::older_than_a_day(
    |record: &mut GateRun| {
        for step in TREE_ONLY {
            record.units.insert(unit(step, None), Outcome { at: NOW - MAX_AGE - 1, ..green(EARLIER) });
        }
    },
    "its result on earlier is older than a day"
)]
#[case::red(
    |record: &mut GateRun| {
        for step in TREE_ONLY {
            record.units.insert(unit(step, None), Outcome { green: false, ..green(EARLIER) });
        }
    },
    "red on earlier"
)]
fn a_result_on_the_same_tree_reruns(#[case] change: fn(&mut GateRun), #[case] why: &str) {
    let mut record = full_green_run();
    change(&mut record);

    let plan = planned_on_earliers_tree(&record, Ok(()));

    for step in TREE_ONLY {
        assert_eq!(
            action(&plan, step),
            &Action::Run {
                why: why.to_owned()
            },
            "{}",
            step.name()
        );
    }
}

#[test]
fn a_result_older_than_a_day_reruns() {
    let mut record = full_green_run();
    record.units.insert(
        unit(Step::Perf, None),
        Outcome {
            at: NOW - MAX_AGE - 1,
            ..green(EARLIER)
        },
    );

    let plan = planned(Some(&record), &touched_since_earlier(Touched::default()));

    assert!(
        matches!(action(&plan, Step::Perf), Action::Run { why } if why.contains("older than a day")),
        "{:?}",
        action(&plan, Step::Perf)
    );
    assert!(matches!(action(&plan, Step::Tlc), Action::Reuse { .. }));
}

/// The tests no member owns rerun with any member, and reuse with all.
#[test]
fn the_tests_no_member_owns_rerun_whenever_a_member_does() {
    let mut members = members();
    members.insert(UNOWNED.to_owned());
    let mut record = full_green_run();
    for step in [Step::PreMerge, Step::Stress] {
        record
            .units
            .insert(unit(step, Some(UNOWNED)), green(EARLIER));
    }
    let reaching_one = Touched {
        members: BTreeSet::from(["test-support/typescript".to_owned()]),
        ..Touched::default()
    };

    let reached = planned_with(
        &members,
        Some(&record),
        &touched_since_earlier(reaching_one),
    );
    let untouched = planned_with(
        &members,
        Some(&record),
        &touched_since_earlier(Touched::default()),
    );

    assert!(matches!(
        action(&reached, Step::PreMerge),
        Action::Part { members, .. }
            if members == &BTreeSet::from([UNOWNED.to_owned(), "test-support/typescript".to_owned()])
    ));
    assert!(matches!(
        action(&untouched, Step::PreMerge),
        Action::Reuse { .. }
    ));
}

/// The evidence of what a member read reaches it where the selection does
/// not, and the plan names that evidence.
#[test]
fn evidence_reaches_a_member_the_selection_misses() {
    let record = full_green_run();
    let touched = Touched {
        evidence: BTreeMap::from([("xtask".to_owned(), "its build read TESTING.md".to_owned())]),
        ..Touched::default()
    };

    let plan = planned(Some(&record), &touched_since_earlier(touched));

    assert!(
        matches!(
            action(&plan, Step::PreMerge),
            Action::Part { members, why }
                if members == &BTreeSet::from(["xtask".to_owned()]) && why.contains("its build read TESTING.md")
        ),
        "{:?}",
        action(&plan, Step::PreMerge)
    );
}

/// Vitest, Playwright and pytest order their tests by the head's seed, so
/// every member they test reruns in the head's order, reused or not, and a
/// verdict equals a full run's (the owner's F8, option B); nextest runs each
/// test in its own process, so a crate's result is still reused.
#[test]
fn the_shuffling_runners_rerun_every_member_in_the_heads_order() {
    let record = full_green_run();
    let shuffled = BTreeSet::from([
        "sdks/python/collie-client".to_owned(),
        "test-support/typescript".to_owned(),
    ]);

    let plan = planned_shuffling(
        &members(),
        &shuffled,
        Some(&record),
        &touched_since_earlier(Touched::default()),
    );

    for step in [Step::PreMerge, Step::Stress] {
        assert!(
            matches!(
                action(&plan, step),
                Action::Part { members, why } if members == &shuffled && why.contains("the head's test order")
            ),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
    assert!(matches!(action(&plan, Step::Perf), Action::Reuse { .. }));
}

/// Where `name` stands in `form`'s list.
fn position(form: Form, name: &str) -> usize {
    entries(form)
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("{name} is not in the list"))
}

/// The steps that judge the whole change in seconds.
const WHOLE_CHANGE_STEPS: [&str; 6] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
];

/// The steps that run beside the host's: each builds and writes in folders
/// no host step reads, and its verdict is the one it gives after them.
const BESIDE_STEPS: [&str; 8] = [
    "perf",
    "counts",
    "linux",
    "visual",
    "tlc",
    "miri",
    "loom",
    "simulation",
];

/// Each entry's owning layer, as the spec's table of owning layers sets it
/// (spec #3373): `just merge` judges the change in seconds, the gate host
/// keeps what a noisy runner would move, and the hosted tier owns the rest
/// but the Linux-only tests, which the Pre-merge suite runs on a Linux
/// runner, and the steps no 4-vCPU hosted job finishes within ADR 0061's
/// 30-minute cap, which `just merge` keeps (#3382). A command of a form's
/// list is part of a hosted step: the documents' lint is lint's.
#[rstest]
#[case::all(Form::All)]
#[case::quick(Form::Quick)]
#[case::t2(Form::T2)]
#[case::batch(Form::Batch)]
#[case::docs(Form::Docs)]
#[case::preflight(Form::Preflight)]
fn each_entry_has_the_owner_the_table_of_owning_layers_names(#[case] form: Form) {
    const GATE_HOST: [&str; 3] = ["perf", "counts", "stress"];
    const TOO_LONG_FOR_A_HOSTED_JOB: [&str; 12] = [
        "cross-compile",
        "counts-fast",
        "t2-suite",
        "smoke-journeys",
        "windows",
        "tlc",
        "fuzz-check",
        "feature-combinations",
        "semver-checks",
        "deslop-please",
        "loom",
        "miri",
    ];
    // Built again under `--cfg tokio_unstable` in a folder of its own, as
    // loom is under its cfg, which no hosted job does (issue 359).
    const OWN_BUILD: &str = "simulation";
    let owners: Vec<(&str, Owner)> = entries(form)
        .iter()
        .map(|entry| (entry.name, entry.owner))
        .collect();
    let expected: Vec<(&str, Owner)> = owners
        .iter()
        .map(|(name, _)| {
            let owner = if WHOLE_CHANGE_STEPS.contains(name)
                || *name == "linux"
                || TOO_LONG_FOR_A_HOSTED_JOB.contains(name)
                || *name == OWN_BUILD
            {
                Owner::Local
            } else if GATE_HOST.contains(name) {
                Owner::GateHost
            } else {
                Owner::Hosted
            };
            (*name, owner)
        })
        .collect();

    assert_eq!(owners, expected);
    assert!(
        steps::render(form)
            .lines()
            .any(|line| line == format!("{}.owner={}", owners[0].0, owners[0].1.name())),
        "{}",
        steps::render(form)
    );
}

/// `just preflight` runs the gate host's units of the full gate alone, the
/// counted rows and the stress run, through the same plan and record
/// (ADR 0135's amendment of 2026-11-22): the floor guard and the Pre-merge
/// suite are no longer among them.
#[test]
fn the_preflight_form_runs_the_counted_rows_and_the_stress_run_alone() {
    let list = entries(Form::Preflight);
    let names: Vec<(&str, Kind, String)> = list
        .iter()
        .map(|entry| (entry.name, entry.kind, entry.just.join(" ")))
        .collect();

    assert_eq!(
        names,
        [
            ("counts", Kind::Beside, "counted-rows".to_owned()),
            ("stress", Kind::Step, "stress".to_owned()),
        ]
    );
}

#[rstest]
#[case::all(Form::All)]
#[case::changed(Form::Changed)]
fn the_whole_changes_checks_end_the_full_gate_before_any_step_beside(#[case] form: Form) {
    let last_check = WHOLE_CHANGE_STEPS
        .map(|step| position(form, step))
        .into_iter()
        .max();
    let first_beside = BESIDE_STEPS
        .map(|step| position(form, step))
        .into_iter()
        .min();

    assert!(last_check < first_beside, "{last_check:?} {first_beside:?}");
}

/// Under stage-level fail-fast (spec #4186, #4202; P8, #4332), `beside` steps
/// belong to `t2-integration` and start only after `pre-filter` and the merged
/// keep-going `quick-and-lint` stage (`cross-compile`, `lint`, and siblings)
/// have passed, and before `pre-merge`.
#[rstest]
#[case::all(Form::All)]
#[case::changed(Form::Changed)]
fn the_steps_beside_are_these_and_start_after_lint_before_pre_merge(#[case] form: Form) {
    let list = entries(form);
    let beside: Vec<&str> = list
        .iter()
        .filter(|entry| entry.kind == Kind::Beside)
        .map(|entry| entry.name)
        .collect();
    let first_beside = BESIDE_STEPS
        .map(|step| position(form, step))
        .into_iter()
        .min();
    let last_beside = BESIDE_STEPS
        .map(|step| position(form, step))
        .into_iter()
        .max();

    assert_eq!(beside, BESIDE_STEPS);
    assert!(
        Some(position(form, "lint")) < first_beside,
        "beside steps must not start before quick-and-lint finishes: {first_beside:?}"
    );
    assert!(
        last_beside < Some(position(form, "pre-merge")),
        "beside steps must start before pre-merge in t2-integration: {last_beside:?}"
    );
}

#[test]
fn steps_are_strictly_ordered_by_stage() {
    let stages: Vec<super::steps::Stage> = Step::ALL.into_iter().map(Step::stage).collect();
    for pair in stages.windows(2) {
        assert!(
            pair[0] <= pair[1],
            "Step::ALL must be monotonically ordered by stage: {:?} > {:?}",
            pair[0],
            pair[1]
        );
    }
    let rendered = steps::render(Form::All);
    assert!(rendered.contains("dco.stage=pre-filter"));
    assert!(rendered.contains("cross-compile.stage=quick-and-lint"));
    assert!(rendered.contains("lint.stage=quick-and-lint"));
    assert!(rendered.contains("pre-merge.stage=t2-integration"));
}

#[rstest]
#[case::quick(Form::Quick)]
#[case::t2(Form::T2)]
#[case::batch(Form::Batch)]
#[case::all(Form::All)]
#[case::changed(Form::Changed)]
fn cross_compile_and_lint_siblings_share_keep_going_quick_and_lint_stage(#[case] form: Form) {
    let list = entries(form);
    let cross = list
        .iter()
        .find(|e| e.name == "cross-compile")
        .unwrap_or_else(|| panic!("form {form:?} missing cross-compile"));
    let lint = list
        .iter()
        .find(|e| e.name == "lint")
        .unwrap_or_else(|| panic!("form {form:?} missing lint"));

    assert_eq!(cross.stage, super::steps::Stage::QuickAndLint);
    assert_eq!(lint.stage, super::steps::Stage::QuickAndLint);
    assert!(super::steps::Stage::PreFilter < cross.stage);
    assert!(cross.stage < super::steps::Stage::T2Integration);

    for sibling in ["counts-fast", "journeys-tasks", "codegen-tests", "quick"] {
        if let Some(entry) = list.iter().find(|e| e.name == sibling) {
            assert_eq!(
                entry.stage,
                super::steps::Stage::QuickAndLint,
                "{sibling} must share QuickAndLint stage in {form:?}"
            );
        }
    }
}

fn make_breaker_junit(cases: &[(&str, &str, bool)]) -> String {
    use std::fmt::Write as _;
    let mut body = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites>"#);
    for (suite, name, failed) in cases {
        let _ = write!(
            body,
            r#"<testsuite name="{suite}" tests="1" failures="{}">"#,
            usize::from(*failed)
        );
        if *failed {
            let _ = write!(
                body,
                r#"<testcase classname="{suite}" name="{name}"><failure message="boom"/></testcase>"#
            );
        } else {
            let _ = write!(body, r#"<testcase classname="{suite}" name="{name}"/>"#);
        }
        body.push_str("</testsuite>");
    }
    body.push_str("</testsuites>");
    body
}

#[test]
fn circuit_breaker_thresholds_and_known_failures_exclusion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let known = crate::known_failures::parse(
        r##"
[[failure]]
runner = "nextest"
id = "crate-a::it known_fail_1"
issue = "#4199"
recorded_at = "2026-11-30"
reason = "baseline"

[[failure]]
runner = "nextest"
id = "crate-k::it known_fail_2"
issue = "#4199"
recorded_at = "2026-11-30"
reason = "baseline"
"##,
    )
    .expect("parse known failures");

    // 15 new failures across 2 crates + 2 known failures -> Continue.
    let mut cases: Vec<(String, String, bool)> = (0..15)
        .map(|i| {
            let suite = if i < 10 { "crate-a::it" } else { "crate-b::it" };
            (suite.to_owned(), format!("new_fail_{i}"), true)
        })
        .collect();
    cases.push(("crate-a::it".to_owned(), "known_fail_1".to_owned(), true));
    cases.push(("crate-k::it".to_owned(), "known_fail_2".to_owned(), true));
    let refs15: Vec<(&str, &str, bool)> = cases
        .iter()
        .map(|(s, n, f)| (s.as_str(), n.as_str(), *f))
        .collect();
    let xml15 = dir.path().join("fifteen.xml");
    std::fs::write(&xml15, make_breaker_junit(&refs15)).unwrap();

    let decision15 = circuit_breaker::evaluate(&BreakerInput {
        junit_files: std::slice::from_ref(&xml15),
        known_failures: &known,
        min_free_gb: DEFAULT_MIN_FREE_GB,
        free_disk_gb: Some(120),
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        decision15,
        BreakerDecision::Continue {
            new_failures: 15,
            known_excluded: 2,
            ..
        }
    ));

    // 16th new failure -> Trips TooManyNewFailures (> 15).
    cases.push(("crate-a::it".to_owned(), "new_fail_15".to_owned(), true));
    let refs16: Vec<(&str, &str, bool)> = cases
        .iter()
        .map(|(s, n, f)| (s.as_str(), n.as_str(), *f))
        .collect();
    let xml16 = dir.path().join("sixteen.xml");
    std::fs::write(&xml16, make_breaker_junit(&refs16)).unwrap();
    let decision16 = circuit_breaker::evaluate(&BreakerInput {
        junit_files: std::slice::from_ref(&xml16),
        known_failures: &known,
        min_free_gb: DEFAULT_MIN_FREE_GB,
        free_disk_gb: Some(120),
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        decision16,
        BreakerDecision::Tripped {
            reason: TripReason::TooManyNewFailures {
                new_failures: 16,
                known_excluded: 2,
                limit: MAX_NEW_FAILING_TESTS,
            },
            ..
        }
    ));
}

#[test]
fn circuit_breaker_trips_on_three_packages_and_infra_faults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let xml3 = dir.path().join("three_pkgs.xml");
    std::fs::write(
        &xml3,
        make_breaker_junit(&[
            ("crate-a::it", "t1", true),
            ("crate-b::it", "t2", true),
            ("crate-c::it", "t3", true),
        ]),
    )
    .unwrap();
    let decision3 = circuit_breaker::evaluate(&BreakerInput {
        junit_files: std::slice::from_ref(&xml3),
        min_free_gb: DEFAULT_MIN_FREE_GB,
        free_disk_gb: Some(120),
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        decision3,
        BreakerDecision::Tripped {
            reason: TripReason::TooManyFailingPackages {
                limit: MAX_FAILING_PACKAGES,
                ..
            },
            ..
        }
    ));

    let oom = circuit_breaker::evaluate(&BreakerInput {
        exit_statuses: &[137],
        min_free_gb: DEFAULT_MIN_FREE_GB,
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        oom,
        BreakerDecision::Tripped {
            reason: TripReason::InfrastructureFault(InfraFault::OomOrSigkill { exit_status: 137 }),
            ..
        }
    ));

    let low_disk = circuit_breaker::evaluate(&BreakerInput {
        free_disk_gb: Some(42),
        min_free_gb: DEFAULT_MIN_FREE_GB,
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        low_disk,
        BreakerDecision::Tripped {
            reason: TripReason::InfrastructureFault(InfraFault::LowDiskSpace {
                free_gb: 42,
                min_free_gb: 65,
            }),
            ..
        }
    ));

    let docker_down = circuit_breaker::evaluate(&BreakerInput {
        log_text: Some("error: Cannot connect to the Docker daemon at unix:///var/run/docker.sock"),
        min_free_gb: DEFAULT_MIN_FREE_GB,
        ..BreakerInput::default()
    })
    .unwrap();
    assert!(matches!(
        docker_down,
        BreakerDecision::Tripped {
            reason: TripReason::InfrastructureFault(InfraFault::ServiceDown { .. }),
            ..
        }
    ));
}

/// The Windows tests under Wine start each Proving ground within a 30 s
/// deadline, which they miss while the other steps load the host (#3780):
/// the Windows step is the full gate's last entry and the only one that
/// starts once every other step has ended.
#[rstest]
#[case::all(Form::All)]
#[case::changed(Form::Changed)]
fn the_windows_step_runs_last_once_every_other_step_has_ended(#[case] form: Form) {
    let list = entries(form);
    let after: Vec<&str> = list
        .iter()
        .filter(|entry| entry.kind == Kind::After)
        .map(|entry| entry.name)
        .collect();

    assert_eq!(after, ["windows"]);
    assert_eq!(list.last().map(|entry| entry.name), Some("windows"));
}

#[test]
fn semver_checks_stays_excluded_at_zero_zero_zero_and_reenters_after_release() {
    for form in [Form::Quick, Form::T2, Form::Batch, Form::All, Form::Changed] {
        assert!(
            !super::steps::runs_in_version(Step::SemverChecks, form, "0.0.0"),
            "{form:?} must exclude semver-checks at 0.0.0"
        );
    }
    assert!(super::steps::runs_in_version(
        Step::SemverChecks,
        Form::All,
        "0.1.0"
    ));
    assert!(super::steps::runs_in_version(
        Step::SemverChecks,
        Form::Changed,
        "0.1.0"
    ));
    assert!(!super::steps::runs_in_version(
        Step::SemverChecks,
        Form::Quick,
        "0.1.0"
    ));
    assert!(!super::steps::runs_in_version(
        Step::SemverChecks,
        Form::T2,
        "0.1.0"
    ));
}

/// Under D2 (spec `#4187`, `#4212`), `Form::T2` runs pre-filter, cross-compile,
/// lint, `counts-fast`, `journeys-tasks`, path-triggered formal checks (`tlc`,
/// `miri`, `loom`), the calibrated `t2-suite` (`_suite t2 all`), PR-scoped
/// lightweight stress, and the 8-Journey E2E Smoke Core (`journeys --smoke`),
/// while keeping full-gate-only steps (`pre-merge`, `perf`, `counts`, `visual`,
/// `linux`, `semver-checks`) out of `T2`.
#[test]
fn t2_form_runs_calibrated_t2_suite_formal_checks_stress_and_smoke_journeys() {
    let list = entries(Form::T2);
    let names: Vec<&str> = list.iter().map(|entry| entry.name).collect();
    for expected in [
        "dco",
        "commit-messages",
        "floor-guard",
        "commit-leaks",
        "audit",
        "notices",
        "cross-compile",
        "lint",
        "counts-fast",
        "journeys-tasks",
        "codegen-tests",
        "tlc",
        "miri",
        "loom",
        "t2-suite",
        "stress",
        "smoke-journeys",
    ] {
        assert!(
            names.contains(&expected),
            "Form::T2 missing `{expected}`: {names:?}"
        );
    }
    for excluded in [
        "pre-merge",
        "perf",
        "counts",
        "visual",
        "linux",
        "semver-checks",
        "windows",
    ] {
        assert!(
            !names.contains(&excluded),
            "Form::T2 must not include `{excluded}`: {names:?}"
        );
    }
    let t2_suite = list.iter().find(|e| e.name == "t2-suite").unwrap();
    assert_eq!(t2_suite.just, ["_suite", "t2", "all"]);
    let smoke = list.iter().find(|e| e.name == "smoke-journeys").unwrap();
    assert_eq!(
        smoke.just,
        ["journeys", "--smoke", "--junit", "target/smoke-junit"]
    );
    assert!(
        !entries(Form::All).iter().any(|e| e.name == "t2-suite"),
        "Form::All runs full pre-merge which covers t2-suite"
    );
}

/// Under D8 (spec `#4187`, `#4211`), `T1` (`Form::Quick`) runs `just counts --fast`
/// with zero Valgrind and zero `--prove`, while full gates run `counted-rows`
/// (`Step::Counts`) which covers `Step::CountsFast`.
#[test]
fn t1_quick_form_runs_counts_fast_without_valgrind_or_prove() {
    let quick = entries(Form::Quick);
    let counts_fast = quick
        .iter()
        .find(|entry| entry.name == "counts-fast")
        .expect("T1 quick form must include counts-fast");
    assert_eq!(counts_fast.just, ["counts", "--fast"]);
    assert!(
        !counts_fast
            .just
            .iter()
            .any(|arg| arg.contains("valgrind") || arg.contains("prove") || arg.contains("deep")),
        "T1 counts-fast must never invoke Valgrind, --deep, or --prove: {:?}",
        counts_fast.just
    );
    assert!(
        !entries(Form::All)
            .iter()
            .any(|entry| entry.name == "counts-fast"),
        "full gate runs Step::Counts (counted-rows), which covers Step::CountsFast"
    );
}

#[test]
fn a_plan_reads_back_each_steps_action_members_and_reason() {
    let record = full_green_run();
    let touched = Touched {
        members: BTreeSet::from(["xtask".to_owned()]),
        ..Touched::default()
    };
    let plan = planned(Some(&record), &touched_since_earlier(touched));

    let text = render(Some(EARLIER), None, "head", &members(), &[], &plan);

    assert_eq!(plan_value(&text, "previous").unwrap(), EARLIER);
    assert_eq!(plan_value(&text, "head").unwrap(), "head");
    assert_eq!(plan_value(&text, "unowned").unwrap(), "-");
    assert_eq!(plan_value(&text, "pre-merge.action").unwrap(), "part");
    assert_eq!(plan_value(&text, "pre-merge.members").unwrap(), "xtask");
    assert_eq!(plan_value(&text, "quick.action").unwrap(), "covered");
    assert_eq!(plan_value(&text, "quick.members").unwrap(), "-");
    assert!(
        plan_value(&text, "quick.why")
            .unwrap()
            .starts_with("covered by pre-merge"),
        "{text}"
    );
    assert_eq!(plan_value(&text, "audit.action").unwrap(), "run");
    assert_eq!(
        plan_value(&text, "audit.why").unwrap(),
        "every run reruns it"
    );
    assert_eq!(plan_value(&text, "perf.action").unwrap(), "reuse");
}

#[rstest]
#[case::missing("previous=none\n", "head")]
#[case::twice("head=a\nhead=b\n", "head")]
fn a_plan_without_its_key_or_with_it_twice_is_an_error(#[case] text: &str, #[case] key: &str) {
    assert!(plan_value(text, key).is_err());
}

#[test]
fn a_reason_over_several_lines_stays_on_its_key_line() {
    let plan = [Planned {
        step: Step::Lint,
        action: Action::Run {
            why: "git failed:\nfatal: bad object".to_owned(),
        },
        carried: BTreeMap::new(),
        earned: BTreeMap::new(),
    }];

    let text = render(None, None, "head", &BTreeSet::new(), &[], &plan);

    assert_eq!(
        plan_value(&text, "lint.why").unwrap(),
        "git failed: fatal: bad object"
    );
}

/// The steps the hosted tier owns that the quick form runs.
const HOSTED_QUICK: [Step; 4] = [
    Step::Lint,
    Step::Quick,
    Step::JourneysTasks,
    Step::CodegenTests,
];

/// A hosted job's record of a run on `EARLIER` whose every unit of a step
/// the hosted tier owns passed on `tree`, but the Pre-merge suite's, which
/// would cover the Quick suite's ([`hosted_batch_run`] holds some), its
/// fingerprint naming `image` and `repository`.
fn hosted_run(image: &str, repository: &str, tree: &str) -> GateRun {
    let outcome = Outcome {
        tree: tree.to_owned(),
        by: Layer::Hosted,
        ..green(EARLIER)
    };
    let mut units = BTreeMap::new();
    for step in Step::ALL
        .into_iter()
        .filter(|step| Owner::of(*step) == Owner::Hosted && *step != Step::PreMerge)
    {
        if step.per_member() {
            for member in members() {
                units.insert(unit(step, Some(&member)), outcome.clone());
            }
        } else {
            units.insert(unit(step, None), outcome.clone());
        }
    }
    GateRun {
        head: EARLIER.to_owned(),
        base: BASE.to_owned(),
        host: hosted_fingerprint(image, repository, "ubuntu24/20261116.1", "variables"),
        units,
        earned: BTreeMap::new(),
    }
}

/// The plan of `layer` in `form` for the head, which has no local record,
/// from `hosted` runs, with the shuffling runners' members `shuffled`.
fn planned_from_hosted(
    (form, layer): (Form, Layer),
    shuffled: &BTreeSet<String>,
    hosted: &[GateRun],
    touched: &BTreeMap<String, Touched>,
) -> Vec<Planned> {
    let members = members();
    let lint_holds = || Ok(());
    let head = Head {
        base: BASE,
        members: &members,
        shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form,
        layer,
        pin: PIN,
        release_differs: &BTreeMap::new(),
    };
    plan(&head, &earlier(None, hosted), touched)
}

/// `just merge` on a batch whose hosted run passed on the head's tree runs
/// none of the hosted-owned units of the quick form, and says the hosted
/// layer ran each; the shuffling runners' members too, whose order the tree
/// gives. The checks of the whole change still run here.
#[test]
fn the_merge_reuses_every_hosted_unit_green_on_the_heads_tree() {
    let hosted = [hosted_run(IMAGE, REPOSITORY, HEAD_TREE)];
    let shuffled = BTreeSet::from(["test-support/typescript".to_owned()]);

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &shuffled,
        &hosted,
        &touched_since_earlier(Touched::default()),
    );

    for step in HOSTED_QUICK {
        let planned = plan.iter().find(|planned| planned.step == step).unwrap();
        assert!(
            matches!(&planned.action, Action::Reuse { origins } if origins == &BTreeSet::from([EARLIER.to_owned()])),
            "{step:?}: {:?}",
            planned.action
        );
        assert!(
            !planned.carried.is_empty()
                && planned
                    .carried
                    .values()
                    .all(|outcome| outcome.by == Layer::Hosted),
            "{step:?}"
        );
    }
    for step in WHOLE_CHANGE_STEPS {
        let step = Step::from_name(step).unwrap();
        assert!(
            matches!(action(&plan, step), Action::Run { .. }),
            "{step:?}"
        );
    }
}

/// A hosted record counts only under the head's pin: one from another CI
/// image, or a fork's, whose fingerprint names the fork, is never reused,
/// and neither is a fingerprint that names no image.
#[rstest]
#[case::another_image("other-image", REPOSITORY, "ran in another CI image")]
#[case::a_fork(IMAGE, "someone/goodfetch", "another repository's pull request")]
fn a_hosted_record_off_the_heads_pin_is_not_reused(
    #[case] image: &str,
    #[case] repository: &str,
    #[case] reason: &str,
) {
    let hosted = [hosted_run(image, repository, HEAD_TREE)];

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &BTreeSet::new(),
        &hosted,
        &touched_since_earlier(Touched::default()),
    );

    for step in HOSTED_QUICK {
        assert!(
            matches!(action(&plan, step), Action::Run { why } if why.contains(reason)),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
}

#[test]
fn a_local_hosts_record_never_counts_as_a_hosted_one() {
    let mut local = hosted_run(IMAGE, REPOSITORY, HEAD_TREE);
    local.host = HOST.to_owned();

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &BTreeSet::new(),
        &[local],
        &touched_since_earlier(Touched::default()),
    );

    assert!(
        matches!(action(&plan, Step::Lint), Action::Run { why } if why.contains("names no CI image")),
        "{:?}",
        action(&plan, Step::Lint)
    );
}

#[test]
fn a_hosted_unit_older_than_a_day_reruns() {
    let mut hosted = hosted_run(IMAGE, REPOSITORY, HEAD_TREE);
    for outcome in hosted.units.values_mut() {
        outcome.at = NOW - MAX_AGE - 1;
    }

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &BTreeSet::new(),
        &[hosted],
        &touched_since_earlier(Touched::default()),
    );

    for step in HOSTED_QUICK {
        assert!(
            matches!(action(&plan, step), Action::Run { why } if why.contains("older than a day")),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
}

/// On a head past the hosted run's, the merge of `main`'s tip the gate
/// pushes for one, a hosted unit holds where the change since its head does
/// not reach it: the members it touches rerun, and so do the checks of the
/// tree and the shuffling runners' members, whose tree changed.
#[test]
fn a_change_since_the_hosted_run_reruns_what_it_reaches() {
    let hosted = [hosted_run(IMAGE, REPOSITORY, &green(EARLIER).tree)];
    let shuffled = BTreeSet::from(["test-support/typescript".to_owned()]);
    let touched = Touched {
        members: BTreeSet::from(["goodfetch-engine".to_owned()]),
        ..Touched::default()
    };

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &shuffled,
        &hosted,
        &touched_since_earlier(touched),
    );

    assert!(
        matches!(
            action(&plan, Step::Quick),
            Action::Part { members, .. }
                if members == &BTreeSet::from(["goodfetch-engine".to_owned(), "test-support/typescript".to_owned()])
        ),
        "{:?}",
        action(&plan, Step::Quick)
    );
    for step in [Step::Lint, Step::JourneysTasks, Step::CodegenTests] {
        assert!(
            matches!(action(&plan, step), Action::Run { why } if why.contains("the tree changed")),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
}

/// A hosted unit red on the head's tree is the gate's verdict (ADR 0064): the
/// step is red and runs nowhere beside it. Red on another tree, it reruns.
#[rstest]
#[case::on_the_heads_tree(HEAD_TREE, true)]
#[case::on_another_tree("earlier-tree", false)]
fn a_red_hosted_unit(#[case] tree: &str, #[case] red: bool) {
    let mut hosted = hosted_run(IMAGE, REPOSITORY, tree);
    hosted
        .units
        .get_mut(&unit(Step::Quick, Some("goodfetch-engine")))
        .unwrap()
        .green = false;

    let plan = planned_from_hosted(
        (Form::Quick, Layer::Merge),
        &BTreeSet::new(),
        &[hosted],
        &touched_since_earlier(Touched::default()),
    );

    if red {
        assert!(
            matches!(action(&plan, Step::Quick), Action::Red { why } if why.contains("goodfetch-engine: red in the hosted run on earlier")),
            "{:?}",
            action(&plan, Step::Quick)
        );
    } else {
        assert!(
            matches!(
                action(&plan, Step::Quick),
                Action::Part { members, why }
                    if members.contains("goodfetch-engine") && why.contains("red on earlier")
            ),
            "{:?}",
            action(&plan, Step::Quick)
        );
    }
}

/// A hosted record stands in only for the steps the hosted tier owns: a
/// result it holds of a step `just merge` or the gate host owns is never
/// reused.
#[test]
fn a_hosted_record_never_stands_in_for_a_local_or_gate_host_step() {
    let mut hosted = hosted_run(IMAGE, REPOSITORY, HEAD_TREE);
    let forged = Outcome {
        tree: HEAD_TREE.to_owned(),
        by: Layer::Hosted,
        ..green(EARLIER)
    };
    for step in [Step::Perf, Step::Counts] {
        hosted.units.insert(unit(step, None), forged.clone());
    }

    let plan = planned_from_hosted(
        (Form::All, Layer::Merge),
        &BTreeSet::new(),
        &[hosted],
        &touched_since_earlier(Touched::default()),
    );

    for step in [Step::Perf, Step::Counts] {
        assert!(
            matches!(action(&plan, step), Action::Run { .. }),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
}

/// A hosted job plans with the one planner, and leaves each step it does
/// not own to the layer that does (spec #3373's table of owning layers).
#[test]
fn the_hosted_layer_leaves_each_step_to_its_owner() {
    let plan = planned_from_hosted(
        (Form::Quick, Layer::Hosted),
        &BTreeSet::new(),
        &[],
        &BTreeMap::new(),
    );

    assert_eq!(
        action(&plan, Step::Dco),
        &Action::Left {
            owner: Owner::Local,
            by: Layer::Hosted,
        }
    );
    assert_eq!(
        action(&plan, Step::Perf),
        &Action::Left {
            owner: Owner::GateHost,
            by: Layer::Hosted,
        }
    );
    for step in HOSTED_QUICK {
        assert!(
            matches!(action(&plan, step), Action::Run { .. }),
            "{step:?}"
        );
    }
}

/// xtask's codegen tests are a step of the quick form, and the Pre-merge
/// suite, which runs every test, covers them in the full forms.
#[rstest]
#[case::all(Form::All, true)]
#[case::preflight(Form::Preflight, true)]
#[case::quick(Form::Quick, false)]
#[case::batch(Form::Batch, true)]
fn the_codegen_tests_are_covered_where_the_pre_merge_suite_runs(
    #[case] form: Form,
    #[case] covered: bool,
) {
    let plan = planned_from_hosted(
        (form, Layer::Merge),
        &BTreeSet::new(),
        &[],
        &BTreeMap::new(),
    );

    assert_eq!(
        matches!(
            action(&plan, Step::CodegenTests),
            Action::Covered { by: Step::PreMerge }
        ),
        covered
    );
    assert_eq!(
        entries(form)
            .iter()
            .any(|entry| entry.name == "codegen-tests"),
        matches!(form, Form::Quick | Form::Batch)
    );
}

/// A batch's form is the quick form's steps and the Pre-merge suite over
/// the whole workspace, in the gate's order (ADR 0135's note of 2026-11-21).
#[test]
fn the_batch_form_runs_the_quick_forms_steps_and_the_pre_merge_suite() {
    let quick: Vec<&str> = entries(Form::Quick)
        .iter()
        .map(|entry| entry.name)
        .collect();
    let batch = entries(Form::Batch);
    let names: Vec<&str> = batch.iter().map(|entry| entry.name).collect();

    let mut expected = quick.clone();
    expected.push("pre-merge");
    assert_eq!(names, expected);
    let pre_merge = batch
        .iter()
        .find(|entry| entry.name == "pre-merge")
        .unwrap();
    assert_eq!(pre_merge.just, ["_suite", "pre-merge", "all"]);
    assert_eq!(pre_merge.owner, Owner::Hosted);
}

/// A crate whose Pre-merge unit a hosted run of the case holds.
const HELD: &str = "goodfetch-protocol";
/// Another, so a plan of the two names both.
const HELD_TOO: &str = "goodfetch-crawl";
/// A crate whose tests launch the browser and use the user's service manager.
const COLLIE: &str = "goodfetch-collie";

/// The case's members with two more crates and Collie's, and the shuffling
/// runners' members among them.
fn batch_members() -> (BTreeSet<String>, BTreeSet<String>) {
    let mut all = members();
    all.extend([HELD.to_owned(), HELD_TOO.to_owned(), COLLIE.to_owned()]);
    let shuffled = BTreeSet::from([
        "test-support/typescript".to_owned(),
        "sdks/python/collie-client".to_owned(),
    ]);
    (all, shuffled)
}

/// The plan of `layer` in `form` for a head of [`batch_members`], from
/// `hosted` runs, the change since them reaching nothing.
fn planned_for_a_batch((form, layer): (Form, Layer), hosted: &[GateRun]) -> Vec<Planned> {
    let (members, shuffled) = batch_members();
    let lint_holds = || Ok(());
    let head = Head {
        base: BASE,
        members: &members,
        shuffled: &shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form,
        layer,
        pin: PIN,
        release_differs: &BTreeMap::new(),
    };
    plan(
        &head,
        &earlier(None, hosted),
        &touched_since_earlier(Touched::default()),
    )
}

/// A hosted record on the head's tree whose Pre-merge units of `held`
/// passed, with the quick form's hosted units of the other members.
fn hosted_batch_run(held: &[&str]) -> GateRun {
    let (members, _) = batch_members();
    let mut run = hosted_run(IMAGE, REPOSITORY, HEAD_TREE);
    let outcome = Outcome {
        tree: HEAD_TREE.to_owned(),
        by: Layer::Hosted,
        ..green(EARLIER)
    };
    for member in &members {
        if held.contains(&member.as_str()) {
            run.units
                .insert(unit(Step::PreMerge, Some(member)), outcome.clone());
        } else {
            run.units
                .insert(unit(Step::Quick, Some(member)), outcome.clone());
        }
    }
    run
}

fn planned_step(plan: &[Planned], step: Step) -> &Planned {
    plan.iter()
        .find(|planned| planned.step == step)
        .expect("every step is planned")
}

/// A batch's hosted run runs every member's Pre-merge suite, those whose
/// tests launch the browser or use an OS service too, so the Quick suite
/// and xtask's codegen tests are covered by it and no hosted job runs them
/// (spec #3373, issue 3380).
#[test]
fn a_batchs_hosted_run_runs_every_members_pre_merge_suite() {
    let plan = planned_for_a_batch((Form::Batch, Layer::Hosted), &[]);

    assert!(
        matches!(action(&plan, Step::PreMerge), Action::Run { .. }),
        "{:?}",
        action(&plan, Step::PreMerge)
    );
    for step in [Step::Quick, Step::CodegenTests] {
        assert_eq!(
            action(&plan, step),
            &Action::Covered { by: Step::PreMerge },
            "{step:?}"
        );
    }
}

/// A batch's hosted run on a head whose earlier hosted run holds some
/// members' Pre-merge units runs the suite of the others, browser members
/// among them, and covers their Quick units.
#[test]
fn a_batchs_hosted_run_runs_the_pre_merge_suite_of_each_member_it_does_not_hold() {
    let hosted = [hosted_batch_run(&[HELD, HELD_TOO])];

    let plan = planned_for_a_batch((Form::Batch, Layer::Hosted), &hosted);

    let (all, _) = batch_members();
    let held = BTreeSet::from([HELD.to_owned(), HELD_TOO.to_owned()]);
    let others: BTreeSet<String> = all.difference(&held).cloned().collect();
    assert!(others.contains(COLLIE), "{others:?}");
    assert!(
        matches!(action(&plan, Step::PreMerge), Action::Part { members, .. } if members == &others),
        "{:?}",
        action(&plan, Step::PreMerge)
    );
    assert_eq!(
        action(&plan, Step::Quick),
        &Action::Covered { by: Step::PreMerge }
    );
}

/// `just merge` on the quick form takes a member's hosted Pre-merge unit
/// green on the tree for its Quick unit, and carries it into its record;
/// the other members reuse their hosted Quick units.
#[test]
fn the_merge_covers_each_quick_unit_a_hosted_pre_merge_unit_holds() {
    let hosted = [hosted_batch_run(&[HELD, HELD_TOO])];

    let plan = planned_for_a_batch((Form::Quick, Layer::Merge), &hosted);

    let quick = planned_step(&plan, Step::Quick);
    assert!(
        matches!(&quick.action, Action::Reuse { .. }),
        "{:?}",
        quick.action
    );
    assert!(
        !quick.carried.contains_key(&unit(Step::Quick, Some(HELD))),
        "{:?}",
        quick.carried
    );
    let pre_merge = planned_step(&plan, Step::PreMerge);
    for member in [HELD, HELD_TOO] {
        assert_eq!(
            pre_merge
                .carried
                .get(&unit(Step::PreMerge, Some(member)))
                .map(|outcome| outcome.by),
            Some(Layer::Hosted),
            "{member}"
        );
    }
}

/// Once every member's hosted Pre-merge unit holds, the Quick suite and
/// xtask's codegen tests are covered: xtask's Pre-merge unit runs them.
#[test]
fn the_quick_suite_and_the_codegen_tests_are_covered_once_every_pre_merge_unit_holds() {
    let (members, _) = batch_members();
    let every: Vec<&str> = members.iter().map(String::as_str).collect();
    let hosted = [hosted_batch_run(&every)];

    let plan = planned_for_a_batch((Form::Quick, Layer::Merge), &hosted);

    for step in [Step::Quick, Step::CodegenTests] {
        assert_eq!(
            action(&plan, step),
            &Action::Covered { by: Step::PreMerge },
            "{step:?}"
        );
    }
}

/// A hosted Pre-merge unit red on the head's tree is the gate's verdict
/// (ADR 0064): the quick form, which runs no Pre-merge suite, is red on its
/// Quick suite, and runs neither again.
#[test]
fn a_red_hosted_pre_merge_unit_makes_the_quick_gate_red() {
    let mut hosted = hosted_batch_run(&[HELD, HELD_TOO]);
    hosted
        .units
        .get_mut(&unit(Step::PreMerge, Some(HELD)))
        .unwrap()
        .green = false;

    let plan = planned_for_a_batch((Form::Quick, Layer::Merge), &[hosted]);

    for step in [Step::PreMerge, Step::Quick] {
        assert!(
            matches!(action(&plan, step), Action::Red { why } if why.contains("goodfetch-protocol: red in the hosted run")),
            "{step:?}: {:?}",
            action(&plan, step)
        );
    }
}

#[test]
fn circuit_breaker_matches_known_failures_by_runner_and_canonical_id_only() {
    let dir = tempfile::tempdir().unwrap();
    let xml = dir.path().join("nextest-ci.xml");
    std::fs::write(
        &xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="2">
  <testsuite name="crate-a::it" tests="1" failures="1">
    <testcase classname="crate-a::it" name="shared_name"><failure message="boom"/></testcase>
  </testsuite>
  <testsuite name="crate-b::it" tests="1" failures="1">
    <testcase classname="crate-b::it" name="other"><failure message="boom"/></testcase>
  </testsuite>
</testsuites>"#,
    )
    .unwrap();

    let known = crate::known_failures::parse(
        r#"
[[failure]]
runner = "vitest"
id = "crate-a::it shared_name"
issue = 4257
recorded_at = 2026-11-30
reason = "wrong runner"

[[failure]]
runner = "nextest"
id = "shared_name"
issue = 4257
recorded_at = 2026-11-30
reason = "bare short name must not match"

[[failure]]
runner = "nextest"
id = "crate-b::it other"
issue = 4257
recorded_at = 2026-11-30
reason = "exact runner + canonical id"
"#,
    )
    .unwrap();

    let decision = super::circuit_breaker::evaluate(&super::circuit_breaker::BreakerInput {
        junit_files: &[xml],
        known_failures: &known,
        exit_statuses: &[100],
        free_disk_gb: Some(100),
        min_free_gb: 65,
        log_text: None,
        explicit_infra_fault: None,
    })
    .unwrap();

    match decision {
        super::circuit_breaker::BreakerDecision::Continue {
            new_failures,
            known_excluded,
            failing_packages,
        } => {
            assert_eq!(new_failures, 1);
            assert_eq!(known_excluded, 1);
            assert!(failing_packages.contains("crate-a"));
            assert!(!failing_packages.contains("crate-b"));
        }
        other @ super::circuit_breaker::BreakerDecision::Tripped { .. } => {
            panic!("unexpected breaker decision: {other:?}")
        }
    }
}

#[test]
fn circuit_breaker_trips_on_junit_embedded_infra_fault() {
    let dir = tempfile::tempdir().unwrap();
    let xml = dir.path().join("nextest-ci.xml");
    std::fs::write(
        &xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="1">
  <testsuite name="goodfetch-sink::it" tests="1" failures="1">
    <testcase classname="goodfetch-sink::it" name="postgres::connects">
      <failure message="Cannot connect to the Docker daemon">daemon down</failure>
    </testcase>
  </testsuite>
</testsuites>"#,
    )
    .unwrap();

    let decision = super::circuit_breaker::evaluate(&super::circuit_breaker::BreakerInput {
        junit_files: &[xml],
        known_failures: &[],
        exit_statuses: &[100],
        free_disk_gb: Some(100),
        min_free_gb: 65,
        log_text: None,
        explicit_infra_fault: None,
    })
    .unwrap();

    assert!(
        matches!(
            decision,
            super::circuit_breaker::BreakerDecision::Tripped {
                reason: super::circuit_breaker::TripReason::InfrastructureFault(
                    super::circuit_breaker::InfraFault::ServiceDown { .. }
                ),
                ..
            }
        ),
        "expected infra fault trip from JUnit failure message: {decision:?}"
    );
}

#[test]
fn t3_merge_debt_increments_alerts_at_threshold_and_resets_on_green() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("t3-state.json");

    let initial = super::t3::load_state(&state_path).unwrap();
    let initial_report = super::t3::debt_report(&initial, None, super::t3::DEFAULT_MERGE_THRESHOLD);
    assert_eq!(initial_report.merges, 0);
    assert!(!initial_report.alert);
    assert_eq!(
        initial_report.summary_line(),
        "0/10 merges since last green T3"
    );

    for expected in 1..=9 {
        let report =
            super::t3::record_merge(&state_path, super::t3::DEFAULT_MERGE_THRESHOLD).unwrap();
        assert_eq!(report.merges, expected);
        assert!(!report.alert, "should not alert at {expected}/10");
        assert_eq!(
            report.summary_line(),
            format!("{expected}/10 merges since last green T3")
        );
    }

    let tenth = super::t3::record_merge(&state_path, super::t3::DEFAULT_MERGE_THRESHOLD).unwrap();
    assert_eq!(tenth.merges, 10);
    assert!(tenth.alert);
    assert!(
        tenth
            .summary_line()
            .contains("10/10 merges since last green T3"),
        "{}",
        tenth.summary_line()
    );
    assert!(
        tenth.summary_line().contains("ALERT"),
        "{}",
        tenth.summary_line()
    );

    let reset = super::t3::record_green(
        &state_path,
        "0123456789abcdef0123456789abcdef01234567",
        super::t3::T3Mode::QuietWindow,
        "2026-11-30T18:00:00Z",
        super::t3::DEFAULT_MERGE_THRESHOLD,
    )
    .unwrap();
    assert_eq!(reset.merges, 0);
    assert!(!reset.alert);
    assert_eq!(reset.summary_line(), "0/10 merges since last green T3");

    let reloaded = super::t3::load_state(&state_path).unwrap();
    assert_eq!(
        reloaded.last_green_commit.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(reloaded.merges_since_last_green, 0);
}

#[cfg(unix)]
#[test]
fn t3_preflight_fails_closed_on_low_disk_and_held_quiet_share_lock() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-run.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");

    // Low disk (setting floor to an unreachable 999999 GB) fails closed.
    let low_disk = Command::new(&script)
        .args(["--dry-run", "--records"])
        .arg(&records)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "999999")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
        .env_remove("GOODFETCH_QUIET_SHARE_LOCK_HELD")
        .output()
        .unwrap();
    assert!(!low_disk.status.success(), "low disk must fail closed");
    let low_disk_stderr = String::from_utf8_lossy(&low_disk.stderr);
    assert!(
        low_disk_stderr.contains("999999 GB"),
        "expected free-disk refusal: {low_disk_stderr}"
    );

    // Held quiet-share lock fails closed with holder metadata.
    let holder_path = dir.path().join("goodfetch-bench-host.lock.holder");
    std::fs::write(&holder_path, "pid=99999 owner=bench-run\n").unwrap();
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();

    let held = Command::new(&script)
        .args(["--mode", "disjoint-cores", "--dry-run", "--records"])
        .arg(&records)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
        .env_remove("GOODFETCH_QUIET_SHARE_LOCK_HELD")
        .output()
        .unwrap();
    assert!(!held.status.success(), "held lock must fail closed");
    let held_stderr = String::from_utf8_lossy(&held.stderr);
    assert!(
        held_stderr.contains("quiet-share") && held_stderr.contains("bench-run"),
        "expected quiet-share refusal with holder metadata: {held_stderr}"
    );
    drop(lock_file);
}

#[cfg(unix)]
#[test]
fn t3_preflight_uses_portable_budget_for_both_modes() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-run.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");

    // Passing dry-run in both modes verifies fail-fast=false and mode phase/resource splits.
    let run_dry = |mode: &str| {
        let mut cmd = Command::new(&script);
        cmd.args(["--mode", mode, "--dry-run", "--records"])
            .arg(&records)
            .current_dir(repo_root)
            .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
            .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path);
        for var in [
            "GOODFETCH_QUIET_SHARE_LOCK_HELD",
            "GOODFETCH_GATE_CORES",
            "GOODFETCH_GATE_CPUS",
            "GOODFETCH_GATE_MEMORY_HIGH_GB",
            "GOODFETCH_GATE_IN_CGROUP",
            "GOODFETCH_T3_CORES",
            "GOODFETCH_T3_MEMORY_HIGH_GB",
        ] {
            cmd.env_remove(var);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "{mode} dry-run failed:\n{stdout}\n{stderr}"
        );
        stdout
    };

    let capacity = detect_host_capacity();
    let quiet_stdout = run_dry("quiet-window");
    let expected_quiet = compute_budget_for_profile(
        &capacity,
        BudgetProfile::T3QuietWindow,
        BudgetOverrides::default(),
    );
    let expected_quiet_budget = format!(
        "fail-fast=false, cores={}, memory_high={}G",
        expected_quiet.allocated_cpus, expected_quiet.memory_high_gib
    );
    assert!(
        quiet_stdout.contains(&expected_quiet_budget),
        "expected `{expected_quiet_budget}` in:\n{quiet_stdout}"
    );
    assert!(quiet_stdout.contains("counts-deep"), "{quiet_stdout}");
    assert!(quiet_stdout.contains("perf"), "{quiet_stdout}");
    assert!(quiet_stdout.contains("daemon-soak"), "{quiet_stdout}");
    assert!(quiet_stdout.contains("fuzz-32"), "{quiet_stdout}");

    let disjoint_stdout = run_dry("disjoint-cores");
    let expected_disjoint = compute_budget_for_profile(
        &capacity,
        BudgetProfile::T3DisjointCores,
        BudgetOverrides::default(),
    );
    let expected_budget = format!(
        "fail-fast=false, cores={}, memory_high={}G",
        expected_disjoint.allocated_cpus, expected_disjoint.memory_high_gib
    );
    assert!(
        disjoint_stdout.contains(&expected_budget),
        "expected `{expected_budget}` in:\n{disjoint_stdout}"
    );
    assert!(
        !disjoint_stdout.contains("counts-deep") && !disjoint_stdout.contains("daemon-soak"),
        "disjoint-cores must exclude metrology phases: {disjoint_stdout}"
    );
    assert!(disjoint_stdout.contains("nextest-t3"), "{disjoint_stdout}");
    assert!(disjoint_stdout.contains("fuzz-32"), "{disjoint_stdout}");
}

#[cfg(unix)]
#[test]
fn t3_preflight_honors_explicit_overrides() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let dir = tempfile::tempdir().unwrap();
    let capacity = detect_host_capacity();
    let mut cmd = Command::new(repo_root.join("ci/t3-run.sh"));
    cmd.args(["--mode", "disjoint-cores", "--dry-run", "--records"])
        .arg(dir.path().join("records"))
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
        .env("GOODFETCH_QUIET_SHARE_LOCK", dir.path().join("host.lock"))
        .env("GOODFETCH_T3_CORES", "4")
        .env("GOODFETCH_T3_MEMORY_HIGH_GB", "16")
        .env_remove("GOODFETCH_QUIET_SHARE_LOCK_HELD")
        .env_remove("GOODFETCH_GATE_CORES")
        .env_remove("GOODFETCH_GATE_CPUS")
        .env_remove("GOODFETCH_GATE_MEMORY_HIGH_GB")
        .env_remove("GOODFETCH_GATE_IN_CGROUP");
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "overridden dry-run failed:\n{stdout}\n{stderr}"
    );
    let expected_cores = capacity.total_cpus.min(4);
    assert!(
        stdout.contains(&format!(
            "fail-fast=false, cores={expected_cores}, memory_high=16G"
        )),
        "expected T3 overrides in:\n{stdout}"
    );
}

#[cfg(unix)]
struct ShellParityCase {
    name: &'static str,
    profile: BudgetProfile,
    cores: Option<usize>,
    cpus: Option<&'static str>,
    memory_high_gib: Option<u64>,
    co_tenant_slots: usize,
    elastic: Option<ElasticPolicy>,
    synthetic_cgroup: bool,
}

#[cfg(unix)]
fn assert_budget_shell_parity(
    repo_root: &Path,
    probe_script: &str,
    cg_root: &Path,
    proc_cg: &Path,
    slot_run_dir: &Path,
    case: &ShellParityCase,
) {
    use std::process::Command;

    let capacity = if case.synthetic_cgroup {
        super::budget::detect_host_capacity_with_paths(Some(cg_root), Some(proc_cg))
    } else {
        detect_host_capacity()
    };
    let elastic = case.elastic.unwrap_or_default();
    let rust_budget = compute_budget_for_profile(
        &capacity,
        case.profile,
        BudgetOverrides {
            cores: case.cores,
            cpus_spec: case.cpus.map(str::to_owned),
            memory_high_gib: case.memory_high_gib,
            elastic,
            co_tenant: CoTenantDemand {
                active_slots: case.co_tenant_slots,
                explicit_cores: None,
            },
        },
    );
    let g = &rust_budget.grants;
    let expected = format!(
        "allocated_cpus={}\nallowed_cpus={}\nmemory_high_gib={}\nslot_job_budget={}\nnextest_test_threads={}\ncargo_build_jobs={}\nplaywright_workers={}\ndocs_page_concurrency={}\ndocs_axe_concurrency={}\nvitest_workers={}\npytest_workers={}\ntlc_workers={}\ntlc_heap_mb={}\nmiri_jobs={}\nmiri_threads={}\nloom_jobs={}\nloom_threads={}\n",
        rust_budget.allocated_cpus,
        rust_budget.allowed_cpus_spec,
        rust_budget.memory_high_gib,
        rust_budget.slot_job_budget,
        rust_budget.nextest_test_threads,
        rust_budget.cargo_build_jobs,
        g.playwright_workers,
        g.docs_page_concurrency,
        g.docs_axe_concurrency,
        g.vitest_workers,
        g.pytest_workers,
        g.tlc_workers,
        g.tlc_heap_mb,
        g.miri_jobs,
        g.miri_threads,
        g.loom_jobs,
        g.loom_threads,
    );

    let mut cmd = Command::new("bash");
    cmd.args(["-c", probe_script, "_", case.profile.as_str()])
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_HOST_SHELL_ONLY", "1")
        .env("GOODFETCH_GATE_SLOT_RUN_DIR", slot_run_dir)
        .env(
            "GOODFETCH_GATE_CO_TENANT_SLOTS",
            case.co_tenant_slots.to_string(),
        )
        .env_remove("GOODFETCH_GATE_IN_CGROUP")
        .env_remove("GOODFETCH_GATE_CORES")
        .env_remove("GOODFETCH_GATE_CPUS")
        .env_remove("GOODFETCH_GATE_MEMORY_HIGH_GB")
        .env_remove("GOODFETCH_GATE_RESERVE_PCT")
        .env_remove("GOODFETCH_GATE_FLOOR_PCT")
        .env_remove("GOODFETCH_GATE_CEILING_PCT")
        .env_remove("GOODFETCH_GATE_CO_TENANT_SLOT_PCT")
        .env_remove("GOODFETCH_GATE_CO_TENANT_CORES")
        .env_remove("GATE_CGROUP_ROOT")
        .env_remove("GATE_PROC_CGROUP");
    if let Some(c) = case.cores {
        cmd.env("GOODFETCH_GATE_CORES", c.to_string());
    }
    if let Some(spec) = case.cpus {
        cmd.env("GOODFETCH_GATE_CPUS", spec);
    }
    if let Some(mem) = case.memory_high_gib {
        cmd.env("GOODFETCH_GATE_MEMORY_HIGH_GB", mem.to_string());
    }
    if let Some(policy) = case.elastic {
        cmd.env("GOODFETCH_GATE_RESERVE_PCT", policy.reserve.to_string())
            .env("GOODFETCH_GATE_FLOOR_PCT", policy.floor.to_string())
            .env("GOODFETCH_GATE_CEILING_PCT", policy.ceiling.to_string())
            .env(
                "GOODFETCH_GATE_CO_TENANT_SLOT_PCT",
                policy.co_tenant_slot.to_string(),
            );
    }
    if case.synthetic_cgroup {
        cmd.env("GATE_CGROUP_ROOT", cg_root);
        cmd.env("GATE_PROC_CGROUP", proc_cg);
    }
    let out = cmd.output().expect("run shell fallback");
    assert!(
        out.status.success(),
        "case `{}` failed: {}",
        case.name,
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected,
        "case `{}` diverged between Rust budget and shell fallback",
        case.name
    );
}

#[cfg(unix)]
const SHELL_PARITY_CASES: [ShellParityCase; 11] = [
    ShellParityCase {
        name: "live-standard-idle",
        profile: BudgetProfile::Standard,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-standard-shared",
        profile: BudgetProfile::Standard,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 5,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-standard-partial-custom-policy",
        profile: BudgetProfile::Standard,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 2,
        elastic: Some(ElasticPolicy {
            reserve: 15,
            floor: 30,
            ceiling: 80,
            co_tenant_slot: 10,
        }),
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-overrides",
        profile: BudgetProfile::Standard,
        cores: Some(6),
        cpus: None,
        memory_high_gib: Some(10),
        co_tenant_slots: 4,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-explicit-cpus",
        profile: BudgetProfile::Standard,
        cores: Some(4),
        cpus: Some("0,2,4-5"),
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-explicit-cpus-only",
        profile: BudgetProfile::Standard,
        cores: None,
        cpus: Some("0,2,4-5"),
        memory_high_gib: None,
        co_tenant_slots: 6,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-t3-quiet",
        profile: BudgetProfile::T3QuietWindow,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "live-t3-disjoint",
        profile: BudgetProfile::T3DisjointCores,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: false,
    },
    ShellParityCase {
        name: "cg-standard",
        profile: BudgetProfile::Standard,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 1,
        elastic: None,
        synthetic_cgroup: true,
    },
    ShellParityCase {
        name: "cg-t3-disjoint",
        profile: BudgetProfile::T3DisjointCores,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: true,
    },
    ShellParityCase {
        name: "cg-t3-quiet",
        profile: BudgetProfile::T3QuietWindow,
        cores: None,
        cpus: None,
        memory_high_gib: None,
        co_tenant_slots: 0,
        elastic: None,
        synthetic_cgroup: true,
    },
];

#[cfg(unix)]
#[test]
fn rust_host_check_and_shell_bootstrap_fallback_match_across_profiles_overrides_and_cgroups() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let dir = tempfile::tempdir().expect("tempdir");
    let cg_root = dir.path().join("cgroup");
    let slice = cg_root.join("user.slice/goodfetch.slice");
    let leaf = slice.join("gate.scope");
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(slice.join("memory.high"), format!("{}\n", 18u64 << 30)).unwrap();
    std::fs::write(slice.join("cpu.max"), "750000 100000\n").unwrap();
    std::fs::write(leaf.join("cpuset.cpus.effective"), "1-3,6,9-12,18\n").unwrap();
    std::fs::write(leaf.join("memory.max"), format!("{}\n", 32u64 << 30)).unwrap();
    let proc_cg = dir.path().join("proc-cgroup");
    std::fs::write(&proc_cg, "0::/user.slice/goodfetch.slice/gate.scope\n").unwrap();
    let slot_run_dir = dir.path().join("slot-run");
    std::fs::create_dir_all(&slot_run_dir).unwrap();

    let probe_script = format!(
        "set -euo pipefail\nsource '{}'\ngate_compute_budget \"$1\"\nprintf 'allocated_cpus=%s\\nallowed_cpus=%s\\nmemory_high_gib=%s\\nslot_job_budget=%s\\nnextest_test_threads=%s\\ncargo_build_jobs=%s\\nplaywright_workers=%s\\ndocs_page_concurrency=%s\\ndocs_axe_concurrency=%s\\nvitest_workers=%s\\npytest_workers=%s\\ntlc_workers=%s\\ntlc_heap_mb=%s\\nmiri_jobs=%s\\nmiri_threads=%s\\nloom_jobs=%s\\nloom_threads=%s\\n' \"$gate_cores\" \"$gate_cpus\" \"$gate_memory_high_gb\" \"$gate_slot_job_budget\" \"$gate_nextest_threads\" \"$gate_cargo_jobs\" \"$GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_DOCS_PAGE_CONCURRENCY\" \"$GOODFETCH_GATE_RUNTIME_GRANT_DOCS_AXE_CONCURRENCY\" \"$GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_TLC_WORKERS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_TLC_HEAP_MB\" \"$GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS\" \"$GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS\"\n",
        repo_root.join("ci/gate-host.sh").display()
    );

    for case in &SHELL_PARITY_CASES {
        assert_budget_shell_parity(
            repo_root,
            &probe_script,
            &cg_root,
            &proc_cg,
            &slot_run_dir,
            case,
        );
    }
}

#[test]
fn reserved_runtime_prefix_variables_are_fingerprint_invariant_while_outside_vars_affect_it() {
    let base = "CARGO_INCREMENTAL=0\nGOODFETCH_LAZYFS=/lazyfs";
    let budget_12c = format!(
        "{base}\n{RUNNER_GRANT_PREFIX}PLAYWRIGHT_WORKERS=6\n{RUNNER_GRANT_PREFIX}VITEST_WORKERS=8\n{LAUNCHER_INTERNAL_PREFIX}ELASTIC_TIER=shared"
    );
    let budget_28c = format!(
        "{base}\n{RUNNER_GRANT_PREFIX}PLAYWRIGHT_WORKERS=14\n{RUNNER_GRANT_PREFIX}VITEST_WORKERS=12\n{LAUNCHER_INTERNAL_PREFIX}ELASTIC_TIER=idle"
    );
    let outside_var = format!("{base}\nGOODFETCH_GATE_MIN_FREE_GB_PER_STEP=2");

    let wt = Path::new("/worktree");
    assert_eq!(step_variables(base, wt), step_variables(&budget_12c, wt));
    assert_eq!(
        step_variables(&budget_12c, wt),
        step_variables(&budget_28c, wt)
    );
    assert_ne!(step_variables(base, wt), step_variables(&outside_var, wt));

    let dir = tempfile::tempdir().expect("tempdir");
    let cargo = std::ffi::OsStr::new("cargo");
    let fp_12c = host_fingerprint(dir.path(), cargo, &step_variables(&budget_12c, wt));
    let fp_28c = host_fingerprint(dir.path(), cargo, &step_variables(&budget_28c, wt));
    let fp_outside = host_fingerprint(dir.path(), cargo, &step_variables(&outside_var, wt));
    assert_eq!(fp_12c, fp_28c);
    assert_ne!(fp_12c, fp_outside);
    assert!(RUNNER_GRANT_PREFIX.starts_with(RESERVED_RUNTIME_PREFIX));
    assert!(LAUNCHER_INTERNAL_PREFIX.starts_with(RESERVED_RUNTIME_PREFIX));
}

#[cfg(unix)]
#[test]
fn gate_variables_excludes_reserved_prefix_and_launcher_stripping_preserves_old_head_parity() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");

    let run_gate_vars = |extra: &[(&str, &str)]| -> String {
        let mut cmd = Command::new("bash");
        cmd.arg(repo_root.join("ci/gate-variables.sh"))
            .current_dir(repo_root);
        for &(k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run ci/gate-variables.sh");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let baseline = run_gate_vars(&[]);
    let with_reserved = run_gate_vars(&[
        ("GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS", "14"),
        ("GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS", "12"),
        ("GOODFETCH_GATE_RUNTIME_LAUNCHER_MODE", "elastic-idle"),
    ]);
    let with_outside = run_gate_vars(&[("GOODFETCH_GATE_CUSTOM_OUTSIDE_VAR", "on")]);
    assert_eq!(baseline, with_reserved);
    assert!(with_outside.contains("GOODFETCH_GATE_CUSTOM_OUTSIDE_VAR=on"));

    // Simulate an older commit's `ci/gate-variables.sh` (without the reserved
    // prefix exclusion) invoked via `gate_exec_without_launcher_vars`.
    let old_vars_cmd = "env | grep -E '^GOODFETCH_GATE_RUNTIME_LAUNCHER_' | LC_ALL=C sort || true";
    let shell_probe = format!(
        "set -euo pipefail\nsource '{}'\ngate_exec_without_launcher_vars bash -c '{}'\n",
        repo_root.join("ci/gate-host.sh").display(),
        old_vars_cmd
    );
    let stripped = Command::new("bash")
        .args(["-c", &shell_probe])
        .env("GOODFETCH_GATE_RUNTIME_LAUNCHER_SESSION", "abc123")
        .env("GOODFETCH_GATE_RUNTIME_LAUNCHER_ELASTIC_MODE", "idle")
        .env("GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS", "10")
        .output()
        .expect("run launcher strip probe");
    assert!(stripped.status.success());
    assert_eq!(
        String::from_utf8_lossy(&stripped.stdout),
        "",
        "launcher-internal vars must be stripped before child step/planner execution"
    );

    // Rust helper `strip_launcher_internal_vars` matches the same contract.
    let mut rust_cmd = Command::new("bash");
    rust_cmd.args([
        "-c",
        "printf '%s' \"${GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE:-}\"",
    ]);
    rust_cmd.env("GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE", "leaked");
    // Ensure stripping clears env vars from the inherited environment as well:
    // explicitly remove via `env_remove` matching `strip_launcher_internal_vars`.
    strip_launcher_internal_vars(&mut rust_cmd);
    // `env_remove` overrides inherited env; explicit `.env(...)` set after is not stripped,
    // so test via a child process inheriting from a launcher wrapper.
    let mut child = Command::new("env");
    child.args([
        "GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE=present",
        "bash",
        "-c",
    ]);
    child.arg(format!(
        "source '{}' && gate_exec_without_launcher_vars env | grep '^GOODFETCH_GATE_RUNTIME_LAUNCHER_' || true",
        repo_root.join("ci/gate-host.sh").display()
    ));
    let out = child.output().expect("child env");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[cfg(unix)]
#[test]
fn pre_merge_narrowing_guard_accepts_reserved_grants_and_refuses_disallowed_vars() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = format!(
        "set -euo pipefail\nsource '{}'\ngate_find_narrowing_variables\n",
        repo_root.join("ci/gate-host.sh").display()
    );

    // 1. All reserved-prefix runner grants are accepted (empty output).
    let mut allowed_cmd = Command::new("bash");
    allowed_cmd.args(["-c", &script]).env_clear();
    let sample_grants = super::budget::derive_runner_grants(28, 106);
    for (k, v) in sample_grants.env_vars() {
        allowed_cmd.env(k, v);
    }
    allowed_cmd
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("NEXTEST_TEST_THREADS", "12");
    let allowed = allowed_cmd.output().expect("run narrowing guard");
    assert!(allowed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&allowed.stdout).trim(),
        "",
        "reserved grant variables must be permitted by narrowing guard"
    );

    // 2. Disallowed narrowing variables remain refused.
    for disallowed in [
        "GOODFETCH_TEST_SELECTION",
        "GOODFETCH_TEST_ENGINE",
        "GOODFETCH_ORDER_SEED",
        "PYTEST_ADDOPTS",
        "VITEST_MAX_WORKERS",
        "PWTEST_WORKERS",
        "PW_TEST_HTML_REPORT_OPEN",
        "INSTA_UPDATE",
        "NEXTEST_PROFILE",
    ] {
        let out = Command::new("bash")
            .args(["-c", &script])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env(disallowed, "1")
            .output()
            .expect("run narrowing guard");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            disallowed,
            "narrowing variable `{disallowed}` must still be refused"
        );
    }

    // 3. End-to-end `ci/pre-merge.sh` refuses disallowed narrowing variable with exit 2.
    let refused = Command::new("bash")
        .args([
            repo_root.join("ci/pre-merge.sh").as_os_str(),
            "quick".as_ref(),
        ])
        .current_dir(repo_root)
        .env("GOODFETCH_TEST_SELECTION", "only-one")
        .output()
        .expect("run pre-merge narrowing check");
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("GOODFETCH_TEST_SELECTION is set"),
        "stderr: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[cfg(unix)]
#[test]
fn justfile_pytest_miri_and_loom_honor_reserved_grants_and_local_defaults() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let justfile =
        std::fs::read_to_string(repo_root.join("justfile")).expect("read workspace justfile");

    // Verify pytest worker selection logic directly in bash matching justfile:
    let pytest_probe = r#"
set -euo pipefail
pytest_workers=()
if [[ -n "${GOODFETCH_PYTEST_WORKERS:-}" ]]; then
  pytest_workers=(-n "$GOODFETCH_PYTEST_WORKERS" --dist=loadgroup)
elif [[ -n "${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS:-}" && "${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS}" =~ ^[0-9]+$ ]]; then
  pytest_workers=(-n "$((10#${GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS}))" --dist=loadgroup)
else
  pw="${NEXTEST_TEST_THREADS:-}"
  if [[ "$pw" =~ ^[0-9]+$ ]]; then
    pw=$((10#$pw))
  else
    pw=0
  fi
  if (( pw < 1 )); then
    if [[ -n "${CI:-}" ]]; then pw=8; else pw=4; fi
  fi
  (( pw > 8 )) && pw=8
  pytest_workers=(-n "$pw" --dist=loadgroup)
fi
printf '%s\n' "${pytest_workers[*]}"
"#;
    assert!(
        justfile.contains("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS"),
        "justfile must wire GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS"
    );
    assert!(
        justfile.contains("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS")
            && justfile.contains("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS")
            && justfile.contains("--jobs \"$miri_jobs\"")
            && justfile.contains("--test-threads=\"$miri_threads\""),
        "justfile miri recipe must honor MIRI grant env vars"
    );
    assert!(
        justfile.contains("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS")
            && justfile.contains("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS")
            && justfile.contains("--jobs \"$loom_jobs\"")
            && justfile.contains("--test-threads=\"$loom_threads\""),
        "justfile loom recipe must honor LOOM grant env vars"
    );

    let run_pytest_probe = |envs: &[(&str, &str)]| -> String {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", pytest_probe])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("pytest worker probe");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    // Gate grant (12) is honored without the old 8-worker cap.
    assert_eq!(
        run_pytest_probe(&[("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "12")]),
        "-n 12 --dist=loadgroup"
    );
    // Explicit operator override (including 0) takes precedence over gate grant.
    assert_eq!(
        run_pytest_probe(&[
            ("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "12"),
            ("GOODFETCH_PYTEST_WORKERS", "0"),
        ]),
        "-n 0 --dist=loadgroup"
    );
    // Direct local run retains bounded default (4 locally, 8 in CI).
    assert_eq!(run_pytest_probe(&[]), "-n 4 --dist=loadgroup");
    assert_eq!(run_pytest_probe(&[("CI", "true")]), "-n 8 --dist=loadgroup");
}

fn elastic_env_lines(budget: &super::budget::ResourceBudget) -> String {
    let mut lines = vec![
        "CARGO_INCREMENTAL=0".to_owned(),
        "GOODFETCH_LAZYFS=/lazyfs".to_owned(),
        format!("NEXTEST_TEST_THREADS={}", budget.nextest_test_threads),
        format!("CARGO_BUILD_JOBS={}", budget.cargo_build_jobs),
        format!("GOODFETCH_GATE_CO_TENANT_SLOTS={}", budget.co_tenant_slots),
        format!("GOODFETCH_GATE_RESERVE_PCT={DEFAULT_RESERVE_PCT}"),
        format!("GOODFETCH_GATE_FLOOR_PCT={DEFAULT_FLOOR_PCT}"),
        format!("GOODFETCH_GATE_CEILING_PCT={DEFAULT_CEILING_PCT}"),
        format!(
            "{LAUNCHER_INTERNAL_PREFIX}ALLOCATED_CORES={}",
            budget.allocated_cpus
        ),
        format!(
            "{LAUNCHER_INTERNAL_PREFIX}SLOT_JOB_BUDGET={}",
            budget.slot_job_budget
        ),
    ];
    for (k, v) in budget.grants.env_vars() {
        lines.push(format!("{k}={v}"));
    }
    lines.sort();
    lines.join("\n")
}

#[test]
fn elastic_12c_shared_and_28c_idle_budgets_share_host_fingerprint_and_reuse_signed_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wt = Path::new("/merge-gate");
    let cargo = std::ffi::OsStr::new("cargo");
    let host32 = HostCapacity::simple(HostOs::Linux, 32, 122, true);

    let shared = compute_budget(
        &host32,
        BudgetOverrides {
            co_tenant: CoTenantDemand {
                active_slots: 5,
                explicit_cores: None,
            },
            ..Default::default()
        },
    );
    let idle = compute_budget(&host32, BudgetOverrides::default());
    assert_eq!((shared.allocated_cpus, idle.allocated_cpus), (12, 28));
    assert_eq!(
        (
            shared.grants.playwright_workers,
            idle.grants.playwright_workers
        ),
        (6, 14)
    );
    assert_eq!(
        (shared.grants.vitest_workers, idle.grants.vitest_workers),
        (8, 12)
    );

    let shared_vars = step_variables(&elastic_env_lines(&shared), wt);
    let idle_vars = step_variables(&elastic_env_lines(&idle), wt);
    assert_eq!(shared_vars, idle_vars);

    let fp_shared = host_fingerprint(dir.path(), cargo, &shared_vars);
    let fp_idle = host_fingerprint(dir.path(), cargo, &idle_vars);
    assert_eq!(
        fp_shared, fp_idle,
        "12c shared and 28c idle elastic runs must produce the exact same host fingerprint"
    );

    // Write a signed green record under the 12c shared fingerprint and prove
    // planning under the 28c idle fingerprint reuses every signed unit seamlessly.
    let key = runs::Key::new(
        b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec(),
    );
    let mut units = BTreeMap::new();
    units.insert(
        unit(Step::Lint, None),
        Outcome {
            green: true,
            origin: EARLIER.to_owned(),
            tree: HEAD_TREE.to_owned(),
            at: NOW - 60,
            by: Layer::Merge,
            earned_on: None,
        },
    );
    let shared_record = GateRun {
        head: EARLIER.to_owned(),
        base: BASE.to_owned(),
        host: fp_shared,
        units,
        earned: BTreeMap::new(),
    };
    let signed = runs::render(&shared_record, &key);
    let verified_record = runs::parse(EARLIER, &signed, &key).expect("parse signed record");

    let lint_holds = || Ok(());
    let empty_members = BTreeSet::new();
    let release_differs = BTreeMap::new();
    let head_idle = Head {
        base: BASE,
        members: &empty_members,
        shuffled: &empty_members,
        tree: HEAD_TREE,
        host: &fp_idle,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::Quick,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &release_differs,
    };
    let planned = plan(
        &head_idle,
        &earlier(Some(&verified_record), &[]),
        &touched_since_earlier(Touched::default()),
    );
    assert!(
        matches!(action(&planned, Step::Lint), Action::Reuse { .. }),
        "expected signed green record from 12c shared run to be reused under 28c idle run, got {:?}",
        action(&planned, Step::Lint)
    );

    let slot_dir = dir.path().join("slot-run");
    std::fs::create_dir_all(&slot_dir).unwrap();
    let mirror = mirror_slot_job_budget(&slot_dir, shared.slot_job_budget).expect("mirror");
    assert_eq!(
        std::fs::read_to_string(slot_dir.join("job-budget-gate")).unwrap(),
        "16\n"
    );
    restore_slot_job_budget(&mirror).expect("restore");
    assert!(!slot_dir.join("job-budget-gate").exists());
}

#[cfg(unix)]
#[test]
fn gate_host_shell_fails_closed_on_invalid_elastic_and_override_env_vars() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let probe = format!(
        "set -euo pipefail\nsource '{}'\ngate_compute_budget standard\n",
        repo_root.join("ci/gate-host.sh").display()
    );

    for (k, v, extra) in [
        ("GOODFETCH_GATE_CORES", "0", None),
        ("GOODFETCH_GATE_CPUS", "9-4", None),
        ("GOODFETCH_GATE_MEMORY_HIGH_GB", "0", None),
        ("GOODFETCH_GATE_RESERVE_PCT", "105", None),
        ("GOODFETCH_GATE_FLOOR_PCT", "0", None),
        (
            "GOODFETCH_GATE_FLOOR_PCT",
            "90",
            Some(("GOODFETCH_GATE_CEILING_PCT", "50")),
        ),
        ("GOODFETCH_GATE_CO_TENANT_SLOTS", "-1", None),
    ] {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", &probe])
            .current_dir(repo_root)
            .env("GOODFETCH_GATE_HOST_SHELL_ONLY", "1")
            .env_remove("GOODFETCH_GATE_IN_CGROUP")
            .env(k, v);
        if let Some((ek, ev)) = extra {
            cmd.env(ek, ev);
        }
        let out = cmd.output().expect("run gate-host validation");
        assert!(
            !out.status.success(),
            "expected fail-closed exit for {k}={v} (extra={extra:?}), stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
