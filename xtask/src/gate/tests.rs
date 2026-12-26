//! The incremental gate's choice, as named cases: an earlier run's record,
//! what the change since each recorded head reaches, and the steps and
//! members this run reruns. The local gate is repository tooling, so the
//! module declares no Feature.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use rstest::rstest;

use super::budget::detect_host_capacity_with_paths;
use super::circuit_breaker::{
    self, BreakerDecision, BreakerInput, InfraFault, MAX_FAILING_PACKAGES, MAX_NEW_FAILING_TESTS,
    TripReason,
};
use super::host::{
    BudgetOverrides, BudgetProfile, CONCURRENCY_VARIABLES, CoTenantDemand, DEFAULT_CEILING_PCT,
    DEFAULT_FLOOR_PCT, DEFAULT_MIN_FREE_GB, DEFAULT_RESERVE_PCT, ElasticPolicy, FingerprintInput,
    HostCapacity, HostOs, IsolationMode, LAUNCHER_INTERNAL_PREFIX, RESERVED_RUNTIME_PREFIX,
    RUNNER_GRANT_PREFIX, check_quiet_share_lock, compute_budget, compute_budget_for_profile,
    detect_host_capacity, diff_inputs, fingerprint_from_inputs, host_fingerprint,
    host_fingerprint_details, mirror_slot_job_budget, restore_slot_job_budget, step_variables,
    worktree,
};
use super::plan::{
    Action, Earlier, EarnedPasses, GLOBAL_CI_FILES, GateRun, Head, Layer, LintReads, LocalAncestor,
    MAX_AGE, Outcome, Pin, Planned, Status, StepScope, StepScopeKind, Touched, UNOWNED, XTASK,
    gate_input, hosted_fingerprint, is_gate_input_path, is_global_ci_file, narrowed, plan,
    scoped_ancestor, unit,
};
use super::steps::{self, Form, Kind, Owner, Reach, Step, entries};
use super::{plan_value, render, runs};
use crate::affected::{Job, RepoPath};
use crate::gate_narrowed;
use crate::git;
use crate::justfile::Justfile;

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
        status: Status::Pass,
        origin: origin.to_owned(),
        tree: format!("{origin}-tree"),
        at: NOW - 60,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
        scoped_from: None,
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
        closed: true,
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
        change_selects_docs: true,
    };
    let prev = local_chain(record);
    plan(&head, &earlier(&prev, &[]), touched)
}

/// The CI image and repository every case's head pins.
const PIN: Pin<'static> = Pin {
    image: IMAGE,
    repository: REPOSITORY,
};
const IMAGE: &str = "image";
const REPOSITORY: &str = "goodfetch/goodfetch";

fn local_chain(record: Option<&GateRun>) -> Vec<LocalAncestor> {
    record
        .cloned()
        .map(LocalAncestor::Record)
        .into_iter()
        .collect()
}

/// The earlier runs of a case: the local `previous` chain, and the `hosted` runs.
fn earlier<'a>(previous: &'a [LocalAncestor], hosted: &'a [GateRun]) -> Earlier<'a> {
    Earlier {
        previous,
        no_previous: "no earlier run",
        hosted,
        host_diffs: None,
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
        change_selects_docs: true,
    };
    let prev = local_chain(Some(record));
    plan(
        &head,
        &earlier(&prev, &[]),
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
            | Action::Red { .. }
            | Action::NotReached { .. } => {}
        }
    }
    (full, part)
}

/// The checks every run on another tree reruns, whatever the change.
const ALWAYS: [&str; 13] = [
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
];

#[test]
fn a_variable_only_the_launcher_reads_is_not_one_of_the_steps() {
    let launched = "CARGO_INCREMENTAL=0\nGOODFETCH_DOCS_SAMPLES_EXTRACTED=1\nGOODFETCH_EVIDENCE_CHUNK=chunk-1\nGOODFETCH_EVIDENCE_DIR=target/gate-evidence/001-t2\nGOODFETCH_EVIDENCE_STEP=t2-suite\nGOODFETCH_GATE_CGROUP=auto\nGOODFETCH_GATE_CGROUP_DIR=/sys/fs/cgroup/gate\nGOODFETCH_GATE_CORES=12\nGOODFETCH_GATE_CPUS=0-11\nGOODFETCH_GATE_FAIL_FAST=1\nGOODFETCH_GATE_FULL=1\nGOODFETCH_GATE_IN_CGROUP=1\nGOODFETCH_GATE_KEY=/keys/gate.key\nGOODFETCH_GATE_MEMORY_HIGH_GB=45\nGOODFETCH_GATE_MIN_FREE_GB=65\nGOODFETCH_GATE_NO_RESUME=1\nGOODFETCH_GATE_RECORDS=/records\nGOODFETCH_GATE_LAYER=backstop\nGOODFETCH_GATE_T2_CHUNK_SIZE=1\nGOODFETCH_GATE_TIMINGS=/tmp/goodfetch-gate-timings.jsonl\nGOODFETCH_GATE_TIMING_FILE=/tmp/timings.tsv\nGOODFETCH_LAZYFS=/lazyfs\nGOODFETCH_PERF_PULL_REQUEST=/merge-gate/target/perf-pull-request.json\nGOODFETCH_PYTEST_WORKERS=4\nGOODFETCH_QUICK_BASE=origin/spec\nGOODFETCH_QUIET_SHARE_LOCK=/locks/bench.lock\nGOODFETCH_QUIET_SHARE_LOCK_HELD=1\nGOODFETCH_RESULTS_DIR=/vol/results\nGOODFETCH_STEPS_DIR=/steps\nGOODFETCH_STEP=lint\nGOODFETCH_T3_CORES=16\nGOODFETCH_T3_MEMORY_HIGH_GB=64\nGOODFETCH_T3_MODE=disjoint-cores\nGOODFETCH_T3_STATE=/vol/t3-state.json";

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
fn host_fingerprint_is_reproduced_from_digest_table_without_leaking_values() {
    let dir = tempfile::tempdir().unwrap();
    let sentinel = "SENTINEL_RAW_ENV_VALUE_DO_NOT_PERSIST";
    let base_env = format!(
        "CARGO_INCREMENTAL=0\nMY_SENTINEL_VAR={sentinel}\nGOODFETCH_GATE_CORES=12\nGOODFETCH_STEP=lint\nNEXTEST_TEST_THREADS=12"
    );
    let excluded_changed = format!(
        "CARGO_INCREMENTAL=0\nMY_SENTINEL_VAR={sentinel}\nGOODFETCH_GATE_CORES=8\nGOODFETCH_STEP=perf\nNEXTEST_TEST_THREADS=4"
    );
    let cargo = std::ffi::OsStr::new("cargo");
    let first = host_fingerprint_details(dir.path(), cargo, &step_variables(&base_env, dir.path()));
    let second = host_fingerprint_details(
        dir.path(),
        cargo,
        &step_variables(&excluded_changed, dir.path()),
    );

    assert_eq!(
        fingerprint_from_inputs(&first.inputs),
        first.fingerprint,
        "host fingerprint must be deterministically reproduced from its digest table"
    );
    assert_eq!(first.inputs, second.inputs);
    assert_eq!(first.fingerprint, second.fingerprint);
    assert!(
        first
            .inputs
            .iter()
            .any(|entry| entry.name == "env:MY_SENTINEL_VAR"),
        "expected env:MY_SENTINEL_VAR in {:?}",
        first.inputs
    );
    for entry in &first.inputs {
        assert!(
            !entry.name.contains(sentinel) && !entry.digest.contains(sentinel),
            "raw env value must never appear in digest table: {entry:?}"
        );
        assert_eq!(entry.digest.len(), 64, "expected sha256 hex: {entry:?}");
    }
}

#[test]
fn diff_inputs_names_exact_changed_added_and_removed_keys() {
    let before = vec![
        FingerprintInput {
            name: "probe:rustc".to_owned(),
            digest: "a".repeat(64),
        },
        FingerprintInput {
            name: "env:CI".to_owned(),
            digest: "b".repeat(64),
        },
        FingerprintInput {
            name: "env:REMOVED".to_owned(),
            digest: "c".repeat(64),
        },
    ];
    let after = vec![
        FingerprintInput {
            name: "probe:rustc".to_owned(),
            digest: "a".repeat(64),
        },
        FingerprintInput {
            name: "env:CI".to_owned(),
            digest: "d".repeat(64),
        },
        FingerprintInput {
            name: "env:ADDED".to_owned(),
            digest: "e".repeat(64),
        },
    ];

    assert_eq!(
        diff_inputs(&before, &after),
        vec![
            "env:ADDED".to_owned(),
            "env:CI".to_owned(),
            "env:REMOVED".to_owned(),
        ]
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

/// Relative environment values that happen to match directory names at the
/// repository root (`ci`, `xtask`, `target`) must never be canonicalized
/// against CWD into `<worktree>/...` (host fingerprint regression).
#[test]
fn relative_env_values_matching_repo_folders_stay_unchanged() {
    let wt = worktree(Path::new(".")).expect("the current folder");
    let vars = "CARGO_TARGET_DIR=target\nNEXTEST_PROFILE=ci\nRUST_LOG=xtask";

    assert_eq!(step_variables(vars, &wt), vars);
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

#[cfg(unix)]
#[test]
fn quiet_share_lock_check_retries_transient_shared_lock_without_holder() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");
    std::fs::write(&lock_path, "").expect("create lock");

    let mut holder = Command::new("perl")
        .args([
            "-MFcntl=:flock",
            "-MTime::HiRes=usleep",
            "-e",
            "open(my $fh, '+<', $ARGV[0]) or die $!; flock($fh, LOCK_SH) or die $!; $| = 1; print \"LOCKED\\n\"; usleep(300_000);",
        ])
        .arg(&lock_path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn LOCK_SH holder");

    let mut line = String::new();
    std::io::BufReader::new(holder.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("read LOCKED");
    assert_eq!(line.trim(), "LOCKED");

    check_quiet_share_lock(&lock_path)
        .expect("transient LOCK_SH without .holder must succeed after backoff");

    let status = holder.wait().expect("reap holder");
    assert!(status.success());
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
            status: Status::Fail,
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
    let mut expected = BTreeSet::from(ALWAYS);
    // T3 (`Form::All`) always bypasses cached docs-site accessibility verdicts (`N3`, #4340).
    expected.insert("docs-site-axe");
    assert_eq!(full, expected);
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
    expected.extend(["docs-site-axe", "linux", "visual"]);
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

/// Shared pre-merge bootstrap recipes whose inputs reach every gate step
/// regardless of form (`All`, `T2`, `Quick`, `Preflight`).
const BOOTSTRAP_RECIPES: [&str; 5] = [
    "pre-merge",
    "_gate-plan",
    "_gate-record",
    "_gate-close",
    "_os-services",
];

/// Every gate form Guard v2 validates against the narrowing map.
const GUARD_FORMS: [Form; 5] = [
    Form::All,
    Form::T2,
    Form::Quick,
    Form::Preflight,
    Form::Docs,
];

/// Splits a shell line into command segments and strips pure diagnostic
/// (`echo`/`printf`/`skip`) output while preserving any `$(...)` command
/// substitutions inside them.
fn executable_shell_code(line: &str) -> String {
    let mut kept = Vec::new();
    for segment in split_shell_segments(line) {
        let trimmed = segment.trim();
        let first = trimmed.split_whitespace().next().unwrap_or("");
        if matches!(first, "echo" | "printf" | "skip") {
            kept.extend(command_substitutions(trimmed));
        } else if !trimmed.is_empty() {
            kept.push(trimmed.to_owned());
        }
    }
    kept.join("\n")
}

/// Splits `line` on unquoted `&&`, `||`, and `;` command separators.
fn split_shell_segments(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(q) => {
                if byte == b'\\' && q == b'"' && index + 1 < bytes.len() {
                    index += 2;
                    continue;
                }
                if byte == q {
                    quote = None;
                }
                index += 1;
            }
            None => match byte {
                b'\'' | b'"' => {
                    quote = Some(byte);
                    index += 1;
                }
                b'\\' if index + 1 < bytes.len() => {
                    index += 2;
                }
                b';' => {
                    segments.push(&line[start..index]);
                    index += 1;
                    start = index;
                }
                b'&' if bytes.get(index + 1) == Some(&b'&') => {
                    segments.push(&line[start..index]);
                    index += 2;
                    start = index;
                }
                b'|' if bytes.get(index + 1) == Some(&b'|') => {
                    segments.push(&line[start..index]);
                    index += 2;
                    start = index;
                }
                _ => index += 1,
            },
        }
    }
    segments.push(&line[start..]);
    segments
}

/// Extracts top-level `$(...)` command substitution bodies from `text`.
fn command_substitutions(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'$' && bytes[index + 1] == b'(' {
            let start = index + 2;
            let mut depth = 1usize;
            let mut cursor = start;
            while cursor < bytes.len() && depth > 0 {
                match bytes[cursor] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                cursor += 1;
            }
            if depth == 0 {
                found.push(text[start..cursor - 1].to_owned());
                index = cursor;
                continue;
            }
        }
        index += 1;
    }
    found
}

fn is_path_char(character: char) -> bool {
    character.is_alphanumeric() || ['_', '.', '/', '-'].contains(&character)
}

/// Resolves `rel` against `base_dir` (POSIX `/`-separated) and returns it if it
/// lands under `ci/`.
fn resolve_relative_ci_path(base_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base_dir
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let resolved = parts.join("/");
    resolved.starts_with("ci/").then_some(resolved)
}

/// The `ci/` paths `text` names directly, plus sibling/relative paths resolved
/// from `$here/...`, `${here}/...`, `$dir/...`, `${dir}/...`, and
/// `$(dirname ...)/...` when scanning a script under `script_path`.
fn ci_paths(text: &str, script_path: Option<&str>) -> BTreeSet<String> {
    let mut paths: BTreeSet<String> = text
        .match_indices("ci/")
        .map(|(start, _)| {
            text[start..]
                .chars()
                .take_while(|character| is_path_char(*character))
                .collect::<String>()
                .trim_end_matches('.')
                .to_owned()
        })
        .filter(|path| path.len() > "ci/".len())
        .collect();

    if let Some(base_dir) = script_path.and_then(|script| script.rsplit_once('/').map(|(d, _)| d)) {
        const PREFIXES: [&str; 6] = [
            "$here/",
            "${here}/",
            "$dir/",
            "${dir}/",
            "$(dirname \"$0\")/",
            "$(dirname \"${BASH_SOURCE[0]}\")/",
        ];
        for prefix in PREFIXES {
            for (start, _) in text.match_indices(prefix) {
                let rel: String = text[start + prefix.len()..]
                    .chars()
                    .take_while(|character| is_path_char(*character))
                    .collect();
                let rel = rel.trim_end_matches('.');
                if !rel.is_empty()
                    && let Some(resolved) = resolve_relative_ci_path(base_dir, rel)
                {
                    paths.insert(resolved);
                }
            }
        }
    }

    paths
}

/// Recipe namepaths invoked via `just`, `$just`, `$JUST`, or
/// `{{just_executable()}}` in executable shell code `text`.
fn just_calls(text: &str, justfile: &Justfile) -> Vec<String> {
    let mut calls = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line
            .split(|character: char| {
                character.is_whitespace() || [';', '|', '&', '\'', '"', '`'].contains(&character)
            })
            .map(|token| {
                let mut trimmed = token;
                loop {
                    if let Some(rest) = trimmed.strip_prefix("$(") {
                        trimmed = rest;
                    } else if let Some(rest) = trimmed.strip_prefix('(') {
                        trimmed = rest;
                    } else {
                        break;
                    }
                }
                while !trimmed.ends_with("}}")
                    && let Some(rest) = trimmed.strip_suffix(')')
                {
                    trimmed = rest;
                }
                trimmed
            })
            .filter(|token| !token.is_empty())
            .collect();
        for (index, token) in tokens.iter().enumerate() {
            let is_just = matches!(*token, "just" | "$just" | "${just}" | "$JUST" | "${JUST}")
                || token.contains("just_executable");
            if is_just {
                calls.extend(justfile.recipe_names_in_invocation(&tokens[index + 1..]));
            }
        }
    }
    calls
}

/// The `ci/` paths reachable from `from` recipes by following:
/// - recipe-to-recipe dependencies and calls inside recipe bodies,
/// - script-to-recipe hops (scripts invoking `just <recipe>`),
/// - script-to-script reads and sourced helpers (including `$here/...`), and
/// - imported recipes and `mod` submodules resolved by `just --dump --dump-format json`.
fn ci_paths_run(root: &Path, justfile: &Justfile, from: &[&str]) -> BTreeSet<String> {
    let mut seen_recipes = BTreeSet::new();
    let mut seen_scripts = BTreeSet::new();
    let mut todo_recipes: Vec<String> = from.iter().map(|name| (*name).to_owned()).collect();
    let mut todo_scripts: Vec<String> = Vec::new();
    let mut paths = BTreeSet::new();

    while !todo_recipes.is_empty() || !todo_scripts.is_empty() {
        while let Some(name) = todo_recipes.pop() {
            let Some(recipe) = justfile.resolve_recipe(&name) else {
                continue;
            };
            if !seen_recipes.insert(recipe.namepath.clone()) {
                continue;
            }
            if recipe.source_file != "justfile" {
                paths.insert(recipe.source_file.clone());
            }
            let module_prefix = recipe.namepath.rsplit_once("::").map(|(prefix, _)| prefix);
            for dependency in &recipe.dependencies {
                let qualified = module_prefix
                    .map(|prefix| format!("{prefix}::{dependency}"))
                    .filter(|candidate| justfile.resolve_recipe(candidate).is_some())
                    .unwrap_or_else(|| dependency.clone());
                todo_recipes.push(qualified);
            }
            for line in recipe.code_lines() {
                let code = executable_shell_code(line);
                for path in ci_paths(&code, None) {
                    if paths.insert(path.clone()) {
                        todo_scripts.push(path);
                    }
                }
                for called in just_calls(&code, justfile) {
                    todo_recipes.push(called);
                }
            }
        }
        while let Some(script) = todo_scripts.pop() {
            let trimmed = script.trim_end_matches('/');
            if !seen_scripts.insert(trimmed.to_owned()) {
                continue;
            }
            let file = root.join(trimmed);
            if !file.is_file() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for line in text.lines() {
                if line.trim_start().starts_with('#') {
                    continue;
                }
                let code = executable_shell_code(line);
                for path in ci_paths(&code, Some(trimmed)) {
                    if paths.insert(path.clone()) {
                        todo_scripts.push(path);
                    }
                }
                for called in just_calls(&code, justfile) {
                    todo_recipes.push(called);
                }
            }
        }
    }

    paths
}

/// Validates a workspace's `justfile` and `ci/` scripts against the gate
/// narrowing map for one gate `form` (plus imports and shared bootstrap
/// recipes).
fn check_narrowing_map_for_form(root: &Path, justfile: &Justfile, form: Form) -> Vec<String> {
    let mut wrong = BTreeSet::new();

    for imported in justfile.imported_files() {
        let repo_path = RepoPath::new(imported.as_str());
        if !is_gate_input_path(&repo_path) {
            wrong.insert(format!("unlisted justfile import {imported}"));
        }
    }

    for path in ci_paths_run(root, justfile, &BOOTSTRAP_RECIPES) {
        let repo_path = RepoPath::new(path.as_str());
        if gate_narrowed::is_zero_step(repo_path.as_str()) {
            wrong.insert(format!("every step reads {path}"));
        } else if let Some(entry) = narrowed(&repo_path) {
            let covers_all_reusable = Step::ALL
                .into_iter()
                .filter(|step| !matches!(step.reach(), Reach::Always))
                .all(|step| entry.steps.contains(&step));
            if !covers_all_reusable {
                wrong.insert(format!("every step reads {path}"));
            }
        }
    }

    for listed in entries(form) {
        let Some(step) = Step::from_name(listed.name) else {
            continue;
        };
        let start_owned = justfile.recipe_names_in_invocation(&listed.just);
        let starts: Vec<&str> = if start_owned.is_empty() {
            vec![listed.just[0]]
        } else {
            start_owned.iter().map(String::as_str).collect()
        };
        let is_legacy_always_step = ALWAYS.contains(&step.name()) || step == Step::LintDocuments;
        for path in ci_paths_run(root, justfile, &starts) {
            let repo_path = RepoPath::new(path.as_str());
            let violates_narrowing = if gate_narrowed::is_zero_step(repo_path.as_str()) {
                true
            } else if let Some(entry) = narrowed(&repo_path) {
                let tracks_tree_steps = entry
                    .steps
                    .iter()
                    .any(|mapped| matches!(mapped.reach(), Reach::Tree));
                if tracks_tree_steps {
                    !matches!(step.reach(), Reach::Always) && !entry.steps.contains(&step)
                } else {
                    !is_legacy_always_step && !entry.steps.contains(&step)
                }
            } else {
                false
            };
            if violates_narrowing {
                wrong.insert(format!("{} reads {path}", step.name()));
            }
        }
    }

    wrong.into_iter().collect()
}

/// Validates a workspace's `justfile` and `ci/` scripts across every gate form
/// (`All`, `T2`, `Quick`, `Preflight`, `Docs`), shared bootstrap recipes, and
/// imports.
fn check_narrowing_map(root: &Path, justfile: &Justfile) -> Vec<String> {
    let mut wrong = BTreeSet::new();
    for form in GUARD_FORMS {
        wrong.extend(check_narrowing_map_for_form(root, justfile, form));
    }
    wrong.into_iter().collect()
}

/// The map says which steps read each path it names, so a step that starts
/// to run one must say so here: its next change would otherwise reuse that
/// step's result. Read from the repository's own `just --dump --dump-format
/// json` and scripts across `All`, `T2`, `Quick`, `Preflight`, and `Docs`.
#[test]
fn every_step_a_path_the_map_names_reaches_is_in_the_map() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let justfile = Justfile::load(root).expect("load repository justfile");
    assert_eq!(check_narrowing_map(root, &justfile), Vec::<String>::new());

    // Every imported domain recipe file in the repository must be explicitly
    // registered in the narrowing map (NARROWED or ZERO_STEP_NARROWED).
    assert!(
        !justfile.imported_files().is_empty(),
        "repository justfile must import domain recipe files"
    );
    for imported in justfile.imported_files() {
        assert!(
            narrowed(&RepoPath::new(imported.as_str())).is_some(),
            "imported domain file {imported} must be registered in the narrowing map"
        );
    }
}

/// Exhaustiveness guard (`H5`, Spec H-C): every tracked file under `ci/` must
/// be explicitly classified in `NARROWED`, `gate_narrowed::ZERO_STEP_NARROWED`,
/// or `GLOBAL_CI_FILES`, and `GLOBAL_CI_FILES` must not overlap the narrowed
/// maps. Also verifies `ci/fuzz-nightly.sh` is narrowed to `Step::Linux` and
/// `XTASK` so `it_release::fuzz_nightly` still runs without busting L1.
#[test]
fn every_tracked_ci_file_is_classified_in_narrowing_or_global_map() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let output = std::process::Command::new("git")
        .args(["ls-files", "ci/"])
        .current_dir(root)
        .output()
        .expect("git ls-files ci/");
    assert!(
        output.status.success(),
        "git ls-files ci/ failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tracked = String::from_utf8(output.stdout).expect("utf-8 paths");

    let mut unclassified = Vec::new();
    let mut overlapping = Vec::new();
    for line in tracked.lines() {
        if line.is_empty() {
            continue;
        }
        let repo_path = RepoPath::new(line);
        let is_narrowed = narrowed(&repo_path).is_some();
        let is_global = is_global_ci_file(&repo_path);
        if !is_narrowed && !is_global {
            unclassified.push(line.to_owned());
        }
        if is_narrowed && is_global {
            overlapping.push(line.to_owned());
        }
    }
    assert_eq!(
        unclassified,
        Vec::<String>::new(),
        "unclassified ci/ files must be added to NARROWED, ZERO_STEP_NARROWED, or GLOBAL_CI_FILES"
    );

    for entry in GLOBAL_CI_FILES {
        if narrowed(&RepoPath::new(*entry)).is_some() {
            overlapping.push((*entry).to_owned());
        }
    }
    assert_eq!(
        overlapping,
        Vec::<String>::new(),
        "GLOBAL_CI_FILES must be disjoint from NARROWED and ZERO_STEP_NARROWED"
    );

    let fuzz = narrowed(&RepoPath::new("ci/fuzz-nightly.sh"))
        .expect("ci/fuzz-nightly.sh must be registered in NARROWED");
    assert_eq!(fuzz.steps, &[Step::Linux]);
    assert_eq!(fuzz.member, Some(XTASK));
}

/// Lint guard (`H11`, Spec H-C): `ci/just/*.just` recipes must use `{{ _xtask }}`
/// rather than hardcoding `cargo run ... --bin xtask`.
#[test]
fn ci_just_recipes_do_not_hardcode_cargo_run_xtask() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let just_dir = root.join("ci/just");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&just_dir).expect("read ci/just") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("just") {
            continue;
        }
        let content = std::fs::read_to_string(&path).expect("read just file");
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with("echo ") {
                continue;
            }
            if line.contains("cargo run") && line.contains("--bin xtask") {
                offenders.push(format!("{}:{}", path.display(), idx + 1));
            }
        }
    }
    assert_eq!(
        offenders,
        Vec::<String>::new(),
        "ci/just/*.just must use `{{{{ _xtask }}}}` instead of hardcoding `cargo run ... --bin xtask`"
    );
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).expect("write executable script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod executable script");
}

/// Behavioral test (`H11`, Spec H-C): `just xtask_bin=<stub> audit` and
/// `just xtask_bin=<stub> docs-site-build` forward `GOODFETCH_XTASK_BIN`.
#[cfg(unix)]
#[test]
fn audit_and_docs_site_recipes_forward_xtask_bin() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let temp = tempfile::tempdir().expect("tempdir");
    let stub_bin = temp.path().join("bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub bin");
    std::fs::create_dir_all(temp.path().join("ci")).expect("mkdir ci");

    let stub_xtask = stub_bin.join("stub-xtask");
    write_executable(&stub_xtask, "#!/usr/bin/env bash\nexit 0\n");

    let audit_env_log = temp.path().join("audit-env.log");
    write_executable(
        &temp.path().join("ci/audit.sh"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"${{GOODFETCH_XTASK_BIN:-}}\" > \"{}\"\n",
            audit_env_log.display()
        ),
    );

    let pnpm_env_log = temp.path().join("pnpm-env.log");
    write_executable(
        &stub_bin.join("pnpm"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"${{GOODFETCH_XTASK_BIN:-}}\" > \"{}\"\n",
            pnpm_env_log.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for (recipe, log_path) in [
        ("audit", &audit_env_log),
        ("docs-site-build", &pnpm_env_log),
    ] {
        let out = std::process::Command::new("just")
            .args([
                "--justfile",
                &root.join("justfile").display().to_string(),
                "--working-directory",
                &temp.path().display().to_string(),
                &format!("xtask_bin={}", stub_xtask.display()),
                recipe,
            ])
            .env("PATH", &path_env)
            .env_remove("GOODFETCH_XTASK_BIN")
            .output()
            .expect("run just recipe");
        assert!(
            out.status.success(),
            "just {recipe} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(log_path)
                .expect("read forwarded env log")
                .trim(),
            stub_xtask.display().to_string(),
            "just {recipe} must forward xtask_bin as GOODFETCH_XTASK_BIN"
        );
    }
}

/// Behavioral test: `just merge 1234 '--quick=owner approved'` preserves the
/// spaced `--quick=<reason>` argument (and any trailing flags) intact without
/// word splitting or shell evaluation when forwarding to `ci/merge-pr.sh`.
#[cfg(unix)]
#[test]
fn merge_pr_recipe_preserves_spaced_quick_reason() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("ci")).expect("mkdir ci");

    let argv_log = temp.path().join("merge-pr-argv.log");
    write_executable(
        &temp.path().join("ci/merge-pr.sh"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            argv_log.display()
        ),
    );

    let out = std::process::Command::new("just")
        .args([
            "--justfile",
            &root.join("justfile").display().to_string(),
            "--working-directory",
            &temp.path().display().to_string(),
            "merge",
            "1234",
            "--quick=owner approved",
            "--past-cap",
        ])
        .output()
        .expect("run just merge recipe");
    assert!(
        out.status.success(),
        "just merge failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded: Vec<String> = std::fs::read_to_string(&argv_log)
        .expect("read forwarded merge-pr argv")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        recorded,
        vec!["1234", "--quick=owner approved", "--past-cap"],
        "just merge must forward spaced --quick=<reason> as a single argument"
    );
}

/// Behavioral test (`H11`, Spec H-C): `website/package.json`'s `render` script
/// executes `GOODFETCH_XTASK_BIN` directly without invoking `cargo`.
#[cfg(unix)]
#[test]
fn website_render_script_executes_goodfetch_xtask_bin_without_cargo() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let temp = tempfile::tempdir().expect("tempdir");
    let stub_bin = temp.path().join("bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub bin");

    let xtask_log = temp.path().join("xtask.log");
    let stub_xtask = stub_bin.join("stub-xtask");
    write_executable(
        &stub_xtask,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            xtask_log.display()
        ),
    );

    let cargo_fail_log = temp.path().join("cargo-fail.log");
    write_executable(
        &stub_bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 99\n",
            cargo_fail_log.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let pkg_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("website/package.json"))
            .expect("read website/package.json"),
    )
    .expect("parse website/package.json");
    let render_script = pkg_json["scripts"]["render"]
        .as_str()
        .expect("website/package.json scripts.render");
    let render_out = std::process::Command::new("sh")
        .args(["-c", render_script])
        .current_dir(root.join("website"))
        .env("PATH", &path_env)
        .env("GOODFETCH_XTASK_BIN", &stub_xtask)
        .output()
        .expect("run website render script");
    assert!(
        render_out.status.success(),
        "website render script failed: {}",
        String::from_utf8_lossy(&render_out.stderr)
    );
    let xtask_calls = std::fs::read_to_string(&xtask_log).expect("read xtask.log");
    assert_eq!(xtask_calls.trim(), "docs-site render");
    assert!(
        !cargo_fail_log.exists(),
        "website render must not invoke cargo when GOODFETCH_XTASK_BIN is set"
    );
}

/// Behavioral test (`H11`, Spec H-C): `just codegen-tests` invokes prebuilt
/// `cargo-nextest nextest run --binaries-metadata ... --cargo-metadata ...`
/// when both metadata env vars point to existing files, and falls back to
/// `cargo nextest run --workspace --test it_heavy_fixtures` (never `-p xtask`)
/// when unset.
#[cfg(unix)]
#[test]
fn codegen_tests_recipe_uses_prebuilt_nextest_when_metadata_env_set() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let temp = tempfile::tempdir().expect("tempdir");
    let stub_bin = temp.path().join("bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub bin");

    let stub_xtask = stub_bin.join("stub-xtask");
    write_executable(
        &stub_xtask,
        "#!/usr/bin/env bash\nif [[ $1 == affected ]]; then echo 'codegen-tests=true'; fi\n",
    );

    let nextest_log = temp.path().join("cargo-nextest.log");
    let cargo_log = temp.path().join("cargo.log");
    write_executable(
        &stub_bin.join("cargo-nextest"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            nextest_log.display()
        ),
    );
    write_executable(
        &stub_bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            cargo_log.display()
        ),
    );

    let bin_meta = temp.path().join("binaries-metadata.json");
    let cargo_meta = temp.path().join("cargo-metadata.json");
    std::fs::write(&bin_meta, "{}").expect("write bin_meta");
    std::fs::write(&cargo_meta, "{}").expect("write cargo_meta");

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let just_args = [
        "--justfile".to_owned(),
        root.join("justfile").display().to_string(),
        "--working-directory".to_owned(),
        root.display().to_string(),
        format!("xtask_bin={}", stub_xtask.display()),
        "codegen-tests".to_owned(),
        "--local".to_owned(),
    ];

    let prebuilt =
        run_codegen_tests_hermetic(&just_args, &path_env, Some((&bin_meta, &cargo_meta)));
    assert!(
        prebuilt.status.success(),
        "prebuilt codegen-tests failed: {}",
        String::from_utf8_lossy(&prebuilt.stderr)
    );
    let nextest_args = std::fs::read_to_string(&nextest_log).expect("read cargo-nextest.log");
    assert!(
        nextest_args.contains("--binaries-metadata")
            && nextest_args.contains("--cargo-metadata")
            && nextest_args.contains("binary_id(xtask::it_heavy_fixtures) & test(/^codegen::/)"),
        "expected prebuilt cargo-nextest invocation, got: {nextest_args}"
    );
    let prebuilt_cargo_args = std::fs::read_to_string(&cargo_log).unwrap_or_default();
    assert!(
        !prebuilt_cargo_args.contains("nextest"),
        "cargo nextest must not run with prebuilt meta, got: {prebuilt_cargo_args}"
    );

    // 2. Fallback path (metadata unset)
    std::fs::remove_file(&nextest_log).expect("clear nextest log");
    let _ = std::fs::remove_file(&cargo_log);
    let fallback = run_codegen_tests_hermetic(&just_args, &path_env, None);
    assert!(
        fallback.status.success(),
        "fallback codegen-tests failed: {}",
        String::from_utf8_lossy(&fallback.stderr)
    );
    let cargo_args = std::fs::read_to_string(&cargo_log).expect("read cargo.log");
    assert!(
        cargo_args.contains("nextest run --workspace --test it_heavy_fixtures")
            && !cargo_args.contains("-p xtask"),
        "fallback must keep --workspace --test it_heavy_fixtures, got: {cargo_args}"
    );
    assert!(
        !nextest_log.exists(),
        "cargo-nextest must not run when metadata is unset"
    );
}

#[cfg(unix)]
fn run_codegen_tests_hermetic(
    just_args: &[String],
    path_env: &str,
    metadata: Option<(&Path, &Path)>,
) -> std::process::Output {
    let mut cmd = std::process::Command::new("just");
    cmd.args(just_args).env("PATH", path_env);
    for var in [
        "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE",
        "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE",
        "GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG",
        "GOODFETCH_REAL_CARGO_NEXTEST",
        "CI",
    ] {
        cmd.env_remove(var);
    }
    if let Some((bin_meta, cargo_meta)) = metadata {
        cmd.env("GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA", bin_meta)
            .env("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA", cargo_meta);
    }
    cmd.output().expect("run just codegen-tests")
}

/// Static literal-import modularity guard (`R4`, owner decision `P18`, #4347):
/// the repository's root `justfile` uses literal `import 'ci/just/*.just'`
/// directives only, with zero `mod` declarations, zero globs, zero `import?`,
/// zero `set allow-duplicate-recipes`, and zero non-root settings or exports.
#[test]
fn repository_justfile_satisfies_literal_import_hygiene() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    let justfile = Justfile::load(root).expect("load repository justfile");
    assert_eq!(justfile.hygiene_violations(), &[] as &[String]);
    assert_eq!(
        justfile.imported_files(),
        &BTreeSet::from([
            "ci/just/dev.just".to_owned(),
            "ci/just/formal.just".to_owned(),
            "ci/just/gate.just".to_owned(),
            "ci/just/lint.just".to_owned(),
            "ci/just/perf.just".to_owned(),
            "ci/just/release.just".to_owned(),
            "ci/just/test.just".to_owned(),
        ])
    );
}

/// Minimal clean fixture workspace covering the bootstrap recipes and gate
/// step recipes across `All`, `T2`, `Quick`, and `Preflight`.
fn guard_v2_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("ci/windows")).expect("mkdir ci/windows");
    std::fs::write(
        dir.path().join("ci/pre-merge.sh"),
        "#!/usr/bin/env bash\nset -euo pipefail\njust _gate-plan all local\n",
    )
    .expect("write ci/pre-merge.sh");
    std::fs::write(
        dir.path().join("ci/cross-compile.sh"),
        "#!/usr/bin/env bash\nset -euo pipefail\nhere=$(cd \"$(dirname \"$0\")\" && pwd)\nsource \"$here/container.sh\"\ncat \"$here/windows/Containerfile\" >/dev/null\n",
    )
    .expect("write ci/cross-compile.sh");
    std::fs::write(dir.path().join("ci/container.sh"), "#!/usr/bin/env bash\n")
        .expect("write ci/container.sh");
    std::fs::write(
        dir.path().join("ci/windows/Containerfile"),
        "FROM scratch\n",
    )
    .expect("write ci/windows/Containerfile");
    std::fs::write(dir.path().join("ci/msrv.sh"), "#!/usr/bin/env bash\n")
        .expect("write ci/msrv.sh");
    std::fs::write(
        dir.path().join("ci/perf.sh"),
        "#!/usr/bin/env bash\nset -euo pipefail\n",
    )
    .expect("write ci/perf.sh");
    std::fs::write(
        dir.path().join("justfile"),
        "\
pre-merge *all:
    ci/pre-merge.sh {{ all }}

_gate-plan form layer:
    echo plan

_gate-record by head step status *evidence:
    echo record

_os-services:
    echo services

cross-compile:
    ci/cross-compile.sh

_suite suite all=\"\":
    echo suite {{ suite }} {{ all }}

journeys *args:
    echo journeys {{ args }}

counts *args:
    echo counts {{ args }}

counted-rows:
    ci/perf.sh

perf:
    ci/perf.sh

stress *args:
    echo stress {{ args }}

codegen-tests *args:
    echo codegen-tests {{ args }}

_tlc *args:
    echo tlc {{ args }}

_kennel *args:
    echo kennel {{ args }}

linux:
    echo linux

visual:
    echo visual

windows:
    echo windows

msrv:
    ci/msrv.sh

miri:
    echo miri

loom:
    echo loom

simulation:
    echo simulation
",
    )
    .expect("write justfile");
    let justfile = Justfile::load(dir.path()).expect("load clean fixture justfile");
    assert_eq!(
        check_narrowing_map(dir.path(), &justfile),
        Vec::<String>::new(),
        "clean guard fixture must pass before planting a break"
    );
    dir
}

/// Planted break 1: an unmapped recipe-to-recipe call in any gate form (`All`,
/// `T2`, `Quick`, `Preflight`) is rejected by Guard v2.
#[rstest]
#[case::all(
    Form::All,
    "perf",
    "perf:\n    ci/perf.sh",
    "perf: _planted-msrv\n    ci/perf.sh"
)]
#[case::t2(
    Form::T2,
    "smoke-journeys",
    "journeys *args:\n    echo journeys {{ args }}",
    "journeys *args:\n    {{ just_executable() }} _planted-msrv"
)]
#[case::quick(
    Form::Quick,
    "counts-fast",
    "counts *args:\n    echo counts {{ args }}",
    "counts *args:\n    {{ just_executable() }} _planted-msrv"
)]
#[case::preflight(
    Form::Preflight,
    "counts",
    "counted-rows:\n    ci/perf.sh",
    "counted-rows: _planted-msrv\n    ci/perf.sh"
)]
fn guard_v2_rejects_unmapped_recipe_to_recipe_call_in_every_form(
    #[case] form: Form,
    #[case] expected_step: &str,
    #[case] from: &str,
    #[case] to: &str,
) {
    let dir = guard_v2_fixture();
    let justfile_path = dir.path().join("justfile");
    let text = std::fs::read_to_string(&justfile_path).expect("read fixture justfile");
    let updated = format!(
        "{}\n_planted-msrv:\n    ci/msrv.sh\n",
        text.replacen(from, to, 1)
    );
    std::fs::write(&justfile_path, updated).expect("write mutated justfile");

    let justfile = Justfile::load(dir.path()).expect("load mutated justfile");
    let form_findings = check_narrowing_map_for_form(dir.path(), &justfile, form);
    assert!(
        form_findings.contains(&format!("{expected_step} reads ci/msrv.sh")),
        "expected {expected_step} -> ci/msrv.sh in {form:?}, got {form_findings:?}"
    );
    assert!(
        check_narrowing_map(dir.path(), &justfile)
            .contains(&format!("{expected_step} reads ci/msrv.sh"))
    );
}

/// Planted break 2: an unmapped script-to-recipe hop from `ci/pre-merge.sh`
/// into a recipe reading a narrowed path is rejected across every gate form.
#[test]
fn guard_v2_rejects_unmapped_script_to_recipe_hop_from_pre_merge() {
    let dir = guard_v2_fixture();
    let justfile_path = dir.path().join("justfile");
    let mut just_text = std::fs::read_to_string(&justfile_path).expect("read fixture justfile");
    just_text.push_str("\n_planted-bootstrap:\n    ci/msrv.sh\n");
    std::fs::write(&justfile_path, just_text).expect("write mutated justfile");

    let pre_merge_path = dir.path().join("ci/pre-merge.sh");
    let mut script = std::fs::read_to_string(&pre_merge_path).expect("read ci/pre-merge.sh");
    script.push_str("just _planted-bootstrap\n");
    std::fs::write(&pre_merge_path, script).expect("write mutated ci/pre-merge.sh");

    let justfile = Justfile::load(dir.path()).expect("load mutated justfile");
    for form in GUARD_FORMS {
        let findings = check_narrowing_map_for_form(dir.path(), &justfile, form);
        assert!(
            findings.contains(&"every step reads ci/msrv.sh".to_owned()),
            "expected bootstrap hop rejection in {form:?}, got {findings:?}"
        );
    }
}

/// Planted break 3: an unmapped file read from `ci/cross-compile.sh` (via
/// `$here/...` relative resolution) is rejected across every form that runs
/// `CrossCompile` (`All`, `T2`, `Quick`).
#[test]
fn guard_v2_rejects_unmapped_file_read_from_cross_compile_script() {
    let dir = guard_v2_fixture();
    let cross_path = dir.path().join("ci/cross-compile.sh");
    let mut script = std::fs::read_to_string(&cross_path).expect("read ci/cross-compile.sh");
    script.push_str("source \"$here/msrv.sh\"\n");
    std::fs::write(&cross_path, script).expect("write mutated ci/cross-compile.sh");

    let justfile = Justfile::load(dir.path()).expect("load fixture justfile");
    for form in [Form::All, Form::T2, Form::Quick] {
        let findings = check_narrowing_map_for_form(dir.path(), &justfile, form);
        assert!(
            findings.contains(&"cross-compile reads ci/msrv.sh".to_owned()),
            "expected cross-compile read rejection in {form:?}, got {findings:?}"
        );
    }
}

/// Planted break 4: an unlisted Justfile import (outside `GATE_INPUTS`) is
/// rejected across every gate form, while an import inside `GATE_INPUTS` passes
/// cleanly when no gate step calls into an unmapped narrowed domain file — and
/// a planted cross-domain call from a gate step into a zero-step narrowed
/// domain file (`ci/just/dev.just`) fails Guard v2 until mapped.
#[test]
fn guard_v2_rejects_unlisted_justfile_import() {
    let dir = guard_v2_fixture();
    std::fs::create_dir_all(dir.path().join("scripts")).expect("mkdir scripts");
    std::fs::write(
        dir.path().join("scripts/unlisted.just"),
        "_extra:\n    echo extra\n",
    )
    .expect("write unlisted.just");
    let justfile_path = dir.path().join("justfile");
    let original = std::fs::read_to_string(&justfile_path).expect("read fixture justfile");
    std::fs::write(
        &justfile_path,
        format!("import 'scripts/unlisted.just'\n{original}"),
    )
    .expect("write justfile with unlisted import");

    let justfile = Justfile::load(dir.path()).expect("load mutated justfile");
    for form in GUARD_FORMS {
        let findings = check_narrowing_map_for_form(dir.path(), &justfile, form);
        assert!(
            findings.contains(&"unlisted justfile import scripts/unlisted.just".to_owned()),
            "expected unlisted import rejection in {form:?}, got {findings:?}"
        );
    }

    // Positive contrast: importing `ci/just/dev.just` (registered as a
    // zero-step narrowed file) passes cleanly while no gate step reaches its
    // recipes.
    std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");
    std::fs::write(
        dir.path().join("ci/just/dev.just"),
        "_dev_only:\n    echo dev\n",
    )
    .expect("write dev.just");
    std::fs::write(
        &justfile_path,
        format!("import 'ci/just/dev.just'\n{original}"),
    )
    .expect("write justfile with dev import");
    let clean_dev = Justfile::load(dir.path()).expect("load clean dev import");
    assert_eq!(
        check_narrowing_map(dir.path(), &clean_dev),
        Vec::<String>::new()
    );

    // Planted cross-domain call: a gate step (`perf`) calling a recipe in
    // `ci/just/dev.just` fails Guard v2 until mapped.
    let mutated = original.replacen(
        "perf:\n    ci/perf.sh",
        "perf: _dev_only\n    ci/perf.sh",
        1,
    );
    std::fs::write(
        &justfile_path,
        format!("import 'ci/just/dev.just'\n{mutated}"),
    )
    .expect("write justfile with cross-domain call");
    let broken_dev = Justfile::load(dir.path()).expect("load cross-domain call justfile");
    assert!(
        check_narrowing_map(dir.path(), &broken_dev)
            .contains(&"perf reads ci/just/dev.just".to_owned()),
        "expected cross-domain call rejection, got {:?}",
        check_narrowing_map(dir.path(), &broken_dev)
    );
}

/// Planted break 5 (`R4`, #4347): even an `ALWAYS` step (such as `lint`)
/// calling a recipe in a zero-step narrowed file (`ci/just/dev.just`) fails
/// Guard v2 across every form that runs that step.
#[test]
fn guard_v2_rejects_always_step_calling_zero_step_dev_just() {
    let dir = guard_v2_fixture();
    std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");
    std::fs::write(
        dir.path().join("ci/just/dev.just"),
        "_dev_helper:\n    echo dev\n",
    )
    .expect("write dev.just");
    let justfile_path = dir.path().join("justfile");
    let original = std::fs::read_to_string(&justfile_path).expect("read fixture justfile");
    std::fs::write(
        &justfile_path,
        format!("import 'ci/just/dev.just'\n{original}\nlint: _dev_helper\n    echo lint\n"),
    )
    .expect("write mutated justfile");

    let justfile = Justfile::load(dir.path()).expect("load mutated justfile");
    for form in [Form::All, Form::T2, Form::Quick] {
        let findings = check_narrowing_map_for_form(dir.path(), &justfile, form);
        assert!(
            findings.contains(&"lint reads ci/just/dev.just".to_owned()),
            "expected lint -> ci/just/dev.just rejection in {form:?}, got {findings:?}"
        );
    }
}

/// Editing only `ci/just/dev.just` invalidates zero reusable gate steps in
/// planning, while editing `ci/just/formal.just` invalidates only the formal
/// steps (`tlc`, `miri`, `loom`, `simulation`) and reuses unrelated steps.
#[test]
fn domain_justfile_narrowing_invalidates_only_mapped_steps() {
    let record = full_green_run();
    let dev_paths = [RepoPath::new("ci/just/dev.just")];
    let dev_touched = Touched {
        gate_input: gate_input(&dev_paths).map(|p| p.as_str().to_owned()),
        steps: dev_paths
            .iter()
            .filter_map(narrowed)
            .flat_map(|e| e.steps.iter().copied())
            .collect(),
        ..Touched::default()
    };
    assert_eq!(dev_touched.gate_input, None);
    assert!(dev_touched.steps.is_empty());

    let dev_plan = planned(Some(&record), &touched_since_earlier(dev_touched));
    for reusable in [
        Step::Perf,
        Step::Counts,
        Step::Linux,
        Step::Visual,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
        Step::CrossCompile,
        Step::Msrv,
        Step::Windows,
        Step::Kennel,
    ] {
        assert!(
            matches!(action(&dev_plan, reusable), Action::Reuse { .. }),
            "expected {} to be reused on ci/just/dev.just edit, got {:?}",
            reusable.name(),
            action(&dev_plan, reusable)
        );
    }

    let formal_paths = [RepoPath::new("ci/just/formal.just")];
    let formal_touched = Touched {
        gate_input: gate_input(&formal_paths).map(|p| p.as_str().to_owned()),
        steps: formal_paths
            .iter()
            .filter_map(narrowed)
            .flat_map(|e| e.steps.iter().copied())
            .collect(),
        ..Touched::default()
    };
    assert_eq!(formal_touched.gate_input, None);
    let formal_plan = planned(Some(&record), &touched_since_earlier(formal_touched));
    for formal_step in [Step::Tlc, Step::Miri, Step::Loom, Step::Simulation] {
        assert!(
            matches!(action(&formal_plan, formal_step), Action::Run { .. }),
            "expected {} to rerun on ci/just/formal.just edit, got {:?}",
            formal_step.name(),
            action(&formal_plan, formal_step)
        );
    }
    for unrelated in [
        Step::Perf,
        Step::Counts,
        Step::Linux,
        Step::Visual,
        Step::CrossCompile,
        Step::Msrv,
        Step::Windows,
        Step::Kennel,
    ] {
        assert!(
            matches!(action(&formal_plan, unrelated), Action::Reuse { .. }),
            "expected {} to be reused on ci/just/formal.just edit, got {:?}",
            unrelated.name(),
            action(&formal_plan, unrelated)
        );
    }
}

/// K4 (`R4`, #4347): Editing `ci/t3-run.sh` or `ci/mutants.sh` must
/// invalidate `xtask` (`PreMerge` part) and `Step::Linux` in `gate plan`,
/// while reusing unrelated steps like `Visual`.
#[test]
fn xtask_tested_ci_scripts_rerun_xtask_and_linux_in_gate_plan() {
    let record = full_green_run();
    for script in ["ci/t3-run.sh", "ci/mutants.sh"] {
        let paths = [RepoPath::new(script)];
        let entry = narrowed(&paths[0]).expect("script must be in NARROWED");
        assert_eq!(entry.member, Some("xtask"));
        assert!(entry.steps.contains(&Step::Linux));

        let touched = Touched {
            gate_input: gate_input(&paths).map(|p| p.as_str().to_owned()),
            steps: entry.steps.iter().copied().collect(),
            members: entry.member.into_iter().map(str::to_owned).collect(),
            ..Touched::default()
        };
        let plan = planned(Some(&record), &touched_since_earlier(touched));
        assert!(
            matches!(action(&plan, Step::Linux), Action::Run { .. }),
            "expected linux to rerun on {script}, got {:?}",
            action(&plan, Step::Linux)
        );
        assert!(
            matches!(
                action(&plan, Step::PreMerge),
                Action::Part { members, .. } if members.contains("xtask")
            ),
            "expected pre-merge to rerun xtask on {script}, got {:?}",
            action(&plan, Step::PreMerge)
        );
        assert!(
            matches!(action(&plan, Step::Visual), Action::Reuse { .. }),
            "expected visual to be reused on {script}, got {:?}",
            action(&plan, Step::Visual)
        );
    }
}

/// `R6` (#4348): `ci/egress/endpoints.toml` narrows to `Lint` + `Linux` +
/// `xtask` tests, reusing unrelated crates, non-Rust packages (in `T2`),
/// formal checks, and performance steps.
#[test]
fn r6_egress_endpoints_narrows_to_lint_linux_and_xtask() {
    let record = full_green_run();
    let all_members = members();
    let shuffled: BTreeSet<String> = ["test-support/typescript", "sdks/python/collie-client"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let lint_holds = || Ok(());

    let egress_paths = [RepoPath::new("ci/egress/endpoints.toml")];
    let egress_entry = narrowed(&egress_paths[0]).expect("ci/egress/endpoints.toml is narrowed");
    assert_eq!(egress_entry.steps, &[Step::Lint, Step::Linux]);
    assert_eq!(gate_input(&egress_paths), None);
    let egress_touched = Touched {
        gate_input: None,
        steps: egress_entry.steps.iter().copied().collect(),
        members: BTreeSet::from(["xtask".to_owned()]),
        ..Touched::default()
    };

    let egress_all = planned(
        Some(&record),
        &touched_since_earlier(egress_touched.clone()),
    );
    assert!(matches!(
        action(&egress_all, Step::Lint),
        Action::Run { .. }
    ));
    assert!(matches!(
        action(&egress_all, Step::Linux),
        Action::Run { .. }
    ));
    let Action::Part {
        members: pre_merge_members,
        ..
    } = action(&egress_all, Step::PreMerge)
    else {
        panic!("expected PreMerge Part for endpoints.toml");
    };
    assert_eq!(pre_merge_members, &BTreeSet::from(["xtask".to_owned()]));
    for reused in [
        Step::Perf,
        Step::Counts,
        Step::Visual,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
        Step::CrossCompile,
        Step::Msrv,
        Step::Windows,
        Step::Kennel,
    ] {
        assert!(matches!(action(&egress_all, reused), Action::Reuse { .. }));
    }

    let head_t2 = Head {
        base: BASE,
        members: &all_members,
        shuffled: &shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::T2,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
        change_selects_docs: true,
    };
    let prev = local_chain(Some(&record));
    let egress_t2 = plan(
        &head_t2,
        &earlier(&prev, &[]),
        &touched_since_earlier(egress_touched),
    );
    assert!(matches!(action(&egress_t2, Step::Lint), Action::Run { .. }));
    let Action::Part {
        members: t2_members,
        ..
    } = action(&egress_t2, Step::T2Suite)
    else {
        panic!("expected T2Suite Part for endpoints.toml");
    };
    assert_eq!(t2_members, &BTreeSet::from(["xtask".to_owned()]));
    for reused in [
        Step::CrossCompile,
        Step::CountsFast,
        Step::SmokeJourneys,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
    ] {
        assert!(matches!(action(&egress_t2, reused), Action::Reuse { .. }));
    }
}

/// `#4370` (AS3): `xtask/modules.toml` narrows to `Lint` + `Linux` + `xtask`
/// tests, reusing `docs`/`miri`/`loom`/`visual`/`perf`/`cross-compile` and
/// unrelated crates in both `Form::All` and `Form::T2`.
#[test]
fn xtask_modules_toml_narrows_to_lint_linux_and_xtask() {
    let record = full_green_run();
    let all_members = members();
    let shuffled: BTreeSet<String> = ["test-support/typescript", "sdks/python/collie-client"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let lint_holds = || Ok(());

    let paths = [RepoPath::new("xtask/modules.toml")];
    let entry = narrowed(&paths[0]).expect("xtask/modules.toml is narrowed");
    assert_eq!(entry.steps, &[Step::Lint, Step::Linux]);
    assert_eq!(gate_input(&paths), None);
    let touched = Touched {
        gate_input: None,
        steps: entry.steps.iter().copied().collect(),
        members: BTreeSet::from(["xtask".to_owned()]),
        ..Touched::default()
    };

    let all_plan = planned(Some(&record), &touched_since_earlier(touched.clone()));
    assert!(matches!(action(&all_plan, Step::Lint), Action::Run { .. }));
    assert!(matches!(action(&all_plan, Step::Linux), Action::Run { .. }));
    let Action::Part {
        members: pre_merge_members,
        ..
    } = action(&all_plan, Step::PreMerge)
    else {
        panic!("expected PreMerge Part for xtask/modules.toml");
    };
    assert_eq!(pre_merge_members, &BTreeSet::from(["xtask".to_owned()]));
    for reused in [
        Step::DocsSiteBuild,
        Step::DocsSiteLinks,
        Step::Perf,
        Step::Counts,
        Step::Visual,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
        Step::CrossCompile,
        Step::Msrv,
        Step::Windows,
        Step::Kennel,
    ] {
        assert!(
            matches!(action(&all_plan, reused), Action::Reuse { .. }),
            "expected {reused:?} reused for xtask/modules.toml, got {:?}",
            action(&all_plan, reused)
        );
    }

    let head_t2 = Head {
        base: BASE,
        members: &all_members,
        shuffled: &shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::T2,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
        change_selects_docs: true,
    };
    let prev = local_chain(Some(&record));
    let t2_plan = plan(
        &head_t2,
        &earlier(&prev, &[]),
        &touched_since_earlier(touched),
    );
    assert!(matches!(action(&t2_plan, Step::Lint), Action::Run { .. }));
    let Action::Part {
        members: t2_members,
        ..
    } = action(&t2_plan, Step::T2Suite)
    else {
        panic!("expected T2Suite Part for xtask/modules.toml");
    };
    assert_eq!(t2_members, &BTreeSet::from(["xtask".to_owned()]));
    for reused in [
        Step::CrossCompile,
        Step::CountsFast,
        Step::SmokeJourneys,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
    ] {
        assert!(
            matches!(action(&t2_plan, reused), Action::Reuse { .. }),
            "expected {reused:?} reused in T2 for xtask/modules.toml, got {:?}",
            action(&t2_plan, reused)
        );
    }
}

/// `R6` (#4348) & `OD-01`: `ci/deslop-please.allow` is an on-demand advisory
/// file narrowed to zero gate steps, reusing unrelated crates, non-Rust
/// packages (in `T2`), formal checks, and performance steps.
#[test]
fn r6_deslop_allow_narrows_to_deslop_please_and_reuses_suites() {
    let record = full_green_run();
    let all_members = members();
    let shuffled: BTreeSet<String> = ["test-support/typescript", "sdks/python/collie-client"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let lint_holds = || Ok(());

    let deslop_paths = [RepoPath::new("ci/deslop-please.allow")];
    let deslop_entry = narrowed(&deslop_paths[0]).expect("ci/deslop-please.allow is narrowed");
    assert_eq!(deslop_entry.steps, &[]);
    assert_eq!(gate_input(&deslop_paths), None);
    let deslop_touched = Touched {
        gate_input: None,
        steps: deslop_entry.steps.iter().copied().collect(),
        ..Touched::default()
    };

    let deslop_all = planned(
        Some(&record),
        &touched_since_earlier(deslop_touched.clone()),
    );
    for must_run in [
        Step::Dco,
        Step::CommitMessages,
        Step::FloorGuard,
        Step::CommitLeaks,
    ] {
        assert!(matches!(action(&deslop_all, must_run), Action::Run { .. }));
    }
    for reused in [
        Step::PreMerge,
        Step::Stress,
        Step::Perf,
        Step::Counts,
        Step::Linux,
        Step::Visual,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
        Step::CrossCompile,
        Step::Msrv,
        Step::Windows,
        Step::Kennel,
    ] {
        assert!(matches!(action(&deslop_all, reused), Action::Reuse { .. }));
    }

    let mut t2_record = full_green_run();
    for member in &all_members {
        t2_record.units.insert(
            unit(Step::PreMerge, Some(member)),
            Outcome {
                status: Status::NotRun,
                ..green(EARLIER)
            },
        );
    }
    let head_t2 = Head {
        base: BASE,
        members: &all_members,
        shuffled: &shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::T2,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
        change_selects_docs: true,
    };
    let t2_prev = local_chain(Some(&t2_record));
    let deslop_t2 = plan(
        &head_t2,
        &earlier(&t2_prev, &[]),
        &touched_since_earlier(deslop_touched),
    );
    for reused in [
        Step::T2Suite,
        Step::CrossCompile,
        Step::CountsFast,
        Step::SmokeJourneys,
        Step::Tlc,
        Step::Miri,
        Step::Loom,
        Step::Simulation,
    ] {
        assert!(matches!(action(&deslop_t2, reused), Action::Reuse { .. }));
    }
}

/// Planted unmapped-reader cases for `R6` (`#4348`) across `All`, `T2`, `Quick`,
/// `Preflight`, `Docs`, and `Reach::Tree` steps (`lint`, `lint-documents`).
const R6_PLANTED_CASES: [(Form, &str, &str, &str, &str); 10] = [
    (
        Form::All,
        "perf",
        "perf:\n    ci/perf.sh",
        "perf:\n    cat ci/egress/endpoints.toml >/dev/null",
        "ci/egress/endpoints.toml",
    ),
    (
        Form::T2,
        "smoke-journeys",
        "journeys *args:\n    echo journeys {{ args }}",
        "journeys *args:\n    cat ci/egress/endpoints.toml >/dev/null",
        "ci/egress/endpoints.toml",
    ),
    (
        Form::Quick,
        "counts-fast",
        "counts *args:\n    echo counts {{ args }}",
        "counts *args:\n    cat ci/egress/endpoints.toml >/dev/null",
        "ci/egress/endpoints.toml",
    ),
    (
        Form::Preflight,
        "counts",
        "counted-rows:\n    ci/perf.sh",
        "counted-rows:\n    cat ci/egress/endpoints.toml >/dev/null",
        "ci/egress/endpoints.toml",
    ),
    (
        Form::All,
        "perf",
        "perf:\n    ci/perf.sh",
        "perf:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
    (
        Form::T2,
        "smoke-journeys",
        "journeys *args:\n    echo journeys {{ args }}",
        "journeys *args:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
    (
        Form::Quick,
        "counts-fast",
        "counts *args:\n    echo counts {{ args }}",
        "counts *args:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
    (
        Form::Preflight,
        "counts",
        "counted-rows:\n    ci/perf.sh",
        "counted-rows:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
    (
        Form::T2,
        "lint",
        "lint:\n    cat ci/egress/endpoints.toml >/dev/null",
        "lint:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
    (
        Form::Docs,
        "lint-documents",
        "lint-documents:\n    echo lint-docs",
        "lint-documents:\n    cat ci/deslop-please.allow >/dev/null",
        "ci/deslop-please.allow",
    ),
];

/// Planted break 6 (`R6`, #4348): introducing an unmapped step reader of
/// `ci/egress/endpoints.toml` or `ci/deslop-please.allow` fails Guard v2 across
/// `All`, `T2`, `Quick`, and `Preflight`, including for `Reach::Tree` steps
/// (`lint`, `lint-documents`) while legitimate mapped readers
/// pass cleanly.
#[test]
fn guard_v2_rejects_unmapped_readers_of_egress_endpoints_and_deslop_allow() {
    let clean = guard_v2_fixture();
    let justfile_path = clean.path().join("justfile");
    let base_just = std::fs::read_to_string(&justfile_path).expect("read fixture justfile");
    let with_mapped = format!(
        "{base_just}\nlint:\n    cat ci/egress/endpoints.toml >/dev/null\n\nlint-documents:\n    echo lint-docs\n"
    )
    .replacen(
        "linux:\n    echo linux",
        "linux:\n    cat ci/egress/endpoints.toml >/dev/null",
        1,
    );
    std::fs::write(&justfile_path, &with_mapped).expect("write mapped justfile");
    let mapped_justfile = Justfile::load(clean.path()).expect("load mapped justfile");
    assert_eq!(
        check_narrowing_map(clean.path(), &mapped_justfile),
        Vec::<String>::new(),
        "legitimate mapped readers of endpoints.toml and deslop-please.allow must pass Guard v2"
    );

    for (form, step_name, from, to, path) in R6_PLANTED_CASES {
        let dir = guard_v2_fixture();
        let mutated = with_mapped.replacen(from, to, 1);
        assert_ne!(mutated, with_mapped, "replacement failed for {step_name}");
        std::fs::write(dir.path().join("justfile"), mutated).expect("write mutated justfile");
        let loaded = Justfile::load(dir.path()).expect("load mutated justfile");
        let findings = check_narrowing_map_for_form(dir.path(), &loaded, form);
        let expected = format!("{step_name} reads {path}");
        assert!(
            findings.contains(&expected),
            "expected Guard v2 failure `{expected}` in {form:?}, got {findings:?}"
        );
    }
}

const SHORT: &str = "goodfetch-engine";

/// A full green run on `EARLIER`, but its stress run of `SHORT`: red, with 7
/// clean passes of one test.
fn run_short_of_its_passes() -> GateRun {
    let mut record = full_green_run();
    record.units.insert(
        unit(Step::Stress, Some(SHORT)),
        Outcome {
            status: Status::Fail,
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
            status: Status::Fail,
            ..green(EARLIER)
        },
    );
    record.units.insert(
        unit(Step::PreMerge, Some("xtask")),
        Outcome {
            status: Status::Fail,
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
    expected.extend(["docs-site-axe", "perf", "stress"]);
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
            status: Status::Fail,
            origin: "feed".to_owned(),
            tree: "t2".to_owned(),
            at: 20,
            by: Layer::Preflight,
            earned_on: None,
            content_key: None,
            scoped_from: None,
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

#[test]
fn keyed_record_hmac_binds_to_head_and_host_tag_and_coexists_with_legacy() {
    let key = test_key();
    let dir = tempfile::tempdir().unwrap();
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let key_a = runs::RecordKey::for_host(
        head,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let key_b = runs::RecordKey::for_host(
        head,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let run_a = GateRun {
        head: head.to_owned(),
        base: "base".to_owned(),
        host: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        units: BTreeMap::from([(
            "lint".to_owned(),
            Outcome {
                status: Status::Fail,
                origin: head.to_owned(),
                tree: "tree".to_owned(),
                at: 100,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let rendered_a = runs::render_keyed(&key_a, &run_a, &key);
    assert_eq!(
        runs::parse_keyed(&key_a, &rendered_a, &key).unwrap().units,
        run_a.units
    );
    // Copying a signed line from (head, fpA) into (head, fpB) must fail HMAC verification.
    assert!(runs::parse_keyed(&key_b, &rendered_a, &key).is_err());

    // Legacy `<head>.tsv` and keyed `<head>--<tag>.tsv` enumerate cleanly together.
    std::fs::write(runs::file_for(dir.path(), &key_a), &rendered_a).unwrap();
    let legacy = runs::RecordKey::legacy(head);
    std::fs::write(
        runs::file_for(dir.path(), &legacy),
        runs::render_keyed(&legacy, &run_a, &key),
    )
    .unwrap();
    let listed = runs::keys(dir.path()).unwrap();
    // Keyed slots sort ahead of legacy `<head>.tsv` so `earlier::nearest` agrees with `read_for_host_or_legacy`.
    assert_eq!(listed, vec![key_a, legacy]);
}

/// The checks a run on the tree of their green result reuses (the codegen
/// tests too, which the full form's Pre-merge suite covers).
const TREE_ONLY: [Step; 7] = [
    Step::Lint,
    Step::FeatureCombinations,
    Step::SemverChecks,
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
            "docs-site-axe",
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
            record.units.insert(unit(step, None), Outcome { status: Status::Fail, ..green(EARLIER) });
        }
    },
    "red on earlier"
)]
#[case::waived(
    |record: &mut GateRun| {
        for step in TREE_ONLY {
            record.units.insert(unit(step, None), Outcome { status: Status::Waived, ..green(EARLIER) });
        }
    },
    "waived on earlier"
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
    const TOO_LONG_FOR_A_HOSTED_JOB: [&str; 15] = [
        "cross-compile",
        "counts-fast",
        "docs-site-build",
        "docs-site-links",
        "docs-site-axe",
        "docs-samples-changed",
        "t2-suite",
        "smoke-journeys",
        "windows",
        "tlc",
        "fuzz-check",
        "feature-combinations",
        "semver-checks",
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
        "docs-samples-changed",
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
        scope: None,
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
        closed: true,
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
        change_selects_docs: true,
    };
    plan(&head, &earlier(&[], hosted), touched)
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
        .status = Status::Fail;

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
        change_selects_docs: true,
    };
    plan(
        &head,
        &earlier(&[], hosted),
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
        .status = Status::Fail;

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
    let initial_report =
        super::t3::debt_report(&initial, None, None, super::t3::DEFAULT_MERGE_THRESHOLD);
    assert_eq!(initial_report.merges, 0);
    assert_eq!(initial_report.fuzz_merges, 0);
    assert!(!initial_report.alert);
    assert_eq!(
        initial_report.summary_line(),
        "0/10 merges since last green T3 (fuzz: 0 merges since last green fuzz, tier=none)"
    );

    for expected in 1..=9 {
        let report =
            super::t3::record_merge(&state_path, super::t3::DEFAULT_MERGE_THRESHOLD).unwrap();
        assert_eq!(report.merges, expected);
        assert_eq!(report.fuzz_merges, expected);
        assert!(!report.alert, "should not alert at {expected}/10");
        assert_eq!(
            report.summary_line(),
            format!(
                "{expected}/10 merges since last green T3 (fuzz: {expected} merges since last green fuzz, tier=none)"
            )
        );
    }

    let tenth = super::t3::record_merge(&state_path, super::t3::DEFAULT_MERGE_THRESHOLD).unwrap();
    assert_eq!(tenth.merges, 10);
    assert_eq!(tenth.fuzz_merges, 10);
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

    // Green T3 with fuzz skipped/replay (`None`) resets T3 merge debt ONLY and
    // leaves fuzz debt untouched.
    let partial_reset = super::t3::record_green(
        &state_path,
        "0123456789abcdef0123456789abcdef01234567",
        super::t3_common::T3Mode::QuietWindow,
        None,
        "2026-11-30T18:00:00Z",
        super::t3::DEFAULT_MERGE_THRESHOLD,
    )
    .unwrap();
    assert_eq!(partial_reset.merges, 0);
    assert_eq!(partial_reset.fuzz_merges, 10);
    assert_eq!(partial_reset.last_green_fuzz_tier, None);
    assert!(!partial_reset.alert);
    assert_eq!(
        partial_reset.summary_line(),
        "0/10 merges since last green T3 (fuzz: 10 merges since last green fuzz, tier=none)"
    );

    // Green T3 with `FuzzTier::Deep` resets both T3 and fuzz merge debt.
    let deep_reset = super::t3::record_green(
        &state_path,
        "fedcba9876543210fedcba9876543210fedcba98",
        super::t3_common::T3Mode::QuietWindow,
        Some(super::t3::FuzzTier::Deep),
        "2026-11-30T19:00:00Z",
        super::t3::DEFAULT_MERGE_THRESHOLD,
    )
    .unwrap();
    assert_eq!(deep_reset.merges, 0);
    assert_eq!(deep_reset.fuzz_merges, 0);
    assert_eq!(
        deep_reset.last_green_fuzz_tier,
        Some(super::t3::FuzzTier::Deep)
    );
    assert_eq!(
        deep_reset.summary_line(),
        "0/10 merges since last green T3 (fuzz: 0 merges since last green fuzz, tier=deep)"
    );

    let reloaded = super::t3::load_state(&state_path).unwrap();
    assert_eq!(
        reloaded.last_green_commit.as_deref(),
        Some("fedcba9876543210fedcba9876543210fedcba98")
    );
    assert_eq!(
        reloaded.last_green_fuzz_commit.as_deref(),
        Some("fedcba9876543210fedcba9876543210fedcba98")
    );
    assert_eq!(
        reloaded.last_green_fuzz_tier,
        Some(super::t3::FuzzTier::Deep)
    );
    assert_eq!(reloaded.merges_since_last_green, 0);
    assert_eq!(reloaded.merges_since_last_green_fuzz, 0);
}

#[test]
fn t3_state_deserializes_legacy_four_field_json_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("t3-state.json");
    std::fs::write(
        &state_path,
        r#"{
  "last_green_commit": "0123456789abcdef0123456789abcdef01234567",
  "last_green_at": "2026-11-30T18:00:00Z",
  "merges_since_last_green": 4,
  "last_mode": "quiet-window"
}
"#,
    )
    .unwrap();
    let loaded = super::t3::load_state(&state_path).unwrap();
    assert_eq!(loaded.merges_since_last_green, 4);
    assert_eq!(loaded.last_green_fuzz_commit, None);
    assert_eq!(loaded.last_green_fuzz_at, None);
    assert_eq!(loaded.last_green_fuzz_tier, None);
    assert_eq!(loaded.merges_since_last_green_fuzz, 0);
}

#[cfg(unix)]
#[test]
fn t3_run_cli_validates_fuzz_and_perf_flags() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-run.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");

    // Valid flags pass dry-run preflight and report scope.
    for args in [
        &[
            "--dry-run",
            "--allow-non-main",
            "--skip-fuzz",
            "--perf=quick",
        ][..],
        &[
            "--dry-run",
            "--allow-non-main",
            "--fuzz=replay",
            "--perf",
            "full",
        ][..],
        &[
            "--dry-run",
            "--allow-non-main",
            "--fuzz",
            "quick",
            "--perf=full",
        ][..],
        &["--dry-run", "--allow-non-main", "--fuzz=deep"][..],
    ] {
        let mut cmd = Command::new(&script);
        strip_ambient_t3_env(&mut cmd);
        let out = cmd
            .args(args)
            .args([
                "--stress-base",
                "HEAD~1",
                "--records",
                records.to_str().unwrap(),
            ])
            .current_dir(repo_root)
            .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
            .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "args {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Invalid --fuzz / --perf values exit 2 with clear diagnostics.
    for bad in [
        &["--fuzz=bogus"][..],
        &["--fuzz", "turbo"][..],
        &["--perf=bogus"][..],
        &["--perf", "fast"][..],
    ] {
        let out = Command::new(&script)
            .args(bad)
            .current_dir(repo_root)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "bad args {bad:?} should exit 2, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn t3_debt_shell_fallback_rejects_empty_and_invalid_fuzz_mode() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-debt.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let sha = "1111111111111111111111111111111111111111";

    for bad in [
        &["status", "--fuzz-mode="][..],
        &["record-green", sha, "--fuzz-mode="][..],
        &["status", "--fuzz-mode=bogus"][..],
    ] {
        let out = Command::new(&script)
            .args(bad)
            .args(["--records", records.to_str().unwrap()])
            .current_dir(repo_root)
            .env("GOODFETCH_T3_SHELL_ONLY", "1")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "args {bad:?} should exit 2: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
fn init_temp_git_repo_commits(repo: &Path, count: usize) -> Vec<String> {
    use std::process::Command;

    std::fs::create_dir_all(repo).unwrap();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "--quiet", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test User"]);
    (1..=count)
        .map(|idx| {
            std::fs::write(repo.join("f.txt"), format!("v{idx}\n")).unwrap();
            git(&["add", "f.txt"]);
            git(&["commit", "--quiet", "--no-verify", "-m", &format!("c{idx}")]);
            git(&["rev-parse", "HEAD"])
        })
        .collect()
}

#[cfg(unix)]
fn checkout_detached(repo: &Path, sha: &str) {
    assert!(
        std::process::Command::new("git")
            .current_dir(repo)
            .args(["checkout", "--quiet", "--detach", sha])
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[test]
fn t3_debt_shell_fallback_matches_rust_fuzz_debt_semantics() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-debt.sh");
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let records = dir.path().join("records");
    let state_path = records.join("t3-state.json");
    let [sha1, sha2, sha3, sha4]: [String; 4] =
        init_temp_git_repo_commits(&repo, 4).try_into().unwrap();
    let run = |args: &[&str]| {
        Command::new(&script)
            .args(args)
            .args(["--records", records.to_str().unwrap()])
            .current_dir(&repo)
            .env("GOODFETCH_T3_SHELL_ONLY", "1")
            .output()
            .unwrap()
    };

    assert!(run(&["record-merge"]).status.success());
    let second_stdout = String::from_utf8_lossy(&run(&["record-merge"]).stdout).into_owned();
    assert!(
        second_stdout.contains("2/10 merges since last green T3")
            && second_stdout.contains("fuzz: 2 merges since last green fuzz, tier=none"),
        "unexpected record-merge output: {second_stdout}"
    );

    checkout_detached(&repo, &sha1);
    assert!(
        run(&[
            "record-green",
            &sha1,
            "--mode",
            "quiet-window",
            "--fuzz-mode",
            "off"
        ])
        .status
        .success()
    );
    let state = super::t3::load_state(&state_path).unwrap();
    assert_eq!(state.last_green_commit.as_deref(), Some(sha1.as_str()));
    assert_eq!(state.merges_since_last_green, 0);
    assert_eq!(state.merges_since_last_green_fuzz, 2);
    assert_eq!(state.last_green_fuzz_commit, None);
    assert_eq!(state.last_green_fuzz_tier, None);

    assert!(run(&["record-merge"]).status.success());
    checkout_detached(&repo, &sha2);
    assert!(
        run(&[
            "record-green",
            &sha2,
            "--mode",
            "disjoint-cores",
            "--fuzz-mode=replay"
        ])
        .status
        .success()
    );
    let state = super::t3::load_state(&state_path).unwrap();
    assert_eq!(state.last_green_commit.as_deref(), Some(sha1.as_str()));
    assert_eq!(state.merges_since_last_green, 1);
    assert_eq!(state.merges_since_last_green_fuzz, 3);
    assert_eq!(state.last_green_fuzz_commit, None);
    assert_eq!(state.last_green_fuzz_tier, None);

    for (sha, fuzz_args, expected_tier) in [
        (
            sha3.as_str(),
            &["--fuzz-mode", "quick"][..],
            super::t3::FuzzTier::Quick,
        ),
        (
            sha4.as_str(),
            &["--fuzz-mode=deep"][..],
            super::t3::FuzzTier::Deep,
        ),
    ] {
        assert!(run(&["record-merge"]).status.success());
        checkout_detached(&repo, sha);
        let mut args = vec!["record-green", sha, "--mode", "quiet-window"];
        args.extend_from_slice(fuzz_args);
        assert!(run(&args).status.success());
        let state = super::t3::load_state(&state_path).unwrap();
        assert_eq!(state.last_green_fuzz_commit.as_deref(), Some(sha));
        assert_eq!(state.last_green_fuzz_tier, Some(expected_tier));
        assert_eq!(state.merges_since_last_green, 0);
        assert_eq!(state.merges_since_last_green_fuzz, 0);
    }

    let status_stdout = String::from_utf8_lossy(&run(&["status"]).stdout).into_owned();
    assert!(
        status_stdout.contains("0/10 merges since last green T3")
            && status_stdout.contains("fuzz: 0 merges since last green fuzz, tier=deep"),
        "unexpected status output: {status_stdout}"
    );
}

#[cfg(unix)]
#[test]
fn t3_run_and_debt_fail_loudly_on_corrupt_t3_state_json() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let debt_script = repo_root.join("ci/t3-debt.sh");
    let t3_script = repo_root.join("ci/t3-run.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let state_path = records.join("t3-state.json");
    let lock_path = dir.path().join("goodfetch-bench-host.lock");

    // Missing file is NOT an error: returns exit 0 with empty stdout.
    let missing = Command::new(&debt_script)
        .args(["last-green", "--records", records.to_str().unwrap()])
        .current_dir(repo_root)
        .env("GOODFETCH_T3_SHELL_ONLY", "1")
        .output()
        .unwrap();
    assert!(missing.status.success(), "missing state must succeed");
    assert!(
        String::from_utf8_lossy(&missing.stdout).trim().is_empty(),
        "missing state must print empty stdout"
    );

    // Corrupt JSON fails loudly in shell fallback, Rust load_state, and ci/t3-run.sh.
    std::fs::write(&state_path, "{corrupt json").unwrap();
    assert!(
        super::t3::load_state(&state_path).is_err(),
        "Rust load_state must reject corrupt JSON"
    );
    let corrupt_shell = Command::new(&debt_script)
        .args(["last-green", "--records", records.to_str().unwrap()])
        .current_dir(repo_root)
        .env("GOODFETCH_T3_SHELL_ONLY", "1")
        .output()
        .unwrap();
    assert!(
        !corrupt_shell.status.success(),
        "shell fallback must fail loudly on corrupt t3-state.json"
    );

    let mut corrupt_t3_cmd = Command::new(&t3_script);
    strip_ambient_t3_env(&mut corrupt_t3_cmd);
    let corrupt_t3 = corrupt_t3_cmd
        .args([
            "--dry-run",
            "--allow-non-main",
            "--records",
            records.to_str().unwrap(),
        ])
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
        .output()
        .unwrap();
    assert!(
        !corrupt_t3.status.success(),
        "ci/t3-run.sh must fail loudly on corrupt t3-state.json"
    );
    let stderr = String::from_utf8_lossy(&corrupt_t3.stderr);
    assert!(
        stderr.contains("corrupt") || stderr.contains("failed to read T3 state"),
        "expected loud corrupt-state diagnostic, got:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn t3_state_rmw_serializes_under_advisory_flock() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let state_path = Arc::new(dir.path().join("t3-state.json"));
    let workers = 8usize;
    let increments_per_worker = 10usize;
    let mut handles = Vec::new();
    for _ in 0..workers {
        let path = Arc::clone(&state_path);
        handles.push(std::thread::spawn(move || {
            for _ in 0..increments_per_worker {
                super::t3::record_merge(&path, 10).expect("locked record_merge");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker panicked");
    }
    let final_state = super::t3::load_state(&state_path).expect("load final state");
    let expected = (workers * increments_per_worker) as u64;
    assert_eq!(final_state.merges_since_last_green, expected);
    assert_eq!(final_state.merges_since_last_green_fuzz, expected);
    assert!(
        dir.path().join("t3-state.json.lock").exists(),
        "advisory lock file must be created beside t3-state.json"
    );
}

#[cfg(unix)]
fn setup_reversed_parent_repo(work: &Path) -> (String, String, String) {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    std::fs::create_dir_all(work.join("ci")).unwrap();
    for script in [
        "t3-run.sh",
        "gate-host.sh",
        "gate-records.sh",
        "gate-variables.sh",
        "output-value.sh",
        "t3-debt.sh",
    ] {
        std::os::unix::fs::symlink(
            repo_root.join("ci").join(script),
            work.join("ci").join(script),
        )
        .unwrap();
    }

    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(work)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    git(&["init", "--quiet", "-b", "main"]);
    std::fs::write(work.join(".git/info/exclude"), "/ci\n/target\n").unwrap();
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test User"]);
    std::fs::write(work.join("a.txt"), "base\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "--quiet", "--no-verify", "-m", "base"]);
    let main_base = git(&["rev-parse", "HEAD"]);

    git(&["checkout", "--quiet", "-b", "feat"]);
    std::fs::write(work.join("feat.txt"), "feat\n").unwrap();
    git(&["add", "feat.txt"]);
    git(&["commit", "--quiet", "--no-verify", "-m", "feat"]);
    let feat_sha = git(&["rev-parse", "HEAD"]);

    git(&["checkout", "--quiet", "main"]);
    std::fs::write(work.join("main2.txt"), "main2\n").unwrap();
    git(&["add", "main2.txt"]);
    git(&["commit", "--quiet", "--no-verify", "-m", "main2"]);
    let main_2 = git(&["rev-parse", "HEAD"]);

    let tree = git(&["rev-parse", &format!("{feat_sha}^{{tree}}")]);
    let reversed_merge = git(&[
        "commit-tree",
        &tree,
        "-p",
        &feat_sha,
        "-p",
        &main_2,
        "-m",
        "Merge main into feat",
    ]);
    let canonical_merge = git(&[
        "commit-tree",
        &tree,
        "-p",
        &main_2,
        "-p",
        &reversed_merge,
        "-m",
        "Merge feat into main",
    ]);
    git(&["update-ref", "refs/remotes/origin/main", &canonical_merge]);
    (main_base, reversed_merge, canonical_merge)
}

#[cfg(unix)]
#[test]
fn t3_run_refuses_reversed_parent_head_and_allow_non_main_never_records_green() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("repo");
    let (main_base, reversed_merge, canonical_merge) = setup_reversed_parent_repo(&work);
    let checkout = |sha: &str| {
        assert!(
            Command::new("git")
                .current_dir(&work)
                .args(["checkout", "--quiet", "--detach", sha])
                .status()
                .unwrap()
                .success()
        );
    };

    let records = dir.path().join("records");
    let lock_path = dir.path().join("host.lock");
    let run_t3 = |extra_args: &[&str]| {
        let mut cmd = Command::new("bash");
        strip_ambient_t3_env(&mut cmd);
        cmd.current_dir(&work)
            .arg("ci/t3-run.sh")
            .args(extra_args)
            .args(["--records", records.to_str().unwrap()])
            .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
            .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
            .env("GOODFETCH_T3_AUTO_TRIAGE", "0")
            .output()
            .unwrap()
    };

    // 1. Reversed-parent commit (p2 of origin/main) is refused without --allow-non-main.
    checkout(&reversed_merge);
    let refused = run_t3(&["--dry-run"]);
    assert_eq!(
        refused.status.code(),
        Some(2),
        "reversed-parent HEAD must be refused:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("first-parent"),
        "expected first-parent refusal message: {}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // 2. Canonical origin/main first-parent commits succeed.
    for canonical in [&canonical_merge, &main_base] {
        checkout(canonical);
        let ok = run_t3(&["--dry-run", "--stress-base", &main_base]);
        assert!(
            ok.status.success(),
            "canonical first-parent {canonical} must pass:\n{}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    // 3. Reversed-parent commit with --allow-non-main passes green run WITHOUT updating t3-state.json.
    checkout(&reversed_merge);
    let stub_xtask = dir.path().join("stub-xtask");
    let stub_just = dir.path().join("stub-just");
    std::fs::write(
        &stub_xtask,
        "#!/usr/bin/env bash\nif [[ ${1:-} == quarantine && ${2:-} == exclude ]]; then\n  printf '{\"nextest\":[],\"vitest\":[],\"playwright\":[],\"pytest\":[]}\\n'\nfi\nexit 0\n",
    )
    .unwrap();
    std::fs::write(
        &stub_just,
        "#!/usr/bin/env bash\nfor arg in \"$@\"; do\n  if [[ $arg == _test-nextest-prepare ]]; then\n    meta_dir=${!#}\n    mkdir -p \"$meta_dir\"\n    printf 't3\\n' > \"$meta_dir/profile.txt\"\n    printf 'test\\n' > \"$meta_dir/cargo-profile.txt\"\n  fi\ndone\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub_xtask, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&stub_just, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut green_cmd = Command::new("bash");
    strip_ambient_t3_env(&mut green_cmd);
    let green_out = green_cmd
        .current_dir(&work)
        .args([
            "ci/t3-run.sh",
            "--schedule",
            "lanes",
            "--allow-non-main",
            "--no-resume",
            "--stress-base",
            &main_base,
            "--records",
            records.to_str().unwrap(),
        ])
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
        .env("GOODFETCH_XTASK_BIN", &stub_xtask)
        .env("JUST", &stub_just)
        .env("GOODFETCH_T3_AUTO_TRIAGE", "0")
        .output()
        .unwrap();
    assert!(
        green_out.status.success(),
        "--allow-non-main green run failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&green_out.stdout),
        String::from_utf8_lossy(&green_out.stderr)
    );
    assert!(
        !records.join("t3-state.json").exists(),
        "--allow-non-main must NEVER write or update t3-state.json"
    );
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
    let mut low_disk_cmd = Command::new(&script);
    strip_ambient_t3_env(&mut low_disk_cmd);
    let low_disk = low_disk_cmd
        .args(["--dry-run", "--records"])
        .arg(&records)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "999999")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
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

    let mut held_cmd = Command::new(&script);
    strip_ambient_t3_env(&mut held_cmd);
    let held = held_cmd
        .args(["--mode", "disjoint-cores", "--dry-run", "--records"])
        .arg(&records)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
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
    let run_dry = |mode: &str, extra_args: &[&str]| {
        let mut cmd = Command::new(&script);
        strip_ambient_t3_env(&mut cmd);
        cmd.args([
            "--mode",
            mode,
            "--dry-run",
            "--allow-non-main",
            "--stress-base",
            "HEAD~1",
            "--records",
        ])
        .arg(&records)
        .args(extra_args)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path);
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
    let quiet_default = run_dry("quiet-window", &[]);
    let expected_quiet = compute_budget_for_profile(
        &capacity,
        BudgetProfile::T3QuietWindow,
        BudgetOverrides::default(),
    );
    let expected_quiet_default = format!(
        "fail-fast=false, schedule=lanes-fold, cores={}, memory_high={}G",
        expected_quiet.allocated_cpus, expected_quiet.memory_high_gib
    );
    assert!(
        quiet_default.contains(&expected_quiet_default),
        "expected default lanes-fold `{expected_quiet_default}` in:\n{quiet_default}"
    );

    let quiet_stdout = run_dry("quiet-window", &["--serial"]);
    let expected_quiet_budget = format!(
        "fail-fast=false, schedule=serial, cores={}, memory_high={}G",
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

    let disjoint_stdout = run_dry("disjoint-cores", &["--serial"]);
    let expected_disjoint = compute_budget_for_profile(
        &capacity,
        BudgetProfile::T3DisjointCores,
        BudgetOverrides::default(),
    );
    let expected_budget = format!(
        "fail-fast=false, schedule=serial, cores={}, memory_high={}G",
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

/// `Form::Docs` is a first-class planned, recording form whose entries are all
/// `Kind::Step` (including `lint-documents` and the 4 docs-site verification
/// steps), while `Form::All` and `Form::T2` never duplicate `docs-samples-changed`
/// or `lint-documents` (`N5`, #4344).
#[test]
fn docs_and_quick_forms_include_docs_verification_without_duplicating_in_t2_or_all() {
    let docs_names: Vec<&str> = entries(Form::Docs)
        .iter()
        .map(|entry| {
            assert_eq!(
                entry.kind,
                Kind::Step,
                "every Form::Docs entry must be a recorded Kind::Step: {}",
                entry.name
            );
            entry.name
        })
        .collect();
    assert_eq!(
        docs_names,
        [
            "dco",
            "commit-messages",
            "floor-guard",
            "commit-leaks",
            "lint-documents",
            "docs-site-build",
            "docs-site-links",
            "docs-site-axe",
            "docs-samples-changed",
        ]
    );
    let quick_names: Vec<&str> = entries(Form::Quick)
        .iter()
        .map(|entry| entry.name)
        .collect();
    for expected in ["docs-site-build", "docs-site-links", "docs-samples-changed"] {
        assert!(
            quick_names.contains(&expected),
            "Form::Quick must include {expected}: {quick_names:?}"
        );
    }
    assert!(
        !quick_names.contains(&"docs-site-axe"),
        "Form::Quick must not include docs-site-axe (kept in Form::Docs, Form::T2, Form::All): {quick_names:?}"
    );
    assert!(!quick_names.contains(&"lint-documents"));

    let t2_names: Vec<&str> = entries(Form::T2).iter().map(|entry| entry.name).collect();
    assert!(t2_names.contains(&"docs-site-build"));
    assert!(t2_names.contains(&"docs-site-links"));
    assert!(t2_names.contains(&"docs-site-axe"));
    assert!(t2_names.contains(&"docs-samples-changed"));
    assert!(!t2_names.contains(&"lint-documents"));
    assert_eq!(Step::T2Suite.covered_by(), Some(Step::PreMerge));

    let all_names: Vec<&str> = entries(Form::All).iter().map(|entry| entry.name).collect();
    assert!(all_names.contains(&"docs-site-build"));
    assert!(all_names.contains(&"docs-site-links"));
    assert!(all_names.contains(&"docs-site-axe"));
    assert!(!all_names.contains(&"docs-samples-changed"));
    assert!(!all_names.contains(&"lint-documents"));
}

/// Non-site Markdown fast path (`N5`, #4344): when `change_selects_docs` is
/// false in `Form::Docs` or `Form::Quick`, docs-site build/links/axe/samples
/// plan as `Action::NotReached` and carry no fake green units, whereas when
/// `change_selects_docs` is true they run (and a stale ancestor `PreMerge`
/// does not falsely cover `DocsSamplesChanged` after a `Job::Docs` edit).
#[rstest]
#[case::docs(Form::Docs)]
#[case::quick(Form::Quick)]
fn docs_verification_fast_path_and_job_invalidation(#[case] form: Form) {
    let members = members();
    let lint_holds = || Ok(());

    // 1. Non-site change (change_selects_docs = false) -> NotReached even with no prior run.
    let head_non_site = Head {
        base: BASE,
        members: &members,
        shuffled: &BTreeSet::new(),
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
        change_selects_docs: false,
    };
    let expected_docs_steps: &[Step] = match form {
        Form::Docs => &[
            Step::DocsSiteBuild,
            Step::DocsSiteLinks,
            Step::DocsSiteAxe,
            Step::DocsSamplesChanged,
        ],
        Form::Quick => &[
            Step::DocsSiteBuild,
            Step::DocsSiteLinks,
            Step::DocsSamplesChanged,
        ],
        _ => unreachable!(),
    };
    let fast_plan = plan(&head_non_site, &earlier(&[], &[]), &BTreeMap::new());
    for &step in expected_docs_steps {
        let planned_step = fast_plan.iter().find(|p| p.step == step).unwrap();
        assert!(
            matches!(planned_step.action, Action::NotReached { .. }),
            "{form:?} {step:?} should be NotReached, got {:?}",
            planned_step.action
        );
        assert!(
            planned_step.carried.is_empty(),
            "NotReached must carry zero fake green units"
        );
    }
    if form == Form::Quick {
        assert!(
            !steps::runs_in(Step::DocsSiteAxe, Form::Quick),
            "Form::Quick must omit DocsSiteAxe"
        );
    }

    // 2. Docs change after an earlier full green run: Job::Docs in touched
    //    must force the form's docs steps to run (including DocsSamplesChanged,
    //    NOT falsely covered by the stale PreMerge pass from EARLIER).
    let record = full_green_run();
    let touched = Touched {
        jobs: BTreeSet::from([Job::Docs]),
        ..Touched::default()
    };
    let head_docs = Head {
        change_selects_docs: true,
        ..head_non_site
    };
    let prev = local_chain(Some(&record));
    let docs_plan = plan(
        &head_docs,
        &earlier(&prev, &[]),
        &touched_since_earlier(touched),
    );
    for &step in expected_docs_steps {
        assert!(
            matches!(action(&docs_plan, step), Action::Run { .. }),
            "{form:?} {step:?} must rerun when Job::Docs changed, got {:?}",
            action(&docs_plan, step)
        );
    }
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
    strip_ambient_t3_env(&mut cmd);
    cmd.args([
        "--mode",
        "disjoint-cores",
        "--dry-run",
        "--allow-non-main",
        "--stress-base",
        "HEAD~1",
        "--records",
    ])
    .arg(dir.path().join("records"))
    .current_dir(repo_root)
    .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
    .env("GOODFETCH_QUIET_SHARE_LOCK", dir.path().join("host.lock"))
    .env("GOODFETCH_T3_CORES", "4")
    .env("GOODFETCH_T3_MEMORY_HIGH_GB", "16");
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
            "fail-fast=false, schedule=lanes-fold, cores={expected_cores}, memory_high=16G"
        )),
        "expected T3 overrides in:\n{stdout}"
    );
}

/// Strips ambient T3, gate, nextest, insta, cgroup, and `CARGO_TARGET_DIR`
/// variables before a test applies its explicit `.env(...)` overrides so nested
/// `ci/t3-run.sh` test runs never inherit enclosing T3 runtime state (such as
/// `GOODFETCH_GATE_NO_RESUME` or `GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE`).
#[cfg(unix)]
fn strip_ambient_t3_env(cmd: &mut std::process::Command) {
    for key in ["CARGO_TARGET_DIR", "GATE_CGROUP_ROOT", "GATE_PROC_CGROUP"] {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars() {
        if key.starts_with("GOODFETCH_") || key.starts_with("NEXTEST_") || key.starts_with("INSTA_")
        {
            cmd.env_remove(&key);
        }
    }
}

#[cfg(unix)]
struct T3N06Fixture {
    work: std::path::PathBuf,
    records: std::path::PathBuf,
    lock_path: std::path::PathBuf,
    xtask_log: std::path::PathBuf,
    just_log: std::path::PathBuf,
    stub_xtask: std::path::PathBuf,
    stub_just: std::path::PathBuf,
    stub_nextest: std::path::PathBuf,
    fake_lazyfs: std::path::PathBuf,
    fake_fuse: std::path::PathBuf,
    path_with_tools: String,
    base_sha: String,
}

#[cfg(unix)]
impl T3N06Fixture {
    fn run_t3(&self, extra_args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
        self.run_t3_mode(true, extra_args, extra_env)
    }

    fn run_t3_mode(
        &self,
        no_resume: bool,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        self.run_t3_with_options(no_resume, true, true, extra_args, extra_env)
    }

    fn run_t3_with_options(
        &self,
        no_resume: bool,
        clear_state: bool,
        default_stress_base: bool,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let _ = std::fs::remove_file(&self.xtask_log);
        let _ = std::fs::remove_file(&self.just_log);
        if clear_state {
            let _ = std::fs::remove_file(self.records.join("t3-state.json"));
        }
        let mut cmd = std::process::Command::new("bash");
        strip_ambient_t3_env(&mut cmd);
        cmd.current_dir(&self.work)
            .args(["ci/t3-run.sh", "--mode", "quiet-window", "--serial"]);
        if no_resume {
            cmd.arg("--no-resume");
        }
        let has_stress_or_phase = extra_args
            .iter()
            .any(|arg| *arg == "--run-phase" || arg.starts_with("--stress-base"));
        if default_stress_base && !has_stress_or_phase {
            cmd.args(["--stress-base", &self.base_sha]);
        }
        cmd.arg("--records")
            .arg(&self.records)
            .args(extra_args)
            .env("PATH", &self.path_with_tools)
            .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
            .env("GOODFETCH_QUIET_SHARE_LOCK", &self.lock_path)
            .env("GOODFETCH_XTASK_BIN", &self.stub_xtask)
            .env("JUST", &self.stub_just)
            .env("GOODFETCH_REAL_CARGO_NEXTEST", &self.stub_nextest)
            .env("GOODFETCH_T3_AUTO_TRIAGE", "0")
            .env("GOODFETCH_LAZYFS", &self.fake_lazyfs)
            .env("GOODFETCH_T3_FUSE_DEV", &self.fake_fuse);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

#[cfg(unix)]
fn init_t3_n06_repo(repo_root: &Path, work: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    std::fs::create_dir_all(work.join("ci/test-health")).unwrap();
    for script in [
        "t3-run.sh",
        "gate-host.sh",
        "gate-records.sh",
        "gate-variables.sh",
        "output-value.sh",
        "t3-debt.sh",
        "nextest-skips.sh",
        "os-services.sh",
    ] {
        std::os::unix::fs::symlink(
            repo_root.join("ci").join(script),
            work.join("ci").join(script),
        )
        .unwrap();
    }
    for stub in ["ci/fuzz-nightly.sh", "ci/test-health/constrained.sh"] {
        let path = work.join(stub);
        std::fs::write(&path, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(work)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "--quiet", "-b", "main"]);
    std::fs::write(work.join(".git/info/exclude"), "/ci\n/target\n").unwrap();
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test User"]);
    git(&[
        "commit",
        "--quiet",
        "--allow-empty",
        "--no-verify",
        "-m",
        "c1",
    ]);
    let base_sha = git(&["rev-parse", "HEAD"]);
    git(&[
        "commit",
        "--quiet",
        "--allow-empty",
        "--no-verify",
        "-m",
        "c2",
    ]);
    let head_sha = git(&["rev-parse", "HEAD"]);
    git(&["update-ref", "refs/remotes/origin/main", &head_sha]);
    base_sha
}

#[cfg(unix)]
fn write_t3_n06_stub_xtask(dir: &Path, xtask_log: &Path) -> std::path::PathBuf {
    let stub_xtask = dir.join("stub-xtask");
    std::fs::write(
        &stub_xtask,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf 'xtask %s\n' "$*" >> '{}'
case "${{1:-}}" in
  quarantine)
    printf '{{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}}\n'
    ;;
  journeys)
    if [[ ${{2:-}} == listings ]]; then
      out_dir=""
      shift 2
      while [[ $# -gt 0 ]]; do
        case "$1" in
          --out) out_dir=$2; shift 2 ;;
          *) shift ;;
        esac
      done
      if [[ -n $out_dir ]]; then
        mkdir -p "$out_dir"
        printf '{{}}\n' >"$out_dir/nextest.json"
        printf '[]\n' >"$out_dir/vitest.json"
        printf '{{"tests":[]}}\n' >"$out_dir/pytest.json"
      fi
    fi
    ;;
  gate)
    case "${{2:-}}" in
      host-check) printf 'cores=4\nmemory_high_gb=8\n' ;;
      phase-checkpoint)
        case "${{3:-}}" in
          check) printf 'hit=false\n' ;;
          record) printf 'recorded=true\n' ;;
        esac
        ;;
      t3)
        case "${{3:-}}" in
          phase-plan) printf 'action=run\nreason=fresh\nmissing_crates=\nresume_exclude_expr=\n' ;;
          phase-record) printf 'recorded=true\n' ;;
          record-green) printf 'recorded-green\n' ;;
          record-fuzz-green) printf 'recorded-fuzz-green\n' ;;
          last-green)
            rec_dir=""
            shift 3
            while [[ $# -gt 0 ]]; do if [[ $1 == --records ]]; then rec_dir=$2; shift 2; else shift; fi; done
            if [[ -n $rec_dir && -f "$rec_dir/t3-state.json" ]]; then perl -MJSON::PP -0777 -e 'open my $f, "<", shift or exit 1; local $/; my $d = JSON::PP::decode_json(<$f>); print $d->{{last_green_commit}} if defined $d->{{last_green_commit}};' "$rec_dir/t3-state.json"; fi
            ;;
          write-junit-manifest)
            if [[ ${{TEST_FAIL_MANIFEST:-0}} == 1 ]]; then
              echo "simulated manifest write failure" >&2
              exit 9
            fi
            ;;
          schedule)
            if [[ -n ${{TEST_SCHEDULE_ACTION:-}} ]]; then
              junit_arg=""
              shift 3
              while [[ $# -gt 0 ]]; do
                case "$1" in
                  --junit-dir) junit_arg=$2; shift 2 ;;
                  *) shift ;;
                esac
              done
              mkdir -p "$junit_arg"
              if [[ $TEST_SCHEDULE_ACTION == write-manifest-fail ]]; then
                mkdir -p "$junit_arg/nextest-t3"
                printf '<testsuites tests="1"/>\n' >"$junit_arg/nextest-t3/nextest-t3.xml"
                printf '{{"sentinel":"scheduler-owned"}}\n' >"$junit_arg/manifest.json"
                exit 100
              elif [[ $TEST_SCHEDULE_ACTION == fuzz-receipt-only-fail ]]; then
                mkdir -p "$junit_arg/fuzz-run"
                printf '{{"schema_version":1,"commit":"deadbeef","mode":"deep","stage":"run","status":"fail","targets_expected":1,"targets_with_receipt":1,"failures":[]}}\n' >"$junit_arg/fuzz-run/fuzz-receipt.json"
                exit 1
              fi
            fi
            ;;
        esac
        ;;
    esac
    ;;
  test-tiers)
    printf 'none()\n'
    ;;
  results)
    if [[ ${{2:-}} == ingest && ${{TEST_FAIL_INGEST:-0}} == 1 ]]; then
      echo "simulated ingest failure" >&2
      exit 7
    fi
    ;;
esac
"#,
            xtask_log.display()
        ),
    )
    .unwrap();
    stub_xtask
}

#[cfg(unix)]
fn build_t3_n06_fixture(dir: &Path) -> T3N06Fixture {
    use std::os::unix::fs::PermissionsExt;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let work = dir.join("repo");
    let records = dir.join("records");
    let lock_path = dir.join("host.lock");
    let xtask_log = dir.join("xtask-calls.log");
    let just_log = dir.join("just-calls.log");
    std::fs::create_dir_all(&records).unwrap();
    let base_sha = init_t3_n06_repo(repo_root, &work);
    let stub_xtask = write_t3_n06_stub_xtask(dir, &xtask_log);
    let stub_just = dir.join("stub-just");
    std::fs::write(
        &stub_just,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
while [[ ${{1:-}} == *=* ]]; do shift; done
printf 'just %s\n' "$*" >> '{}'
case "${{1:-}}" in
  _test-nextest-prepare)
    meta_dir="$3"
    mkdir -p "$meta_dir"
    printf '{{}}\n' > "$meta_dir/binaries-metadata.json"
    printf '{{}}\n' > "$meta_dir/cargo-metadata.json"
    printf 't3\n' > "$meta_dir/profile.txt"
    printf 'test\n' > "$meta_dir/cargo-profile.txt"
    ;;
  _test-tools)
    mkdir -p target
    printf '{{}}\n' > target/test-tools.json
    ;;
esac
"#,
            just_log.display()
        ),
    )
    .unwrap();
    let stub_nextest = dir.join("stub-nextest");
    std::fs::write(
        &stub_nextest,
        "#!/usr/bin/env bash\nmkdir -p target/nextest/t3\nprintf '<testsuites tests=\"1\"/>\\n' > target/nextest/t3/junit.xml\n",
    )
    .unwrap();
    let fake_lazyfs = dir.join("fake-lazyfs");
    std::fs::write(&fake_lazyfs, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    let fake_fuse = dir.join("fake-fuse");
    std::fs::write(&fake_fuse, "").unwrap();
    let fake_tools = dir.join("fake-tools");
    std::fs::create_dir_all(&fake_tools).unwrap();
    for tool in ["valgrind", "gungraun-runner", "strace", "fusermount3"] {
        let p = fake_tools.join(tool);
        std::fs::write(&p, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for p in [&stub_xtask, &stub_just, &stub_nextest, &fake_lazyfs] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_with_tools = format!(
        "{}:{}",
        fake_tools.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    T3N06Fixture {
        work,
        records,
        lock_path,
        xtask_log,
        just_log,
        stub_xtask,
        stub_just,
        stub_nextest,
        fake_lazyfs,
        fake_fuse,
        path_with_tools,
        base_sha,
    }
}

#[cfg(unix)]
fn assert_d7_checkpoint_env(work: &Path, base_sha: &str) {
    let mut ck_cmd = std::process::Command::new("bash");
    strip_ambient_t3_env(&mut ck_cmd);
    let ck_out = ck_cmd
        .current_dir(work)
        .args([
            "-c",
            r#"
            set -euo pipefail
            fuzz_mode="deep"
            perf_mode="full"
            commit=$(git rev-parse HEAD)
            last_green=""
            gate_vars="GOOS=linux"
            eval "$(awk '/^checkpoint_name_for_phase\(\)/,/^checkpoint_check\(\)/' ci/t3-run.sh | sed '$d')"
            printf 'PERF:\n%s\nFUZZ_DEFAULT:\n%s\n' "$(checkpoint_env perf)" "$(checkpoint_env fuzz-32)"
            GOODFETCH_FUZZ_TARGET_SECONDS=2400
            printf 'FUZZ_SCALED:\n%s\n' "$(checkpoint_env fuzz-32)"
            "#,
        ])
        .output()
        .unwrap();
    assert!(
        ck_out.status.success(),
        "D7 checkpoint_env probe failed: {}",
        String::from_utf8_lossy(&ck_out.stderr)
    );
    let ck_stdout = String::from_utf8_lossy(&ck_out.stdout);
    assert!(
        ck_stdout.contains(&format!("GOODFETCH_PERF_BASE={base_sha}")),
        "expected resolved GOODFETCH_PERF_BASE={base_sha} in:\n{ck_stdout}"
    );
    assert!(
        ck_stdout.contains("GOODFETCH_FUZZ_TARGET_SECONDS=1800")
            && ck_stdout.contains("GOODFETCH_FUZZ_TARGET_SECONDS=2400"),
        "expected realized GOODFETCH_FUZZ_TARGET_SECONDS in:\n{ck_stdout}"
    );
}

/// Proof #6 (`N-06` + `D7` + `SPEC-1`):
/// - Failed `results ingest` fails `junit-scan` and blocks `record-green`, while
///   still emitting `target/t3-junit/manifest.json` before `results ingest`.
/// - `checkpoint_env` includes resolved `GOODFETCH_PERF_BASE` and realized
///   `GOODFETCH_FUZZ_TARGET_SECONDS`.
#[cfg(unix)]
#[test]
fn t3_n06_fail_closed_ingest_and_d7_checkpoint_env() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    let bad_ingest = fx.run_t3(&[], &[("TEST_FAIL_INGEST", "1")]);
    assert!(
        !bad_ingest.status.success(),
        "failed results ingest must fail T3:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&bad_ingest.stdout),
        String::from_utf8_lossy(&bad_ingest.stderr)
    );
    let log_1 = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        !log_1.contains("record-green"),
        "failed results ingest must never call record-green:\n{log_1}"
    );
    assert_manifest_precedes_ingest(&log_1, "failed ingest run");
    assert_d7_checkpoint_env(&fx.work, &fx.base_sha);
}

#[cfg(unix)]
#[test]
fn t3_realized_fuzz_target_seconds_matches_fuzz_nightly_deep_budget() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let mut cmd = std::process::Command::new("bash");
    strip_ambient_t3_env(&mut cmd);
    let out = cmd
        .current_dir(repo_root)
        .args([
            "-c",
            r#"
            set -euo pipefail
            fuzz_mode="deep"
            perf_mode="full"
            commit="0000000000000000000000000000000000000000"
            last_green=""
            gate_vars="GOOS=linux"
            eval "$(awk '/^checkpoint_name_for_phase\(\)/,/^checkpoint_check\(\)/' ci/t3-run.sh | sed '$d')"
            printf 'default=%s\n' "$(realized_fuzz_target_seconds)"
            printf '7200=%s\n' "$(GOODFETCH_FUZZ_SECONDS=7200 realized_fuzz_target_seconds)"
            printf '20=%s\n' "$(GOODFETCH_FUZZ_SECONDS=20 realized_fuzz_target_seconds)"
            printf '16c=%s\n' "$(gate_cores=16 realized_fuzz_target_seconds)"
            printf '16c_override=%s\n' "$(GOODFETCH_FUZZ_CORES=16 realized_fuzz_target_seconds)"
            printf 'share0=%s\n' "$(GOODFETCH_FUZZ_SECONDS=1 realized_fuzz_target_seconds)"
            printf 'invalid=%s\n' "$(GOODFETCH_FUZZ_SECONDS=abc realized_fuzz_target_seconds)"
            printf 'target=%s\n' "$(GOODFETCH_FUZZ_SECONDS=7200 GOODFETCH_FUZZ_TARGET_SECONDS=2400 realized_fuzz_target_seconds)"
            printf 'checkpoint=%s\n' "$(GOODFETCH_FUZZ_TARGET_SECONDS=2400 GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS=900 realized_fuzz_target_seconds)"
            printf 'real_root_16c=%s\n' "$(root="$PWD" gate_cores=16 realized_fuzz_target_seconds)"
            "#,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "realized_fuzz_target_seconds probe failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "default=1800",
        "7200=3600",
        "20=10",
        "16c=1200",
        "16c_override=1200",
        "share0=0",
        "invalid=abc",
        "target=2400",
        "checkpoint=900",
        "real_root_16c=1200",
    ] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "expected `{expected}` in realized_fuzz_target_seconds output:\n{stdout}"
        );
    }
}

/// Proof #6 (`N-06`): missing `/dev/fuse` in Linux `quiet-window` fails closed
/// without `--allow-partial`; with `--allow-partial` it skips cleanly and refuses
/// `record-green`.
#[cfg(target_os = "linux")]
#[test]
fn t3_n06_missing_fuse_fails_closed_and_skips_with_allow_partial() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    let missing_fuse_fail = fx.run_t3(
        &[],
        &[("GOODFETCH_T3_FUSE_DEV", "/nonexistent/goodfetch-fuse")],
    );
    assert!(
        !missing_fuse_fail.status.success(),
        "missing /dev/fuse in Linux quiet-window must fail closed"
    );
    let missing_fuse_err = String::from_utf8_lossy(&missing_fuse_fail.stderr);
    assert!(
        missing_fuse_err.contains("lazyfs-smoke"),
        "expected lazyfs-smoke failure:\n{missing_fuse_err}"
    );

    let allow_partial = fx.run_t3(
        &["--allow-partial"],
        &[("GOODFETCH_T3_FUSE_DEV", "/nonexistent/goodfetch-fuse")],
    );
    assert!(
        allow_partial.status.success(),
        "--allow-partial should succeed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&allow_partial.stdout),
        String::from_utf8_lossy(&allow_partial.stderr)
    );
    let partial_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        !partial_log.contains("record-green"),
        "--allow-partial must refuse record-green:\n{partial_log}"
    );
}

/// Proof #6 (`N-06` + `H1-B` `--stress-base` + `D3`): `--fuzz=off` and
/// `--perf=quick` refuse `record-green` on canonical `origin/main` while
/// forwarding `--stress-base` to `just stress`.
#[cfg(unix)]
#[test]
fn t3_n06_partial_scope_flags_refuse_record_green_and_pass_stress_base() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    for flag in ["--fuzz=off", "--perf=quick"] {
        let partial_run = fx.run_t3(&[flag, "--stress-base", &fx.base_sha], &[]);
        assert!(
            partial_run.status.success(),
            "{flag} run failed:\nstdout:{}\nstderr:{}",
            String::from_utf8_lossy(&partial_run.stdout),
            String::from_utf8_lossy(&partial_run.stderr)
        );
        let stdout = String::from_utf8_lossy(&partial_run.stdout);
        assert!(
            stdout.contains("REFUSING t3-debt record-green"),
            "expected refusal notice for {flag}:\n{stdout}"
        );
        let xlog = std::fs::read_to_string(&fx.xtask_log).unwrap();
        assert!(
            !xlog.contains("record-green"),
            "{flag} must NEVER invoke record-green:\n{xlog}"
        );
        let jlog = std::fs::read_to_string(&fx.just_log).unwrap();
        assert!(
            jlog.contains(&format!("just stress {}", fx.base_sha)),
            "expected --stress-base {} in just log:\n{jlog}",
            fx.base_sha
        );
    }
}

#[cfg(unix)]
fn path_without_tool(base_path: &str, excluded: &str, scratch: &Path) -> String {
    let mut kept = Vec::new();
    for (idx, dir) in std::env::split_paths(base_path).enumerate() {
        if !dir.join(excluded).exists() {
            kept.push(dir);
            continue;
        }
        let filtered = scratch.join(format!("bin-{idx}"));
        std::fs::create_dir_all(&filtered).unwrap();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name == excluded {
                    continue;
                }
                let _ = std::os::unix::fs::symlink(entry.path(), filtered.join(name));
            }
        }
        kept.push(filtered);
    }
    std::env::join_paths(kept)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
fn assert_manifest_precedes_ingest(xtask_log: &str, label: &str) {
    let manifest_pos = xtask_log.find("xtask gate t3 write-junit-manifest ");
    let ingest_pos = xtask_log.find("xtask results ingest ");
    assert!(
        manifest_pos.is_some() && ingest_pos.is_some(),
        "{label}: expected both write-junit-manifest and results ingest in xtask log:\n{xtask_log}"
    );
    assert!(
        manifest_pos.unwrap() < ingest_pos.unwrap(),
        "{label}: write-junit-manifest must run BEFORE results ingest:\n{xtask_log}"
    );
}

#[cfg(unix)]
fn assert_metrology_outputs_and_checkpoints(
    fx: &T3N06Fixture,
    xtask_log: &str,
    expect_present: bool,
    label: &str,
) {
    for phase in ["counts-deep", "perf"] {
        let xml = fx
            .work
            .join(format!("target/t3-junit/{phase}/metrology-{phase}.xml"));
        assert_eq!(
            xml.exists(),
            expect_present,
            "{label}: unexpected metrology XML state for {phase}: {}",
            xml.display()
        );
    }
    let records: Vec<&str> = xtask_log
        .lines()
        .filter(|line| line.starts_with("xtask gate phase-checkpoint record "))
        .collect();
    assert!(
        records
            .iter()
            .any(|line| line.contains(" --phase daemon-soak ")),
        "{label}: expected non-skipped checkpoint phase to record:\n{xtask_log}"
    );
    for phase in ["counts-deep", "perf"] {
        let flag = format!(" --phase {phase} ");
        assert_eq!(
            records.iter().any(|line| line.contains(&flag)),
            expect_present,
            "{label}: unexpected PhaseCheckpoint record state for {phase}:\n{xtask_log}"
        );
    }
    assert_manifest_precedes_ingest(xtask_log, label);
}

/// Proof #6 (`SPEC-3`): missing `gungraun-runner` (with `valgrind` present)
/// fails closed in Linux `quiet-window` without `--allow-partial`.
#[cfg(target_os = "linux")]
#[test]
fn t3_n06_missing_gungraun_fails_closed_in_linux_quiet_window() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());
    let path_no_gungraun = path_without_tool(
        &fx.path_with_tools,
        "gungraun-runner",
        &dir.path().join("no-gungraun"),
    );

    let fail_out = fx.run_t3(&[], &[("PATH", &path_no_gungraun)]);
    assert!(
        !fail_out.status.success(),
        "missing gungraun-runner in Linux quiet-window must fail closed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        stderr.contains("gungraun-runner") && stderr.contains("counts-deep"),
        "expected gungraun-runner fail-closed diagnostic:\n{stderr}"
    );
    let fail_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        !fail_log.contains("record-green"),
        "missing gungraun-runner must never call record-green:\n{fail_log}"
    );
}

/// Proof #6 (`SPEC-1` / `SPEC-2` / `SPEC-3` / `SPEC-5` / `STD-1`):
/// - With `--allow-partial` and missing `gungraun-runner`, skipped
///   `counts-deep`/`perf` (`phase_was_skipped=true`) emit NO synthetic passing
///   metrology JUnit XML and record NO signed green `PhaseCheckpoint`.
/// - Positive control: with `gungraun-runner` present and resume enabled,
///   metrology XMLs and `PhaseCheckpoint`s ARE recorded.
/// - In both cases, `run_junit_scan` writes `target/t3-junit/manifest.json`
///   BEFORE `results ingest`.
#[cfg(unix)]
#[test]
fn t3_n06_gungraun_skipped_checkpoints_and_manifest_order() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());
    let path_no_gungraun = path_without_tool(
        &fx.path_with_tools,
        "gungraun-runner",
        &dir.path().join("no-gungraun"),
    );

    let skip_out = fx.run_t3_mode(false, &["--allow-partial"], &[("PATH", &path_no_gungraun)]);
    assert!(
        skip_out.status.success(),
        "--allow-partial with missing gungraun-runner must succeed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&skip_out.stdout),
        String::from_utf8_lossy(&skip_out.stderr)
    );
    let skip_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(!skip_log.contains("record-green"));
    assert_metrology_outputs_and_checkpoints(&fx, &skip_log, false, "allow-partial skipped");

    let full_out = fx.run_t3_mode(false, &["--fuzz=off"], &[]);
    assert!(
        full_out.status.success(),
        "positive control run failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&full_out.stdout),
        String::from_utf8_lossy(&full_out.stderr)
    );
    let full_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert_metrology_outputs_and_checkpoints(&fx, &full_log, true, "positive control");
}

#[cfg(unix)]
#[test]
fn t3_junit_scan_fails_closed_on_zero_xml_or_manifest_error_and_footer_preserves_scheduler_manifest()
 {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());
    let junit_dir = fx.work.join("target/t3-junit");

    // 1) Non-skipped JUnit-producing phase recorded (`phase-exit.json`) with
    //    zero discovered XML files -> `junit-scan` must exit non-zero (`X-07`).
    let nextest_dir = junit_dir.join("nextest-t3");
    std::fs::create_dir_all(&nextest_dir).unwrap();
    std::fs::write(
        nextest_dir.join("phase-exit.json"),
        "{\"phase\":\"nextest-t3\",\"exit_status\":0}\n",
    )
    .unwrap();
    let zero_xml = fx.run_t3_mode(
        false,
        &["--run-phase", "junit-scan"],
        &[(
            "GOODFETCH_GATE_RUNTIME_T3_JUNIT_DIR",
            junit_dir.to_str().unwrap(),
        )],
    );
    assert!(
        !zero_xml.status.success(),
        "junit-scan must fail closed on 0 XML files after a non-skipped JUnit-producing phase:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&zero_xml.stdout),
        String::from_utf8_lossy(&zero_xml.stderr)
    );
    assert!(
        String::from_utf8_lossy(&zero_xml.stderr).contains("zero JUnit XML files"),
        "expected explicit zero-XML error on stderr:\n{}",
        String::from_utf8_lossy(&zero_xml.stderr)
    );

    // 2) When XML exists and `write-junit-manifest` fails, `junit-scan` must
    //    propagate the non-zero exit status instead of downgrading to a warning (`X-07`).
    std::fs::write(
        nextest_dir.join("nextest-t3.xml"),
        "<testsuites tests=\"1\"/>\n",
    )
    .unwrap();
    let bad_manifest = fx.run_t3_mode(
        false,
        &["--run-phase", "junit-scan"],
        &[
            (
                "GOODFETCH_GATE_RUNTIME_T3_JUNIT_DIR",
                junit_dir.to_str().unwrap(),
            ),
            ("TEST_FAIL_MANIFEST", "1"),
        ],
    );
    assert!(
        !bad_manifest.status.success(),
        "junit-scan must fail closed when write-junit-manifest fails:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&bad_manifest.stdout),
        String::from_utf8_lossy(&bad_manifest.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad_manifest.stderr).contains("failed to write canonical"),
        "expected canonical manifest error on stderr:\n{}",
        String::from_utf8_lossy(&bad_manifest.stderr)
    );

    // 3) Scheduled mode failure footer must NOT clobber `t3 schedule`'s manifest (`X-07`).
    std::fs::write(&fx.xtask_log, "").unwrap();
    let sched_fail = fx.run_t3_mode(
        false,
        &["--schedule", "lanes-fold", "--fuzz=off"],
        &[("TEST_SCHEDULE_ACTION", "write-manifest-fail")],
    );
    assert_eq!(sched_fail.status.code(), Some(100));
    let manifest_raw = std::fs::read_to_string(junit_dir.join("manifest.json")).unwrap();
    assert!(
        manifest_raw.contains("scheduler-owned"),
        "failure footer must not overwrite scheduler's manifest.json: {manifest_raw}"
    );
    let xlog_sched = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        !xlog_sched.contains("xtask gate t3 write-junit-manifest "),
        "failure footer must not invoke write-junit-manifest when scheduler already wrote manifest.json:\n{xlog_sched}"
    );

    // 4) Failure footer triggers `triage-from-junit` when ONLY `fuzz-receipt.json`
    //    exists under `target/t3-junit/` with zero `*.xml` files (`X-40`).
    let _ = std::fs::remove_dir_all(&junit_dir);
    std::fs::write(&fx.xtask_log, "").unwrap();
    let fuzz_fail = fx.run_t3_mode(
        false,
        &["--schedule", "lanes-fold", "--fuzz=deep"],
        &[
            ("TEST_SCHEDULE_ACTION", "fuzz-receipt-only-fail"),
            ("GOODFETCH_T3_AUTO_TRIAGE", "1"),
        ],
    );
    assert_eq!(fuzz_fail.status.code(), Some(1));
    let xlog_fuzz = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        xlog_fuzz.contains("xtask triage-from-junit "),
        "failure footer must invoke triage-from-junit on fuzz-receipt.json even with zero XML files:\n{xlog_fuzz}"
    );
}

#[cfg(unix)]
#[test]
fn t3_debt_shell_fallback_refuses_dirty_tree_outside_rnd_and_mismatched_head() {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-debt.sh");
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let records = dir.path().join("records");
    let state_path = records.join("t3-state.json");
    let [c1, c2]: [String; 2] = init_temp_git_repo_commits(&repo, 2).try_into().unwrap();

    let run = |args: &[&str]| {
        Command::new(&script)
            .args(args)
            .args(["--records", records.to_str().unwrap()])
            .current_dir(&repo)
            .env("GOODFETCH_T3_SHELL_ONLY", "1")
            .output()
            .unwrap()
    };

    // Mismatched HEAD is refused on both record-green and record-fuzz-green.
    let mismatch_g = run(&["record-green", &c1, "--mode", "quiet-window"]);
    assert!(!mismatch_g.status.success());
    let mismatch_f = run(&["record-fuzz-green", &c1, "--fuzz-mode", "deep"]);
    assert!(!mismatch_f.status.success());
    assert!(!state_path.exists());

    // Dirty strictly under `rnd/` is allowed.
    std::fs::create_dir_all(repo.join("rnd")).unwrap();
    std::fs::write(repo.join("rnd/notes.md"), "ok\n").unwrap();
    let rnd_ok = run(&["record-green", &c2, "--mode", "quiet-window"]);
    assert!(
        rnd_ok.status.success(),
        "dirty rnd/ must remain allowed: {}",
        String::from_utf8_lossy(&rnd_ok.stderr)
    );
    let baseline_state = std::fs::read_to_string(&state_path).unwrap();

    // Control #8 (`X-05`): dirty outside `rnd/` refuses both commands without mutating state.
    std::fs::write(repo.join("outside.txt"), "dirty\n").unwrap();
    let dirty_g = run(&[
        "record-green",
        &c2,
        "--mode",
        "quiet-window",
        "--fuzz-mode",
        "deep",
    ]);
    assert!(!dirty_g.status.success());
    let dirty_f = run(&["record-fuzz-green", &c2, "--fuzz-mode", "deep"]);
    assert!(!dirty_f.status.success());
    assert_eq!(
        std::fs::read_to_string(&state_path).unwrap(),
        baseline_state
    );
}

#[cfg(unix)]
#[test]
fn t3_x05_dirty_worktree_outside_rnd_fails_fast_while_rnd_remains_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    // Dirty strictly under `rnd/` is allowed on canonical T3.
    std::fs::create_dir_all(fx.work.join("rnd")).unwrap();
    std::fs::write(fx.work.join("rnd/scratch.txt"), "ok\n").unwrap();
    let rnd_ok = fx.run_t3(&["--dry-run"], &[]);
    assert!(
        rnd_ok.status.success(),
        "dirty rnd/ must remain allowed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&rnd_ok.stdout),
        String::from_utf8_lossy(&rnd_ok.stderr)
    );

    // Control #8 (`X-05`): dirty file outside `rnd/` fails fast (exit 2) without `--allow-non-main`.
    std::fs::write(fx.work.join("untracked.txt"), "dirty\n").unwrap();
    let dirty_fail = fx.run_t3(&["--dry-run"], &[]);
    assert_eq!(
        dirty_fail.status.code(),
        Some(2),
        "dirty worktree outside rnd/ must fail fast with exit 2:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&dirty_fail.stdout),
        String::from_utf8_lossy(&dirty_fail.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dirty_fail.stderr).contains("uncommitted changes outside rnd/"),
        "expected dirty worktree diagnostic:\n{}",
        String::from_utf8_lossy(&dirty_fail.stderr)
    );
}

#[cfg(unix)]
#[test]
fn t3_x06_null_last_green_requires_stress_base_and_narrower_base_marks_partial_scope() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    // Add a third commit so we have c1 (`base_sha`) -> c2 (`mid_sha`) -> c3 (`head_sha`).
    let git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&fx.work)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let mid_sha = git(&["rev-parse", "HEAD"]);
    git(&[
        "commit",
        "--quiet",
        "--allow-empty",
        "--no-verify",
        "-m",
        "c3",
    ]);
    let head_sha = git(&["rev-parse", "HEAD"]);
    git(&["update-ref", "refs/remotes/origin/main", &head_sha]);

    // 1. Null `last_green_commit` without `--stress-base` fails closed (exit 2).
    let missing_base = fx.run_t3_with_options(true, true, false, &["--dry-run"], &[]);
    assert_eq!(
        missing_base.status.code(),
        Some(2),
        "null last_green without --stress-base must fail closed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&missing_base.stdout),
        String::from_utf8_lossy(&missing_base.stderr)
    );
    assert!(
        String::from_utf8_lossy(&missing_base.stderr).contains("--stress-base"),
        "expected --stress-base guidance:\n{}",
        String::from_utf8_lossy(&missing_base.stderr)
    );

    // 2. Non-null `last_green_commit` (`c1`) with narrower `--stress-base` (`c2`)
    //    marks partial scope and refuses `record-green`.
    let state_path = fx.records.join("t3-state.json");
    super::t3::record_green(
        &state_path,
        &fx.base_sha,
        super::t3_common::T3Mode::QuietWindow,
        None,
        "2026-12-06T00:00:00Z",
        10,
    )
    .unwrap();
    let narrower = fx.run_t3_with_options(true, false, false, &["--stress-base", &mid_sha], &[]);
    assert!(
        narrower.status.success(),
        "narrower --stress-base run failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&narrower.stdout),
        String::from_utf8_lossy(&narrower.stderr)
    );
    let stdout = String::from_utf8_lossy(&narrower.stdout);
    assert!(
        stdout.contains("REFUSING t3-debt record-green"),
        "narrower --stress-base must refuse record-green:\n{stdout}"
    );
    let xlog = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(
        !xlog.contains("record-green"),
        "narrower --stress-base must NEVER invoke record-green:\n{xlog}"
    );
}

#[cfg(unix)]
#[test]
fn t3_x03_swarm_dst_proptest_checkpoint_keys_realized_proptest_cases() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let mut cmd = std::process::Command::new("bash");
    strip_ambient_t3_env(&mut cmd);
    let out = cmd
        .current_dir(repo_root)
        .env_remove("PROPTEST_CASES")
        .args([
            "-c",
            r#"
            set -euo pipefail
            fuzz_mode="deep"
            perf_mode="full"
            commit="0000000000000000000000000000000000000000"
            last_green=""
            eval "$(awk '/^checkpoint_name_for_phase\(\)/,/^checkpoint_check\(\)/' ci/t3-run.sh | sed '$d')"
            gate_vars="CARGO_INCREMENTAL=0"
            unset_env=$(checkpoint_env swarm-dst-proptest)
            gate_vars=$(printf 'CARGO_INCREMENTAL=0\nPROPTEST_CASES=256')
            explicit_256_env=$(PROPTEST_CASES=256 checkpoint_env swarm-dst-proptest)
            gate_vars=$(printf 'CARGO_INCREMENTAL=0\nPROPTEST_CASES=1')
            reduced_1_env=$(PROPTEST_CASES=1 checkpoint_env swarm-dst-proptest)
            printf 'UNSET_EQ_256=%s\n' "$([[ $unset_env == "$explicit_256_env" ]] && echo true || echo false)"
            printf 'UNSET_EQ_1=%s\n' "$([[ $unset_env == "$reduced_1_env" ]] && echo true || echo false)"
            printf 'COUNT_256=%s\n' "$(printf '%s\n' "$explicit_256_env" | grep -c '^PROPTEST_CASES=')"
            printf 'UNSET:\n%s\nREDUCED:\n%s\n' "$unset_env" "$reduced_1_env"
            "#,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "proptest checkpoint_env probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("UNSET_EQ_256=true"), "{stdout}");
    assert!(stdout.contains("UNSET_EQ_1=false"), "{stdout}");
    assert!(stdout.contains("COUNT_256=1"), "{stdout}");
    assert!(stdout.contains("PROPTEST_CASES=256"), "{stdout}");
    assert!(stdout.contains("PROPTEST_CASES=1"), "{stdout}");
}

#[cfg(target_os = "linux")]
#[test]
fn t3_x09_missing_strace_fails_closed_in_linux_quiet_window_and_skips_with_allow_partial() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());
    let path_no_strace =
        path_without_tool(&fx.path_with_tools, "strace", &dir.path().join("no-strace"));

    // Control #7 (`X-09`): missing `strace` fails closed in Linux quiet-window without `--allow-partial`.
    let fail_out = fx.run_t3(&[], &[("PATH", &path_no_strace)]);
    assert!(
        !fail_out.status.success(),
        "missing strace in Linux quiet-window must fail closed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        stderr.contains("strace") && stderr.contains("counts-deep"),
        "expected strace fail-closed diagnostic:\n{stderr}"
    );
    let fail_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(!fail_log.contains("record-green"));

    // With `--allow-partial`, skips counts-deep cleanly and blocks `record-green`.
    let partial_out = fx.run_t3(&["--allow-partial"], &[("PATH", &path_no_strace)]);
    assert!(
        partial_out.status.success(),
        "--allow-partial with missing strace must succeed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&partial_out.stdout),
        String::from_utf8_lossy(&partial_out.stderr)
    );
    let partial_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(!partial_log.contains("record-green"));
}

#[cfg(target_os = "linux")]
#[test]
fn t3_x16_unenforced_cgroup_fails_closed_and_blocks_record_green_with_allow_partial() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let constrained_dst = fx.work.join("ci/test-health/constrained.sh");
    std::fs::remove_file(&constrained_dst).unwrap();
    std::os::unix::fs::symlink(
        repo_root.join("ci/test-health/constrained.sh"),
        &constrained_dst,
    )
    .unwrap();

    // Put failing systemctl/systemd-run and a stub just ahead of fx.path_with_tools.
    let fail_cg = dir.path().join("fail-cg-bin");
    std::fs::create_dir_all(&fail_cg).unwrap();
    for tool in ["systemctl", "systemd-run"] {
        let p = fail_cg.join(tool);
        std::fs::write(&p, "#!/usr/bin/env bash\nexit 1\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let stub_just = fail_cg.join("just");
    std::fs::write(&stub_just, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    std::fs::set_permissions(&stub_just, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_fail_cg = format!("{}:{}", fail_cg.display(), fx.path_with_tools);

    // Without --allow-partial in Linux quiet-window T3: fails closed.
    let fail_out = fx.run_t3(&[], &[("PATH", &path_fail_cg)]);
    assert!(
        !fail_out.status.success(),
        "unenforced constrained.sh in Linux quiet-window must fail closed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let fail_env: crate::phase_env::PhaseEnv = serde_json::from_str(
        &std::fs::read_to_string(
            fx.work
                .join("target/t3-junit/constrained-shuffled/phase-env.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        fail_env.cgroup_enforcement,
        Some(crate::phase_env::CgroupEnforcement::Unenforced)
    );
    assert_eq!(fail_env.cpu_quota, None);
    assert_eq!(fail_env.memory_high, None);
    assert_eq!(fail_env.allowed_cpus, None);
    let fail_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(!fail_log.contains("record-green"));

    // With --allow-partial: runs bare, records partial-scope reason, and refuses record-green.
    let partial_out = fx.run_t3(&["--allow-partial"], &[("PATH", &path_fail_cg)]);
    assert!(
        partial_out.status.success(),
        "--allow-partial with unenforced cgroup must succeed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&partial_out.stdout),
        String::from_utf8_lossy(&partial_out.stderr)
    );
    let partial_stdout = String::from_utf8_lossy(&partial_out.stdout);
    assert!(
        partial_stdout.contains("REFUSING t3-debt record-green"),
        "expected REFUSING t3-debt record-green:\n{partial_stdout}"
    );
    assert!(
        partial_stdout.contains("constrained-shuffled ran without cgroup enforcement"),
        "expected partial-scope reason in output:\n{partial_stdout}"
    );
    let reasons = std::fs::read_to_string(
        fx.work
            .join("target/t3-nextest-metadata/partial-scope.reasons"),
    )
    .unwrap();
    assert!(
        reasons.contains("constrained-shuffled ran without cgroup enforcement"),
        "expected partial-scope.reasons entry:\n{reasons}"
    );
    let partial_env: crate::phase_env::PhaseEnv = serde_json::from_str(
        &std::fs::read_to_string(
            fx.work
                .join("target/t3-junit/constrained-shuffled/phase-env.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        partial_env.cgroup_enforcement,
        Some(crate::phase_env::CgroupEnforcement::Unenforced)
    );
    assert_eq!(partial_env.cpu_quota, None);
    assert_eq!(partial_env.memory_high, None);
    let partial_log = std::fs::read_to_string(&fx.xtask_log).unwrap();
    assert!(!partial_log.contains("record-green"));
}

#[cfg(unix)]
#[test]
fn t3_e4_top_level_scrubs_leaked_runtime_vars_while_run_phase_honors_them() {
    let dir = tempfile::tempdir().unwrap();
    let fx = build_t3_n06_fixture(dir.path());

    // Top-level invocation with leaked internal runtime vars must scrub and log every one,
    // so leaked `GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE=HEAD~1` cannot bypass X-06.
    let top_level = fx.run_t3_with_options(
        true,
        true,
        false,
        &["--dry-run"],
        &[
            ("GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL", "1"),
            ("GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE", "HEAD~1"),
            ("GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S", "1"),
            ("GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS", "1"),
            ("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-1"),
        ],
    );
    assert_eq!(
        top_level.status.code(),
        Some(2),
        "leaked STRESS_BASE must be scrubbed so X-06 still fails closed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&top_level.stdout),
        String::from_utf8_lossy(&top_level.stderr)
    );
    let stderr = String::from_utf8_lossy(&top_level.stderr);
    for var in [
        "GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL",
        "GOODFETCH_GATE_RUNTIME_T3_STRESS_BASE",
        "GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S",
        "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS",
        "GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS",
    ] {
        assert!(
            stderr.contains(var),
            "expected scrubbed variable `{var}` in warning:\n{stderr}"
        );
    }

    // Scheduler-spawned `--run-phase` invocation continues honoring runtime vars without scrubbing.
    let junit_dir = fx.work.join("target/t3-junit/nextest-t3");
    std::fs::create_dir_all(&junit_dir).unwrap();
    std::fs::write(
        junit_dir.join("nextest-t3.xml"),
        "<testsuites tests=\"1\"/>\n",
    )
    .unwrap();
    let child = fx.run_t3_with_options(
        false,
        true,
        false,
        &["--run-phase", "junit-scan"],
        &[
            ("GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL", "1"),
            ("GOODFETCH_GATE_RUNTIME_T3_TIMEOUT_S", "45"),
            (
                "GOODFETCH_GATE_RUNTIME_T3_JUNIT_DIR",
                fx.work.join("target/t3-junit").to_str().unwrap(),
            ),
        ],
    );
    assert!(
        child.status.success(),
        "--run-phase child failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&child.stderr).contains("scrubbed leaked ambient T3 runtime"),
        "--run-phase must not scrub scheduler runtime vars:\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

#[cfg(unix)]
#[test]
fn t3_x28_junit_scan_timeout_budget_is_900s_and_honors_override() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let mut cmd = std::process::Command::new("bash");
    strip_ambient_t3_env(&mut cmd);
    let out = cmd
        .current_dir(repo_root)
        .args([
            "-c",
            r#"
            set -euo pipefail
            eval "$(awk '/^phase_timeout_seconds\(\)/,/^}/' ci/t3-run.sh)"
            printf 'junit-scan=%s\n' "$(phase_timeout_seconds junit-scan)"
            printf 'journeys=%s\n' "$(phase_timeout_seconds journeys)"
            printf 'conformance=%s\n' "$(phase_timeout_seconds conformance)"
            printf 'override=%s\n' "$(GOODFETCH_T3_TIMEOUT_JUNIT_SCAN_S=1200 phase_timeout_seconds junit-scan)"
            "#,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "phase_timeout_seconds probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "junit-scan=900",
        "journeys=300",
        "conformance=300",
        "override=1200",
    ] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "expected `{expected}` in:\n{stdout}"
        );
    }
}

#[cfg(unix)]
#[test]
fn t3_run_sh_snapshot_phase_junit_and_phase_exit_json_fail_closed_under_or_capture() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = std::process::Command::new("bash");
    strip_ambient_t3_env(&mut cmd);
    let out = cmd
        .current_dir(repo_root)
        .env("TEST_WORK", dir.path())
        .args([
            "-c",
            r#"
            set -euo pipefail
            eval "$(awk '/^move_nextest_profile_junit\(\)/,/^# Emits a minimal JUnit/' ci/t3-run.sh | sed '$d')"

            root="$TEST_WORK/root"
            xtask_target_root="$TEST_WORK/xtask-target"
            t3_junit_dir="$TEST_WORK/t3-junit"
            mkdir -p "$root/target/junit" "$xtask_target_root/nextest/t3" "$t3_junit_dir"

            # 1) mkdir -p fails inside move_nextest_profile_junit under `|| snap_rc=$?`
            printf '<testsuites/>' >"$xtask_target_root/nextest/t3/junit.xml"
            : >"$t3_junit_dir/nextest-t3"
            snap_rc=0
            snapshot_phase_junit "nextest-t3" 2>/dev/null || snap_rc=$?
            printf 'case1_rc=%d case1_src=%s\n' "$snap_rc" "$([[ -f $xtask_target_root/nextest/t3/junit.xml ]] && echo kept || echo deleted)"
            rm -f "$t3_junit_dir/nextest-t3"

            # 2) cp fails inside move_nextest_profile_junit (target path blocks file copy even as root) under `|| snap_rc=$?`
            mkdir -p "$t3_junit_dir/nextest-t3/nextest-t3.xml/junit.xml"
            snap_rc=0
            snapshot_phase_junit "nextest-t3" 2>/dev/null || snap_rc=$?
            printf 'case2_rc=%d case2_src=%s\n' "$snap_rc" "$([[ -f $xtask_target_root/nextest/t3/junit.xml ]] && echo kept || echo deleted)"
            rm -rf "$t3_junit_dir/nextest-t3"

            # 3) cp fails inside move_dir_junits under `|| snap_rc=$?`
            printf '<testsuites/>' >"$root/target/junit/vitest.xml"
            mkdir -p "$t3_junit_dir/ts-python/vitest.xml/vitest.xml"
            snap_rc=0
            snapshot_phase_junit "ts-python" 2>/dev/null || snap_rc=$?
            printf 'case3_rc=%d case3_src=%s\n' "$snap_rc" "$([[ -f $root/target/junit/vitest.xml ]] && echo kept || echo deleted)"
            rm -rf "$t3_junit_dir/ts-python"

            # 4) cp fails inside constrained-shuffled inline loop under `|| snap_rc=$?`
            mkdir -p "$t3_junit_dir/constrained-shuffled/nextest-t3.xml/junit.xml"
            snap_rc=0
            snapshot_phase_junit "constrained-shuffled" 2>/dev/null || snap_rc=$?
            printf 'case4_rc=%d case4_src=%s\n' "$snap_rc" "$([[ -f $xtask_target_root/nextest/t3/junit.xml ]] && echo kept || echo deleted)"
            rm -rf "$t3_junit_dir/constrained-shuffled"

            # 5) write_phase_exit_json fails on partial printf write under `|| exit_rec_rc=$?`
            exit_rec_rc=0
            write_phase_exit_json "nextest-t3" "not-a-number" 2>/dev/null || exit_rec_rc=$?
            tmp_left=$(find "$t3_junit_dir/nextest-t3" -name 'phase-exit.json.tmp.*' 2>/dev/null | wc -l | tr -d ' ')
            printf 'case5_rc=%d case5_dest=%s case5_tmps=%s\n' \
              "$exit_rec_rc" \
              "$([[ -e $t3_junit_dir/nextest-t3/phase-exit.json ]] && echo present || echo absent)" \
              "$tmp_left"

            # 6) write_phase_exit_json fails when mkdir -p fails under `|| exit_rec_rc=$?`
            rm -rf "$t3_junit_dir/nextest-t3"
            : >"$t3_junit_dir/nextest-t3"
            exit_rec_rc=0
            write_phase_exit_json "nextest-t3" 0 2>/dev/null || exit_rec_rc=$?
            printf 'case6_rc=%d\n' "$exit_rec_rc"
            "#,
        ])
        .output()
        .expect("run bash probe");
    assert!(
        out.status.success(),
        "bash probe exited unexpectedly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "case1_rc=1 case1_src=kept",
            "case2_rc=1 case2_src=kept",
            "case3_rc=1 case3_src=kept",
            "case4_rc=1 case4_src=kept",
            "case5_rc=1 case5_dest=absent case5_tmps=0",
            "case6_rc=1",
        ],
        "snapshot_phase_junit / write_phase_exit_json must fail closed without deleting XMLs or moving truncated receipts:\n{stdout}"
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

#[cfg(target_os = "linux")]
#[test]
fn cgroup_v2_colon_path_and_trailing_slash_root_match_between_rust_and_shell() {
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let tmp = tempfile::tempdir().expect("tempdir");
    // Place a decoy `memory.max` in the parent of `cg_root` so a trailing-slash
    // bug that walks above `cg_root` would erroneously pick up 1 GiB.
    std::fs::write(tmp.path().join("memory.max"), format!("{}\n", 1u64 << 30))
        .expect("write parent decoy memory.max");
    let cg_root = tmp.path().join("cg2");
    let colon_leaf = cg_root.join("system.slice/app:worker.scope");
    std::fs::create_dir_all(&colon_leaf).expect("create colon cgroup leaf");
    std::fs::write(colon_leaf.join("cpuset.cpus.effective"), "2-5\n").expect("write cpuset");
    std::fs::write(colon_leaf.join("cpu.max"), "200000 100000\n").expect("write cpu.max");
    std::fs::write(colon_leaf.join("memory.high"), format!("{}\n", 8u64 << 30))
        .expect("write memory.high");

    let proc_cg = tmp.path().join("proc-cgroup");
    std::fs::write(&proc_cg, "0::/system.slice/app:worker.scope\n").expect("write proc cgroup");

    let capacity = detect_host_capacity_with_paths(Some(&cg_root), Some(&proc_cg));
    assert_eq!(capacity.total_cpus, 2);
    assert_eq!(capacity.total_memory_gib, 8);

    let cg_root_with_slash = format!("{}/", cg_root.display());
    let script = format!(
        "set -euo pipefail\nsource '{}'\ngate_detect_host_capacity\nprintf '%s %s\\n' \"$gate_total_cpus\" \"$gate_total_mem_gb\"\n",
        repo_root.join("ci/gate-host.sh").display()
    );
    let out = Command::new("bash")
        .args(["-c", &script])
        .env("GATE_CGROUP_ROOT", &cg_root_with_slash)
        .env("GATE_PROC_CGROUP", &proc_cg)
        .output()
        .expect("run gate_detect_host_capacity");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("{} {}", capacity.total_cpus, capacity.total_memory_gib),
        "shell cgroup v2 parsing must match Rust on colon paths and trailing-slash roots"
    );
}

#[test]
fn reserved_runtime_prefix_variables_are_fingerprint_invariant_while_outside_vars_affect_it() {
    let base = "CARGO_INCREMENTAL=0\nGOODFETCH_LAZYFS=/lazyfs";
    let budget_12c = format!(
        "{base}\n{RUNNER_GRANT_PREFIX}PLAYWRIGHT_WORKERS=6\n{RUNNER_GRANT_PREFIX}VITEST_WORKERS=8\n{LAUNCHER_INTERNAL_PREFIX}ELASTIC_TIER=shared\nGOODFETCH_XTASK_BIN=/tmp/xtask\nGOODFETCH_GATE_HOST_SHELL_ONLY=1"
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

    // Simulate an older commit's `ci/gate-variables.sh` (capturing all
    // `^GOODFETCH_[A-Z0-9_]+=` without the reserved prefix exclusion) invoked
    // via `gate_exec_without_runtime_vars` as `ci/pre-merge.sh` does for
    // `just _gate-plan`: neither `LAUNCHER_*` nor `GRANT_*` may leak.
    let old_vars_cmd = "env | grep -E '^GOODFETCH_[A-Z0-9_]+=' | LC_ALL=C sort || true";
    let shell_probe = format!(
        "set -euo pipefail\nsource '{}'\ngate_exec_without_runtime_vars bash -c '{}'\n",
        repo_root.join("ci/gate-host.sh").display(),
        old_vars_cmd
    );
    let stripped = Command::new("bash")
        .args(["-c", &shell_probe])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GOODFETCH_GATE_RUNTIME_LAUNCHER_SESSION", "abc123")
        .env("GOODFETCH_GATE_RUNTIME_LAUNCHER_ELASTIC_MODE", "idle")
        .env("GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS", "10")
        .env("GOODFETCH_KEEP_ME", "yes")
        .output()
        .expect("run runtime strip probe");
    assert!(stripped.status.success());
    assert_eq!(
        String::from_utf8_lossy(&stripped.stdout),
        "GOODFETCH_KEEP_ME=yes\n",
        "both LAUNCHER_* and GRANT_* must be stripped before _gate-plan for old-head parity"
    );

    // Rust helper `strip_launcher_internal_vars_from` actually strips
    // `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` while preserving `GRANT_*` at runtime.
    let mut rust_cmd = Command::new("bash");
    rust_cmd
        .args([
            "-c",
            "printf '%s|%s' \"${GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE:-}\" \"${GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS:-}\"",
        ])
        .env("GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE", "leaked")
        .env("GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS", "8");
    super::host::strip_launcher_internal_vars_from(
        &mut rust_cmd,
        [
            std::ffi::OsString::from("GOODFETCH_GATE_RUNTIME_LAUNCHER_PROBE"),
            std::ffi::OsString::from("GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS"),
        ],
    );
    let rust_out = rust_cmd.output().expect("execute rust_cmd");
    assert!(rust_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&rust_out.stdout),
        "|8",
        "strip_launcher_internal_vars_from must strip LAUNCHER_* and preserve GRANT_*"
    );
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
        .env("NEXTEST_TEST_THREADS", "12")
        .env("NEXTEST_NO_PAGER", "1");
    let allowed = allowed_cmd.output().expect("run narrowing guard");
    assert!(allowed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&allowed.stdout).trim(),
        "",
        "reserved grant and display-only nextest variables must be permitted by narrowing guard"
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
        "NEXTEST_FILTER",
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
            status: Status::Pass,
            origin: EARLIER.to_owned(),
            tree: HEAD_TREE.to_owned(),
            at: NOW - 60,
            by: Layer::Merge,
            earned_on: None,
            content_key: None,
            scoped_from: None,
        },
    );
    let shared_record = GateRun {
        head: EARLIER.to_owned(),
        base: BASE.to_owned(),
        host: fp_shared,
        units,
        earned: BTreeMap::new(),
        closed: true,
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
        change_selects_docs: false,
    };
    let prev = local_chain(Some(&verified_record));
    let planned = plan(
        &head_idle,
        &earlier(&prev, &[]),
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

#[test]
fn record_key_orders_keyed_before_legacy_and_rejects_unvalidated_tags() {
    let keyed = runs::RecordKey::for_host("abc123", "host-alpha");
    let legacy = runs::RecordKey::legacy("abc123");
    assert!(
        keyed < legacy,
        "keyed slot must sort ahead of legacy slot for the same head"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("abc123.active"), "../../evil\n").unwrap();
    assert_eq!(
        runs::active_key(dir.path(), "abc123"),
        runs::RecordKey::legacy("abc123"),
        "invalid traversal content in .active must be ignored"
    );
    assert!(runs::resolve_key(dir.path(), "abc123", Some("../evil")).is_err());

    let key = runs::Key::load_or_create(&dir.path().join("gate.key")).unwrap();
    let mismatched_id = runs::RecordKey::for_host("abc123", "host-other");
    let context = mismatched_id.signing_context();
    let signed = format!(
        "{}\n{}\n",
        runs::signed_line(&context, "base\t0000", &key),
        runs::signed_line(&context, "host\thost-alpha", &key),
    );
    let err = runs::parse_keyed(&mismatched_id, &signed, &key).unwrap_err();
    assert!(
        format!("{err:#}").contains("does not match slot tag"),
        "expected host tag mismatch error, got: {err:#}"
    );
}

fn init_two_commit_demo_repo(root: &Path) -> ((String, String), (String, String)) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    run_git(&["init", "--quiet"]);
    run_git(&["add", "--all"]);
    run_git(&["commit", "--quiet", "--no-verify", "-m", "base"]);
    let h1 = run_git(&["rev-parse", "HEAD"]);
    let h1_tree = run_git(&["rev-parse", "HEAD^{tree}"]);

    std::fs::write(root.join("README.md"), "docs change\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "--quiet", "--no-verify", "-m", "child"]);
    let h2 = run_git(&["rev-parse", "HEAD"]);
    let h2_tree = run_git(&["rev-parse", "HEAD^{tree}"]);
    ((h1, h1_tree), (h2, h2_tree))
}

#[test]
fn earlier_nearest_and_verdict_prefer_keyed_slot_over_coexisting_legacy_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);

    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    let host = "host-alpha";
    let keyed_h1 = runs::RecordKey::for_host(&h1, host);
    let legacy_h1 = runs::RecordKey::legacy(&h1);
    let keyed_h2 = runs::RecordKey::for_host(&h2, host);

    let mk_outcome = |status, origin: &str, tree: &str| Outcome {
        status,
        origin: origin.to_owned(),
        tree: tree.to_owned(),
        at: NOW,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
        scoped_from: None,
    };
    let pass_on_h1 = mk_outcome(Status::Pass, &h1, &h1_tree);
    let fail_on_h1 = mk_outcome(Status::Fail, &h1, &h1_tree);
    let pass_on_h2 = mk_outcome(Status::Pass, &h2, &h2_tree);

    // Write coexisting legacy `<H1>.tsv` (red `lint`) and keyed `<H1>--<tag>.tsv` (green `lint`).
    let write_record = |rk: &runs::RecordKey, head: &str, units| {
        let run = GateRun {
            head: head.to_owned(),
            base: h1.clone(),
            host: host.to_owned(),
            units,
            earned: BTreeMap::new(),
            closed: true,
        };
        std::fs::write(
            runs::file_for(&records, rk),
            runs::render_keyed(rk, &run, &key),
        )
        .unwrap();
    };
    write_record(
        &legacy_h1,
        &h1,
        BTreeMap::from([(unit(Step::Lint, None), fail_on_h1)]),
    );
    write_record(
        &keyed_h1,
        &h1,
        BTreeMap::from([(unit(Step::Lint, None), pass_on_h1.clone())]),
    );

    // 1) `earlier::previous` must select keyed `<H1>--<tag>.tsv` with green
    //    `lint` ahead of legacy `<H1>.tsv` with red `lint`.
    let demo_members = BTreeSet::from(["demo".to_owned()]);
    let empty_shuffled = BTreeSet::new();
    let empty_release = BTreeMap::new();
    let lint_holds = || Ok(());
    let gated = Head {
        base: &h1,
        members: &demo_members,
        shuffled: &empty_shuffled,
        tree: &h2_tree,
        host,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::Quick,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &empty_release,
        change_selects_docs: false,
    };
    let prev = super::earlier::previous(&root, &records, &h2, &gated, &key, false, None).unwrap();
    assert_eq!(prev.nearest_key.as_ref(), Some(&keyed_h1));
    assert!(
        prev.nearest_record().unwrap().units[&unit(Step::Lint, None)]
            .status
            .is_pass(),
        "earlier::previous must return the green keyed slot ahead of the red legacy slot"
    );

    // 2) `verdict::verify` on `H2` (whose `lint` reuses `H1`) must resolve `H1`'s keyed
    //    slot and pass instead of failing against the coexisting red legacy `<H1>.tsv`.
    let mut h2_units = BTreeMap::new();
    for step in Step::ALL {
        if !steps::runs_in_version(step, Form::Quick, steps::PRE_RELEASE_ZERO) {
            continue;
        }
        if step.per_member() {
            h2_units.insert(unit(step, Some("demo")), pass_on_h2.clone());
        } else if step == Step::Lint {
            h2_units.insert(unit(step, None), pass_on_h1.clone());
        } else {
            h2_units.insert(unit(step, None), pass_on_h2.clone());
        }
    }
    write_record(&keyed_h2, &h2, h2_units);

    let mut env = crate::environment::Environment::of(&[]);
    env.root = root;
    let host_tag = runs::host_tag(host);
    let (h2_ref, tag_ref) = (h2.as_str(), Some(host_tag.as_str()));
    let docs_build = env.root.join("target/docs-site/build");
    let code = super::verdict::verify(
        &env,
        &records,
        &key,
        h2_ref,
        Form::Quick,
        NOW,
        &docs_build,
        tag_ref,
        false,
    )
    .unwrap();
    assert_eq!(
        code,
        std::process::ExitCode::SUCCESS,
        "verdict must pass by reading keyed <H1>--<tag>.tsv rather than red legacy <H1>.tsv"
    );
}

#[test]
fn multiline_env_continuation_with_equals_is_not_parsed_as_env_key() {
    let dir = tempfile::tempdir().unwrap();
    let cargo = std::ffi::OsStr::new("cargo");
    let raw = "CI=1\nMULTILINE_CERT=line1\nAbCdEf0123456789==\n9bad_key=val\n";
    let details = host_fingerprint_details(dir.path(), cargo, raw);
    let names: Vec<&str> = details.inputs.iter().map(|i| i.name.as_str()).collect();
    assert!(names.contains(&"env:CI"), "{names:?}");
    assert!(names.contains(&"env:MULTILINE_CERT"), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|n| n.contains("AbCdEf") || n.contains("9bad_key")),
        "continuation lines must not become env keys: {names:?}"
    );
}

#[cfg(windows)]
fn test_bash_executable() -> std::path::PathBuf {
    let git_rel = ["bin/bash.exe", "usr/bin/bash.exe"];
    if let Ok(out) = std::process::Command::new("git")
        .arg("--exec-path")
        .output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        for ancestor in Path::new(&raw).ancestors() {
            for rel in git_rel {
                let candidate = ancestor.join(rel);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        for rel in ["Git/bin/bash.exe", "Git/usr/bin/bash.exe"] {
            let candidate = std::path::PathBuf::from(&pf).join(rel);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    for fixed in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
    ] {
        let candidate = std::path::PathBuf::from(fixed);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let dir_lower = dir.to_string_lossy().to_ascii_lowercase();
            if dir_lower.contains(r"\windows\system32") || dir_lower.contains(r"\windowsapps") {
                continue;
            }
            let candidate = dir.join("bash.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from("bash")
}

#[cfg(not(windows))]
fn test_bash_executable() -> std::path::PathBuf {
    std::path::PathBuf::from("bash")
}

#[test]
fn evidence_manifest_script_refuses_to_overwrite_existing_manifest() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let script = repo_root.join("ci/evidence-manifest.sh");
    let dir = tempfile::tempdir().unwrap();
    let dir_arg = crate::tree::slashed(dir.path());
    let bash = test_bash_executable();
    let first = std::process::Command::new(&bash)
        .arg(&script)
        .args([
            "--dir",
            &dir_arg,
            "--invocation-id",
            "001-t2",
            "--step",
            "t2-suite",
            "--exit-status",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "first manifest write failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let original = std::fs::read_to_string(dir.path().join("manifest.json")).unwrap();

    let second = std::process::Command::new(&bash)
        .arg(&script)
        .args([
            "--dir",
            &dir_arg,
            "--invocation-id",
            "002-overwrite",
            "--step",
            "t2-suite",
            "--exit-status",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        !second.status.success(),
        "second write to existing manifest.json must fail closed"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("manifest.json")).unwrap(),
        original
    );
}

#[test]
fn signed_ledger_round_trips_pass_fail_waived_and_rejects_unknown_status() {
    let dir = tempfile::tempdir().unwrap();
    let key = runs::Key::load_or_create(&dir.path().join("gate.key")).unwrap();
    let id = runs::RecordKey::for_host("head-abc", HOST);
    let record = GateRun {
        head: "head-abc".to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([
            (
                unit(Step::Lint, None),
                Outcome {
                    status: Status::Pass,
                    ..green("head-abc")
                },
            ),
            (
                unit(Step::T2Suite, Some("goodfetch-engine")),
                Outcome {
                    status: Status::Waived,
                    ..green("head-abc")
                },
            ),
            (
                unit(Step::Stress, Some("goodfetch-engine")),
                Outcome {
                    status: Status::Fail,
                    ..green("head-abc")
                },
            ),
            (
                unit(Step::Perf, None),
                Outcome {
                    status: Status::NotRun,
                    ..green("head-abc")
                },
            ),
        ]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let rendered = runs::render_keyed(&id, &record, &key);
    assert!(
        rendered.contains("t2-suite:goodfetch-engine\twaived\t"),
        "rendered ledger must emit literal `waived` token:\n{rendered}"
    );
    assert!(
        rendered.contains("perf\tnot-run\t"),
        "rendered ledger must emit literal `not-run` token:\n{rendered}"
    );
    assert!(
        rendered.contains("closed\tcomplete\t"),
        "rendered ledger must emit signed `closed\\tcomplete` marker:\n{rendered}"
    );
    let parsed = runs::parse_keyed(&id, &rendered, &key).unwrap();
    assert_eq!(parsed, record);

    // Unclosed record omits `closed\tcomplete` and parses with `closed == false`.
    let unclosed = GateRun {
        closed: false,
        ..record.clone()
    };
    let unclosed_rendered = runs::render_keyed(&id, &unclosed, &key);
    assert!(!unclosed_rendered.contains("closed\t"));
    assert_eq!(
        runs::parse_keyed(&id, &unclosed_rendered, &key).unwrap(),
        unclosed
    );

    // Unknown status token must fail closed even when validly signed.
    let bogus_line = runs::signed_line(
        &id.signing_context(),
        &format!("lint\tmaybe\thead-abc\thead-abc-tree\t{NOW}\tmerge"),
        &key,
    );
    let corrupted = format!("{rendered}{bogus_line}");
    let err = runs::parse_keyed(&id, &corrupted, &key).unwrap_err();
    assert!(
        format!("{err:#}").contains("pass, fail, waived, or not-run, not maybe"),
        "unexpected error: {err:#}"
    );

    // Malformed closed marker must fail closed even when validly signed.
    let bad_closed = runs::signed_line(&id.signing_context(), "closed\tpartial", &key);
    assert!(runs::parse_keyed(&id, &format!("{unclosed_rendered}{bad_closed}"), &key).is_err());

    // Unsigned closed marker must fail closed.
    let unsigned_closed = format!("{unclosed_rendered}closed\tcomplete\n");
    assert!(runs::parse_keyed(&id, &unsigned_closed, &key).is_err());
}

fn build_demo_t2_units(
    h2: &str,
    h2_tree: &str,
    overrides: &[(String, Outcome)],
) -> BTreeMap<String, Outcome> {
    let mut units = BTreeMap::new();
    for step in Step::ALL {
        if !steps::runs_in_version(step, Form::T2, steps::PRE_RELEASE_ZERO) {
            continue;
        }
        let key_name = if step.per_member() {
            unit(step, Some("demo"))
        } else {
            unit(step, None)
        };
        units.insert(
            key_name,
            Outcome {
                status: Status::Pass,
                origin: h2.to_owned(),
                tree: h2_tree.to_owned(),
                at: NOW,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        );
    }
    for (k, v) in overrides {
        units.insert(k.clone(), v.clone());
    }
    units
}

#[test]
fn verify_strict_rejects_waived_while_observe_t2_accepts_only_waivable_head_units() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);
    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    let host = "host-observe";
    let rk_h1 = runs::RecordKey::for_host(&h1, host);
    let rk_h2 = runs::RecordKey::for_host(&h2, host);
    let host_tag = rk_h2.host_tag.clone().unwrap();
    let mut env = crate::environment::Environment::of(&[]);
    env.root = root;

    let mk = |status: Status, origin: &str, tree: &str| Outcome {
        status,
        origin: origin.to_owned(),
        tree: tree.to_owned(),
        at: NOW,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
        scoped_from: None,
    };
    let write_rec = |rk: &runs::RecordKey, head: &str, units| {
        let run = GateRun {
            head: head.to_owned(),
            base: h1.clone(),
            host: host.to_owned(),
            units,
            earned: BTreeMap::new(),
            closed: true,
        };
        std::fs::write(
            runs::file_for(&records, rk),
            runs::render_keyed(rk, &run, &key),
        )
        .unwrap();
    };
    let docs_build = env.root.join("target/docs-site/build");
    let check = |allow: bool| {
        super::verdict::verify(
            &env,
            &records,
            &key,
            &h2,
            Form::T2,
            NOW,
            &docs_build,
            Some(&host_tag),
            allow,
        )
        .unwrap()
    };

    // 1) Waived `t2-suite:demo` and `smoke-journeys` on `h2`:
    //    strict rejects; observation accepts.
    write_rec(
        &rk_h2,
        &h2,
        build_demo_t2_units(
            &h2,
            &h2_tree,
            &[
                (
                    unit(Step::T2Suite, Some("demo")),
                    mk(Status::Waived, &h2, &h2_tree),
                ),
                (
                    unit(Step::SmokeJourneys, None),
                    mk(Status::Waived, &h2, &h2_tree),
                ),
            ],
        ),
    );
    assert_eq!(check(false), std::process::ExitCode::FAILURE);
    assert_eq!(check(true), std::process::ExitCode::SUCCESS);

    // 2) Waived non-waivable step MUST be rejected even in observation mode.
    for non_waivable in [
        unit(Step::Stress, Some("demo")),
        unit(Step::Tlc, None),
        unit(Step::Lint, None),
        unit(Step::CrossCompile, None),
    ] {
        write_rec(
            &rk_h2,
            &h2,
            build_demo_t2_units(
                &h2,
                &h2_tree,
                &[(non_waivable.clone(), mk(Status::Waived, &h2, &h2_tree))],
            ),
        );
        assert_eq!(
            check(true),
            std::process::ExitCode::FAILURE,
            "non-waivable {non_waivable} must be rejected"
        );
    }

    // 3) Reused ancestor `waived` unit MUST be rejected even in observation mode.
    write_rec(
        &rk_h1,
        &h1,
        BTreeMap::from([(
            unit(Step::T2Suite, Some("demo")),
            mk(Status::Waived, &h1, &h1_tree),
        )]),
    );
    write_rec(
        &rk_h2,
        &h2,
        build_demo_t2_units(
            &h2,
            &h2_tree,
            &[(
                unit(Step::T2Suite, Some("demo")),
                mk(Status::Waived, &h1, &h1_tree),
            )],
        ),
    );
    assert_eq!(check(true), std::process::ExitCode::FAILURE);
}

#[test]
fn duplicates_and_perf_base_treat_waived_as_non_green() {
    // 1) Rerunning a unit on the same tree after `waived` is NOT a duplicate.
    let first = GateRun {
        head: "head-1".to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([(
            unit(Step::T2Suite, Some("goodfetch-engine")),
            Outcome {
                status: Status::Waived,
                origin: "head-1".to_owned(),
                tree: HEAD_TREE.to_owned(),
                at: NOW - 120,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let rerun = GateRun {
        head: "head-2".to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([(
            unit(Step::T2Suite, Some("goodfetch-engine")),
            Outcome {
                status: Status::Pass,
                origin: "head-2".to_owned(),
                tree: HEAD_TREE.to_owned(),
                at: NOW - 60,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let findings = super::duplicates::duplicates(&[first, rerun]);
    assert!(
        findings.is_empty(),
        "rerun after waived must not be flagged as a duplicate (got {} finding(s))",
        findings.len()
    );

    // 2) `perf_base` walkback skips an ancestor whose `perf` unit is `waived`.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);
    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    let rk_h1 = runs::RecordKey::for_host(&h1, HOST);
    let rk_h2 = runs::RecordKey::for_host(&h2, HOST);
    let write_perf = |rk: &runs::RecordKey, head: &str, tree: &str, status| {
        let run = GateRun {
            head: head.to_owned(),
            base: h1.clone(),
            host: HOST.to_owned(),
            units: BTreeMap::from([(
                unit(Step::Perf, None),
                Outcome {
                    status,
                    origin: head.to_owned(),
                    tree: tree.to_owned(),
                    at: NOW,
                    by: Layer::Merge,
                    earned_on: None,
                    content_key: None,
                    scoped_from: None,
                },
            )]),
            earned: BTreeMap::new(),
            closed: true,
        };
        std::fs::write(
            runs::file_for(&records, rk),
            runs::render_keyed(rk, &run, &key),
        )
        .unwrap();
    };
    write_perf(&rk_h1, &h1, &h1_tree, Status::Pass);
    write_perf(&rk_h2, &h2, &h2_tree, Status::Waived);

    let pb = super::earlier::perf_base(&root, &records, "other-head", &h2, &key).unwrap();
    assert_eq!(
        pb.last_green_perf(),
        Some(h1.as_str()),
        "perf_base must skip waived perf on h2 and walk back to passing h1"
    );
}

/// Under owner decision `P12` (`N7`, spec `#4342` / `#4345`), `Form::T2`
/// scopes tree-seeded non-Rust ordering to affected members so untouched
/// TypeScript, Python, and `:unowned` suites carry valid signed ancestor green
/// passes across a tree change, while `Form::All`, `Form::Batch`,
/// `Form::Changed`, and `Layer::Release` still force full-workspace shuffled
/// reruns across all non-Rust members.
#[test]
fn t2_scopes_non_rust_tree_ordering_to_affected_members_while_t3_batch_release_keep_full_shuffle() {
    let mut all_members = members();
    all_members.insert(UNOWNED.to_owned());
    let shuffled = BTreeSet::from([
        "sdks/python/collie-client".to_owned(),
        "test-support/typescript".to_owned(),
        UNOWNED.to_owned(),
    ]);
    let mut record = full_green_run();
    for step in [Step::T2Suite, Step::PreMerge, Step::Stress] {
        for member in &all_members {
            record
                .units
                .insert(unit(step, Some(member)), green(EARLIER));
        }
    }

    let plan_for = |form: Form, layer: Layer, touched: Touched| {
        let lint_holds = || Ok(());
        let head = Head {
            base: BASE,
            members: &all_members,
            shuffled: &shuffled,
            tree: HEAD_TREE,
            host: HOST,
            now: NOW,
            lint: LintReads::new(&lint_holds),
            form,
            layer,
            pin: PIN,
            release_differs: &BTreeMap::new(),
            change_selects_docs: false,
        };
        let prev = local_chain(Some(&record));
        plan(&head, &earlier(&prev, &[]), &touched_since_earlier(touched))
    };

    // 1. Leaf Rust crate PR in `Form::T2`: only the touched Rust crate reruns;
    //    all untouched non-Rust members (Vitest, Playwright, pytest, `:unowned`)
    //    carry their signed ancestor green passes.
    let leaf_rust = Touched {
        members: BTreeSet::from(["goodfetch-engine".to_owned()]),
        crates: true,
        ..Touched::default()
    };
    let t2_leaf = plan_for(Form::T2, Layer::Merge, leaf_rust.clone());
    for step in [Step::T2Suite, Step::Stress] {
        assert!(
            matches!(
                action(&t2_leaf, step),
                Action::Part { members, .. }
                    if members == &BTreeSet::from(["goodfetch-engine".to_owned()])
            ),
            "Form::T2 leaf Rust change must rerun only goodfetch-engine for {step:?}, got {:?}",
            action(&t2_leaf, step)
        );
    }

    // 2. Non-Rust subset PR in `Form::T2`: only the affected non-Rust member
    //    (plus `:unowned` because a shuffled member changed) reruns; untouched
    //    non-Rust members (such as Python) carry their ancestor green passes.
    let subset_ts = Touched {
        members: BTreeSet::from(["test-support/typescript".to_owned()]),
        ..Touched::default()
    };
    let t2_subset = plan_for(Form::T2, Layer::Merge, subset_ts);
    assert!(
        matches!(
            action(&t2_subset, Step::T2Suite),
            Action::Part { members, .. }
                if members == &BTreeSet::from([
                    "test-support/typescript".to_owned(),
                    UNOWNED.to_owned(),
                ])
        ),
        "Form::T2 TS subset must carry untouched Python member, got {:?}",
        action(&t2_subset, Step::T2Suite)
    );

    // 3. `Form::All` (`T3`), `Form::Batch`, `Form::Changed`, and `Layer::Release`
    //    retain full-workspace cross-tree shuffled invalidation across every
    //    non-Rust member even on a leaf Rust change.
    let expected_all_with_leaf: BTreeSet<String> = shuffled
        .iter()
        .cloned()
        .chain(["goodfetch-engine".to_owned()])
        .collect();
    for (form, step) in [
        (Form::All, Step::PreMerge),
        (Form::Batch, Step::PreMerge),
        (Form::Changed, Step::PreMerge),
    ] {
        let p = plan_for(form, Layer::Merge, leaf_rust.clone());
        assert!(
            matches!(
                action(&p, step),
                Action::Part { members, .. } if members == &expected_all_with_leaf
            ),
            "{form:?} must still invalidate all shuffled members on tree change for {step:?}, got {:?}",
            action(&p, step)
        );
    }
    let release_plan = plan_for(Form::All, Layer::Release, leaf_rust);
    assert!(
        matches!(action(&release_plan, Step::PreMerge), Action::Run { .. }),
        "Layer::Release must still invalidate every member on tree change, got {:?}",
        action(&release_plan, Step::PreMerge)
    );
}

/// `R3` (`#4346`, owner decision `P19`): per-unit ancestor lookup walks past a
/// nearer closed same-host record carrying explicit `not-run` for unit `U` to
/// reuse an older ancestor's valid `pass` (still checked by `still_holds` since
/// that older origin), and stops immediately (fail closed) on any nearer
/// `fail`, `waived`, unreadable, unclosed, or missing-row record.
#[test]
fn per_unit_ancestor_lookup_walks_past_closed_not_run_and_stops_on_all_five_barriers() {
    let older = "older-head-00000000000000000000000000000";
    let nearer = "nearer-head-1111111111111111111111111111";
    let all_members = members();
    let empty_shuffled = BTreeSet::new();
    let empty_release = BTreeMap::new();
    let lint_holds = || Ok(());
    let head = Head {
        base: BASE,
        members: &all_members,
        shuffled: &empty_shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::All,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &empty_release,
        change_selects_docs: false,
    };

    let mut older_run = full_green_run();
    older_run.head = older.to_owned();
    for outcome in older_run.units.values_mut() {
        outcome.origin = older.to_owned();
    }

    let mk_nearer = |units: BTreeMap<String, Outcome>, closed: bool| GateRun {
        head: nearer.to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units,
        earned: BTreeMap::new(),
        closed,
    };
    let not_run = Outcome {
        status: Status::NotRun,
        origin: nearer.to_owned(),
        tree: "nearer-tree".to_owned(),
        at: NOW - 30,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
        scoped_from: None,
    };
    let touched = BTreeMap::from([
        (older.to_owned(), Touched::default()),
        (nearer.to_owned(), Touched::default()),
    ]);

    // 1. Positive walk: closed nearer record carries `not-run` for `perf`,
    //    `tlc`, and `miri`, and `pass` for `visual` (on `nearer`).
    //    `perf`/`tlc`/`miri` walk past `nearer` and reuse `older`; `visual`
    //    reuses `nearer`; a step reached since `older` still reruns.
    let mut nearer_units = BTreeMap::new();
    for step in [Step::Perf, Step::Tlc, Step::Miri] {
        nearer_units.insert(unit(step, None), not_run.clone());
    }
    nearer_units.insert(unit(Step::Visual, None), green(nearer));
    let chain = [
        LocalAncestor::Record(mk_nearer(nearer_units, true)),
        LocalAncestor::Record(older_run.clone()),
    ];
    let mut touched_miri = touched.clone();
    touched_miri.get_mut(older).unwrap().jobs.insert(Job::Miri);
    let p = plan(&head, &earlier(&chain, &[]), &touched_miri);
    assert_eq!(
        action(&p, Step::Perf),
        &Action::Reuse {
            origins: BTreeSet::from([older.to_owned()])
        }
    );
    assert_eq!(
        action(&p, Step::Tlc),
        &Action::Reuse {
            origins: BTreeSet::from([older.to_owned()])
        }
    );
    assert_eq!(
        action(&p, Step::Visual),
        &Action::Reuse {
            origins: BTreeSet::from([nearer.to_owned()])
        }
    );
    assert!(
        matches!(action(&p, Step::Miri), Action::Run { .. }),
        "miri reached since older origin must rerun: {:?}",
        action(&p, Step::Miri)
    );

    // 2. Barrier A: `fail` for `perf` stops immediately (never walks to `older`).
    let fail_nearer = mk_nearer(
        BTreeMap::from([(
            unit(Step::Perf, None),
            Outcome {
                status: Status::Fail,
                ..green(nearer)
            },
        )]),
        true,
    );
    let p_fail = plan(
        &head,
        &earlier(
            &[
                LocalAncestor::Record(fail_nearer),
                LocalAncestor::Record(older_run.clone()),
            ],
            &[],
        ),
        &touched,
    );
    assert!(matches!(action(&p_fail, Step::Perf), Action::Run { .. }));

    // 3. Barrier B: `waived` for `perf` stops immediately (never walks to `older`).
    let waived_nearer = mk_nearer(
        BTreeMap::from([(
            unit(Step::Perf, None),
            Outcome {
                status: Status::Waived,
                ..green(nearer)
            },
        )]),
        true,
    );
    let p_waived = plan(
        &head,
        &earlier(
            &[
                LocalAncestor::Record(waived_nearer),
                LocalAncestor::Record(older_run.clone()),
            ],
            &[],
        ),
        &touched,
    );
    assert!(matches!(action(&p_waived, Step::Perf), Action::Run { .. }));

    // 4. Barrier C: unreadable nearer record stops immediately for every unit.
    let p_unreadable = plan(
        &head,
        &earlier(
            &[
                LocalAncestor::Unreadable {
                    head: nearer.to_owned(),
                    why: "invalid signature".to_owned(),
                },
                LocalAncestor::Record(older_run.clone()),
            ],
            &[],
        ),
        &touched,
    );
    assert!(matches!(
        action(&p_unreadable, Step::Perf),
        Action::Run { why } if why.contains("unreadable")
    ));

    // 5. Barrier D: unclosed nearer record (even with `not-run` or `pass`) stops
    //    immediately for every unit.
    let unclosed_nearer = mk_nearer(
        BTreeMap::from([
            (unit(Step::Perf, None), not_run.clone()),
            (unit(Step::Visual, None), green(nearer)),
        ]),
        false,
    );
    let p_unclosed = plan(
        &head,
        &earlier(
            &[
                LocalAncestor::Record(unclosed_nearer),
                LocalAncestor::Record(older_run.clone()),
            ],
            &[],
        ),
        &touched,
    );
    assert!(matches!(
        action(&p_unclosed, Step::Perf),
        Action::Run { why } if why.contains("unclosed")
    ));
    assert!(matches!(
        action(&p_unclosed, Step::Visual),
        Action::Run { why } if why.contains("unclosed")
    ));

    // 6. Barrier E: closed nearer record omitting `perf` (absent row, no `not-run`)
    //    stops immediately for `perf` while still walking past `tlc = not-run`.
    let absent_nearer = mk_nearer(BTreeMap::from([(unit(Step::Tlc, None), not_run)]), true);
    let p_absent = plan(
        &head,
        &earlier(
            &[
                LocalAncestor::Record(absent_nearer),
                LocalAncestor::Record(older_run),
            ],
            &[],
        ),
        &touched,
    );
    assert!(matches!(
        action(&p_absent, Step::Perf),
        Action::Run { why } if why.contains("no result")
    ));
    assert_eq!(
        action(&p_absent, Step::Tlc),
        &Action::Reuse {
            origins: BTreeSet::from([older.to_owned()])
        }
    );
}

/// `R3` (`#4346`, `P19`): `duplicates`, `perf_base`, and `gate_key::perf_passed_signed`
/// treat `not-run` as never green and never an executed/duplicate run, and handle
/// `closed\tcomplete` cleanly.
#[test]
fn duplicates_and_perf_base_handle_not_run_and_closed_markers() {
    let first = GateRun {
        head: "head-1".to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([(
            unit(Step::Perf, None),
            Outcome {
                status: Status::Pass,
                origin: "head-1".to_owned(),
                tree: HEAD_TREE.to_owned(),
                at: NOW - 120,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let omitted = GateRun {
        head: "head-2".to_owned(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([(
            unit(Step::Perf, None),
            Outcome {
                status: Status::NotRun,
                origin: "head-2".to_owned(),
                tree: HEAD_TREE.to_owned(),
                at: NOW - 60,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    };
    assert!(
        super::duplicates::duplicates(&[first, omitted]).is_empty(),
        "a `not-run` row on the same tree must never be reported as a duplicate run"
    );

    // `perf_base` and `gate_key::perf_passed_signed` skip `not-run` on `h2`
    // and walk back to passing closed `h1`.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);
    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    let rk_h1 = runs::RecordKey::for_host(&h1, HOST);
    let rk_h2 = runs::RecordKey::for_host(&h2, HOST);
    let write_perf = |rk: &runs::RecordKey, head: &str, tree: &str, status| {
        let run = GateRun {
            head: head.to_owned(),
            base: h1.clone(),
            host: HOST.to_owned(),
            units: BTreeMap::from([(
                unit(Step::Perf, None),
                Outcome {
                    status,
                    origin: head.to_owned(),
                    tree: tree.to_owned(),
                    at: NOW,
                    by: Layer::Merge,
                    earned_on: None,
                    content_key: None,
                    scoped_from: None,
                },
            )]),
            earned: BTreeMap::new(),
            closed: true,
        };
        std::fs::write(
            runs::file_for(&records, rk),
            runs::render_keyed(rk, &run, &key),
        )
        .unwrap();
    };
    write_perf(&rk_h1, &h1, &h1_tree, Status::Pass);
    write_perf(&rk_h2, &h2, &h2_tree, Status::NotRun);

    let pb = super::earlier::perf_base(&root, &records, "other-head", &h2, &key).unwrap();
    assert_eq!(pb.last_green_perf(), Some(h1.as_str()));
    assert!(crate::gate_key::perf_passed_signed(&records, &h1, &key));
    assert!(!crate::gate_key::perf_passed_signed(&records, &h2, &key));
}

#[test]
fn scoped_ancestor_activates_only_in_quick_and_t2_and_fails_closed() {
    let ancestor = "a".repeat(40);
    let mid = "b".repeat(40);
    let head_sha = "c".repeat(40);
    let members = BTreeSet::from(["goodfetch-crawl".to_owned()]);
    let shuffled = BTreeSet::new();
    let release_differs = BTreeMap::new();
    let lint_ok = || Ok::<(), String>(());

    let mk_head = |form: Form, layer: Layer| Head {
        base: BASE,
        members: &members,
        shuffled: &shuffled,
        tree: "tree-c",
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_ok),
        form,
        layer,
        pin: Pin {
            image: "img",
            repository: "goodfetch/goodfetch",
        },
        release_differs: &release_differs,
        change_selects_docs: false,
    };

    let green_ancestor = GateRun {
        head: ancestor.clone(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([
            (unit(Step::CrossCompile, None), green(&ancestor)),
            (unit(Step::Lint, None), green(&ancestor)),
        ]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let mid_not_run = GateRun {
        head: mid.clone(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([
            (
                unit(Step::CrossCompile, None),
                Outcome {
                    status: Status::NotRun,
                    ..green(&mid)
                },
            ),
            (
                unit(Step::Lint, None),
                Outcome {
                    status: Status::NotRun,
                    ..green(&mid)
                },
            ),
        ]),
        earned: BTreeMap::new(),
        closed: true,
    };
    let clean_touched = BTreeMap::from([(ancestor.clone(), Touched::default())]);

    // 1. Activates in Quick and T2 (and walks past nearer closed `not-run`).
    let chain = [
        LocalAncestor::Record(mid_not_run),
        LocalAncestor::Record(green_ancestor.clone()),
    ];
    let earlier = Earlier {
        previous: &chain,
        no_previous: "",
        hosted: &[],
        host_diffs: None,
    };
    for form in [Form::Quick, Form::T2] {
        let h = mk_head(form, Layer::Merge);
        for step in [Step::CrossCompile, Step::Lint] {
            assert_eq!(
                scoped_ancestor(step, &head_sha, &h, &earlier, &clean_touched),
                Some((ancestor.clone(), green(&ancestor).at)),
                "expected scoped ancestor for {step:?} in {form:?}"
            );
        }
    }

    // 2. Never activates in T3 (`All`), `Changed`, `Batch`, `Docs`, `Preflight`,
    //    `Layer::Release`, `Layer::Hosted`, or on unsupported steps.
    for (form, layer) in [
        (Form::All, Layer::Merge),
        (Form::Changed, Layer::Merge),
        (Form::Batch, Layer::Merge),
        (Form::Docs, Layer::Merge),
        (Form::Preflight, Layer::Preflight),
        (Form::T2, Layer::Release),
        (Form::T2, Layer::Hosted),
    ] {
        let h = mk_head(form, layer);
        assert_eq!(
            scoped_ancestor(Step::CrossCompile, &head_sha, &h, &earlier, &clean_touched),
            None,
            "scoped_ancestor must be None in ({form:?}, {layer:?})"
        );
        assert_eq!(
            scoped_ancestor(Step::Lint, &head_sha, &h, &earlier, &clean_touched),
            None
        );
    }
    assert_eq!(
        scoped_ancestor(
            Step::Quick,
            &head_sha,
            &mk_head(Form::Quick, Layer::Merge),
            &earlier,
            &clean_touched
        ),
        None
    );

    // 3. Fails closed on empty `previous` (GOODFETCH_GATE_FULL), unreadable,
    //    unclosed, host mismatch, expired, fail, waived, self-origin, gate_input,
    //    and step-touched.
    let h_t2 = mk_head(Form::T2, Layer::Merge);
    let empty_earlier = Earlier {
        previous: &[],
        no_previous: "full",
        hosted: &[],
        host_diffs: None,
    };
    assert_eq!(
        scoped_ancestor(
            Step::CrossCompile,
            &head_sha,
            &h_t2,
            &empty_earlier,
            &clean_touched
        ),
        None
    );

    let unreadable_chain = [
        LocalAncestor::Unreadable {
            head: mid.clone(),
            why: "bad mac".to_owned(),
        },
        LocalAncestor::Record(green_ancestor.clone()),
    ];
    assert_eq!(
        scoped_ancestor(
            Step::Lint,
            &head_sha,
            &h_t2,
            &Earlier {
                previous: &unreadable_chain,
                no_previous: "",
                hosted: &[],
                host_diffs: None,
            },
            &clean_touched
        ),
        None
    );

    let mut unclosed = green_ancestor.clone();
    unclosed.closed = false;
    let mut wrong_host = green_ancestor.clone();
    wrong_host.host = "other-host".to_owned();
    let mut expired = green_ancestor.clone();
    expired.units.get_mut("lint").unwrap().at = NOW - MAX_AGE - 1;
    let mut failed = green_ancestor.clone();
    failed.units.get_mut("lint").unwrap().status = Status::Fail;
    let mut waived = green_ancestor.clone();
    waived.units.get_mut("lint").unwrap().status = Status::Waived;
    let mut hosted_lint = green_ancestor.clone();
    hosted_lint.units.get_mut("lint").unwrap().by = Layer::Hosted;
    let mut missing_carried_origin = green_ancestor.clone();
    let absent_origin = "d".repeat(40);
    missing_carried_origin.units.get_mut("lint").unwrap().origin = absent_origin.clone();
    let touched_with_absent = BTreeMap::from([
        (ancestor.clone(), Touched::default()),
        (absent_origin, Touched::default()),
    ]);

    for bad_run in [
        unclosed,
        wrong_host,
        expired,
        failed,
        waived,
        hosted_lint,
        missing_carried_origin,
    ] {
        let bad_chain = [LocalAncestor::Record(bad_run)];
        assert_eq!(
            scoped_ancestor(
                Step::Lint,
                &head_sha,
                &h_t2,
                &Earlier {
                    previous: &bad_chain,
                    no_previous: "",
                    hosted: &[],
                    host_diffs: None,
                },
                &touched_with_absent
            ),
            None
        );
    }

    // Self-origin (`ancestor == head`) rejected.
    assert_eq!(
        scoped_ancestor(Step::Lint, &ancestor, &h_t2, &earlier, &clean_touched),
        None
    );

    // `gate_input` or step-touched rejects scoping.
    let gate_input_touched = BTreeMap::from([(
        ancestor.clone(),
        Touched {
            gate_input: Some("Cargo.toml".to_owned()),
            ..Touched::default()
        },
    )]);
    assert_eq!(
        scoped_ancestor(Step::Lint, &head_sha, &h_t2, &earlier, &gate_input_touched),
        None
    );
    let step_touched = BTreeMap::from([(
        ancestor.clone(),
        Touched {
            steps: BTreeSet::from([Step::CrossCompile]),
            ..Touched::default()
        },
    )]);
    assert_eq!(
        scoped_ancestor(
            Step::CrossCompile,
            &head_sha,
            &h_t2,
            &earlier,
            &step_touched
        ),
        None
    );

    // 4. `plan::plan` refuses to reuse a `scoped_from` outcome in `Form::All`
    //    (T3), `Form::Batch`, and `Layer::Release`.
    let mut scoped_run = green_ancestor;
    scoped_run
        .units
        .get_mut("cross-compile")
        .unwrap()
        .scoped_from = Some("0".repeat(40));
    scoped_run.units.get_mut("lint").unwrap().scoped_from = Some("0".repeat(40));
    let scoped_chain = [LocalAncestor::Record(scoped_run)];
    let scoped_earlier = Earlier {
        previous: &scoped_chain,
        no_previous: "",
        hosted: &[],
        host_diffs: None,
    };
    let mut t3_head = mk_head(Form::All, Layer::Merge);
    t3_head.tree = "tree";
    let t3_plan = plan(&t3_head, &scoped_earlier, &clean_touched);
    for step in [Step::CrossCompile, Step::Lint] {
        assert!(
            matches!(planned_step(&t3_plan, step).action, Action::Run { .. }),
            "T3 full gate must never reuse a scoped pass for {step:?}"
        );
    }
}

#[test]
fn runs_round_trips_signed_scoped_from_and_rejects_tamper() {
    let key = runs::Key::new(vec![0x55; 32]);
    let head = "1".repeat(40);
    let ancestor = "2".repeat(40);
    let id = runs::RecordKey::for_host(&head, HOST);
    let record = GateRun {
        head: head.clone(),
        base: BASE.to_owned(),
        host: HOST.to_owned(),
        units: BTreeMap::from([
            (
                unit(Step::CrossCompile, None),
                Outcome {
                    scoped_from: Some(ancestor.clone()),
                    ..green(&head)
                },
            ),
            (
                unit(Step::Lint, None),
                Outcome {
                    scoped_from: Some(ancestor.clone()),
                    ..green(&head)
                },
            ),
        ]),
        earned: BTreeMap::new(),
        closed: true,
    };

    let rendered = runs::render_keyed(&id, &record, &key);
    assert!(
        rendered.contains(&format!("\t{}{ancestor}\t", runs::SCOPED_PREFIX)),
        "rendered record must include signed scoped:<ancestor> field:\n{rendered}"
    );
    let parsed = runs::parse_keyed(&id, &rendered, &key).unwrap();
    assert_eq!(parsed, record);

    let tampered = rendered.replacen(&ancestor, &"3".repeat(40), 1);
    assert!(
        runs::parse_keyed(&id, &tampered, &key).is_err(),
        "tampering with scoped:<ancestor> must invalidate HMAC"
    );
}

#[test]
fn scoped_plan_render_dag_parse_and_standard_step_args_round_trip() {
    let ancestor = "a".repeat(40);
    let planned = [
        Planned {
            step: Step::CrossCompile,
            action: Action::Run {
                why: "change reaches crates".to_owned(),
            },
            carried: BTreeMap::new(),
            earned: BTreeMap::new(),
            scope: Some(StepScope {
                ancestor: ancestor.clone(),
                ancestor_at: NOW - 60,
                kind: StepScopeKind::CrossCompile {
                    packages: BTreeSet::from([
                        "goodfetch-crawl".to_owned(),
                        "goodfetch-foxhound".to_owned(),
                    ]),
                    features: vec!["goodfetch-collie/test-util".to_owned()],
                    skip_benches_examples: true,
                },
            }),
        },
        Planned {
            step: Step::Lint,
            action: Action::Run {
                why: "tree changed".to_owned(),
            },
            carried: BTreeMap::new(),
            earned: BTreeMap::new(),
            scope: Some(StepScope {
                ancestor: ancestor.clone(),
                ancestor_at: NOW - 60,
                kind: StepScopeKind::Lint {
                    clippy_crates: Some(BTreeSet::from(["goodfetch-crawl".to_owned()])),
                    clippy_features: vec!["goodfetch-collie/opentelemetry".to_owned()],
                    skip_clippy_excluded: true,
                    skip_codegen: true,
                    skip_compat: false,
                },
            }),
        },
    ];

    let text = render(
        Some(&ancestor),
        None,
        &"b".repeat(40),
        &BTreeSet::new(),
        &[],
        &planned,
    );
    let kv = super::dag::KeyValues::parse(&text);
    let cc_scope = super::dag::parse_step_scope("cross-compile", &kv).expect("cross-compile scope");
    let lint_scope = super::dag::parse_step_scope("lint", &kv).expect("lint scope");
    assert_eq!(Some(&cc_scope), planned[0].scope.as_ref());
    assert_eq!(Some(&lint_scope), planned[1].scope.as_ref());

    let mk_req = |name: &str, scope: Option<StepScope>| super::dag::StepExecutionRequest {
        node: super::dag::DagNode {
            name: name.to_owned(),
            kind: steps::Kind::Step,
            stage: steps::Stage::QuickAndLint,
            just: vec![name.to_owned()],
            depends_on: Vec::new(),
            skip_if_failed: Vec::new(),
            pre_skipped_reason: None,
            env_overrides: Vec::new(),
            junit_path: None,
            demand: super::dag::ResourceDemand {
                cpu_tokens: 1,
                memory_gib_tokens: 1,
                exclusive: None,
            },
        },
        action: super::dag::StepAction::Run,
        members: Vec::new(),
        all_plan_members: Vec::new(),
        plan_members_raw: None,
        previous: ancestor.clone(),
        planned_head: "b".repeat(40),
        perf_base: None,
        earned_file: None,
        scope,
    };

    let cc_args =
        super::dag_exec::standard_step_args(&mk_req("cross-compile", Some(cc_scope)), "rec");
    assert_eq!(
        cc_args,
        vec![
            "cross-compile",
            "--packages",
            "goodfetch-crawl",
            "goodfetch-foxhound",
            "--features",
            "goodfetch-collie/test-util",
            "--skip-benches-examples",
        ]
    );

    let lint_args = super::dag_exec::standard_step_args(&mk_req("lint", Some(lint_scope)), "rec");
    assert_eq!(
        lint_args,
        vec![
            "lint",
            "--scope-crates",
            "goodfetch-crawl",
            "--clippy-features",
            "goodfetch-collie/opentelemetry",
            "--skip-clippy-excluded",
            "--skip-codegen",
        ]
    );
}

#[test]
fn verify_validates_scoped_ancestor_provenance_and_rejects_all_fail_closed_cases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);

    // Create an unrelated side branch commit `u` (not an ancestor of `h2`).
    let git_ok = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git_ok(&["checkout", "-q", "-b", "unrelated", &h1]);
    std::fs::write(root.join("unrelated.txt"), "side\n").unwrap();
    git_ok(&["add", "unrelated.txt"]);
    git_ok(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-q",
        "-m",
        "unrelated commit",
    ]);
    let unrelated = git::commit(&root, "HEAD").unwrap();
    let unrelated_tree = git::line(&root, &["rev-parse", "--verify", "HEAD^{tree}"]).unwrap();
    git_ok(&["checkout", "-q", &h2]);

    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    let host = "host-scoped";
    let rk_h1 = runs::RecordKey::for_host(&h1, host);
    let rk_h2 = runs::RecordKey::for_host(&h2, host);
    let rk_u = runs::RecordKey::for_host(&unrelated, host);
    let host_tag = rk_h2.host_tag.clone().unwrap();
    let mut env = crate::environment::Environment::of(&[]);
    env.root = root;
    let docs_build = env.root.join("target/docs-site/build");

    let mk =
        |status: Status, origin: &str, tree: &str, at: u64, scoped_from: Option<String>| Outcome {
            status,
            origin: origin.to_owned(),
            tree: tree.to_owned(),
            at,
            by: Layer::Merge,
            earned_on: None,
            content_key: None,
            scoped_from,
        };
    let write_rec = |rk: &runs::RecordKey, head: &str, rec_host: &str, closed: bool, units| {
        let run = GateRun {
            head: head.to_owned(),
            base: h1.clone(),
            host: rec_host.to_owned(),
            units,
            earned: BTreeMap::new(),
            closed,
        };
        std::fs::write(
            runs::file_for(&records, rk),
            runs::render_keyed(rk, &run, &key),
        )
        .unwrap();
    };
    let write_h2_scoped = |backing: &str, at: u64| {
        let units = build_demo_t2_units(
            &h2,
            &h2_tree,
            &[
                (
                    unit(Step::Quick, Some("demo")),
                    mk(Status::Pass, &h2, &h2_tree, NOW, None),
                ),
                (
                    unit(Step::CrossCompile, None),
                    mk(Status::Pass, &h2, &h2_tree, at, Some(backing.to_owned())),
                ),
                (
                    unit(Step::Lint, None),
                    mk(Status::Pass, &h2, &h2_tree, at, Some(backing.to_owned())),
                ),
            ],
        );
        write_rec(&rk_h2, &h2, host, true, units);
    };
    let verify_form = |form: Form| {
        super::verdict::verify(
            &env,
            &records,
            &key,
            &h2,
            form,
            NOW,
            &docs_build,
            Some(&host_tag),
            false,
        )
        .unwrap()
    };

    // 1. Valid closed, signed, unexpired, same-host ancestor `h1` passes in `Quick` and `T2`.
    write_rec(
        &rk_h1,
        &h1,
        host,
        true,
        build_demo_t2_units(&h1, &h1_tree, &[]),
    );
    write_h2_scoped(&h1, NOW - 100);
    assert_eq!(verify_form(Form::T2), ExitCode::SUCCESS);
    assert_eq!(verify_form(Form::Quick), ExitCode::SUCCESS);

    // 2. Rejected in `Form::All` (T3), `Form::Batch`, and `Form::Changed`.
    for disallowed in [Form::All, Form::Batch, Form::Changed] {
        assert_eq!(
            verify_form(disallowed),
            ExitCode::FAILURE,
            "verify must reject scoped passes in {disallowed:?}"
        );
    }

    // 3. Rejected when backing ancestor is unclosed.
    write_rec(
        &rk_h1,
        &h1,
        host,
        false,
        build_demo_t2_units(&h1, &h1_tree, &[]),
    );
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 4. Rejected when backing ancestor recorded Fail or Waived for `lint`.
    for bad_status in [Status::Fail, Status::Waived, Status::NotRun] {
        write_rec(
            &rk_h1,
            &h1,
            host,
            true,
            build_demo_t2_units(
                &h1,
                &h1_tree,
                &[(
                    unit(Step::Lint, None),
                    mk(bad_status, &h1, &h1_tree, NOW - 100, None),
                )],
            ),
        );
        assert_eq!(
            verify_form(Form::T2),
            ExitCode::FAILURE,
            "verify must reject scoped pass backed by {bad_status:?} ancestor"
        );
    }

    // 5. Rejected when backing ancestor is expired past MAX_AGE.
    let expired_at = NOW - MAX_AGE - 1;
    write_rec(
        &rk_h1,
        &h1,
        host,
        true,
        build_demo_t2_units(
            &h1,
            &h1_tree,
            &[(
                unit(Step::Lint, None),
                mk(Status::Pass, &h1, &h1_tree, expired_at, None),
            )],
        ),
    );
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 6. Rejected when backing ancestor record has another host fingerprint (via legacy slot).
    let _ = std::fs::remove_file(runs::file_for(&records, &rk_h1));
    let legacy_h1 = runs::RecordKey::legacy(&h1);
    write_rec(
        &legacy_h1,
        &h1,
        "different-host",
        true,
        build_demo_t2_units(&h1, &h1_tree, &[]),
    );
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);
    let _ = std::fs::remove_file(runs::file_for(&records, &legacy_h1));

    // 7. Rejected when backing ancestor record is missing.
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 8. Rejected when backing ancestor record is tampered / unsigned.
    write_rec(
        &rk_h1,
        &h1,
        host,
        true,
        build_demo_t2_units(&h1, &h1_tree, &[]),
    );
    let h1_path = runs::file_for(&records, &rk_h1);
    let tampered = format!(
        "{}lint\tpass\t{h1}\t{h1_tree}\t{NOW}\tmerge\t{}\n",
        std::fs::read_to_string(&h1_path).unwrap(),
        "0".repeat(64)
    );
    std::fs::write(&h1_path, tampered).unwrap();
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 9. Rejected when backing commit is not a Git ancestor (`unrelated`).
    write_rec(
        &rk_u,
        &unrelated,
        host,
        true,
        build_demo_t2_units(&unrelated, &unrelated_tree, &[]),
    );
    write_h2_scoped(&unrelated, NOW - 100);
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 10. Rejected when backing commit equals head (self-loop).
    write_h2_scoped(&h2, NOW - 100);
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);

    // 11. Rejected when backing ancestor record carried a hosted (`Layer::Hosted`) pass for `lint`.
    let mut hosted_lint_outcome = mk(Status::Pass, &h1, &h1_tree, NOW - 100, None);
    hosted_lint_outcome.by = Layer::Hosted;
    write_rec(
        &rk_h1,
        &h1,
        host,
        true,
        build_demo_t2_units(
            &h1,
            &h1_tree,
            &[(unit(Step::Lint, None), hosted_lint_outcome)],
        ),
    );
    write_h2_scoped(&h1, NOW - 50);
    assert_eq!(verify_form(Form::T2), ExitCode::FAILURE);
}

#[test]
fn resolve_lint_scope_with_empty_crates_skips_clippy_and_exclusive_checks() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask manifest dir has repo root parent");
    let cargo_os = std::ffi::OsStr::new("cargo");
    let ws_crates = BTreeSet::from(["goodfetch-crawl".to_owned(), "xtask".to_owned()]);

    // `resolve_lint_scope` with empty crates skips clippy + exclusive checks without spawning cargo.
    let empty_lint = super::resolve_lint_scope(
        (cargo_os, root, &ws_crates),
        BTreeSet::new(),
        (false, false, false),
    );
    assert!(matches!(
        empty_lint,
        Some(super::StepScopeKind::Lint {
            clippy_crates: Some(ref c),
            skip_clippy_excluded: true,
            skip_codegen: true,
            skip_compat: true,
            ..
        }) if c.is_empty()
    ));
}

#[test]
fn resolve_host_check_lock_path_delegates_to_quiet_host_and_anchors_relative_paths() {
    let root = Path::new("/workspace/root");
    let git_common = Path::new("/workspace/.git");

    assert_eq!(
        super::resolve_host_check_lock_path(
            root,
            Some(Path::new("rel/explicit.lock")),
            Some(std::ffi::OsStr::new("/env/ignored.lock")),
            Some(git_common),
        ),
        root.join("rel/explicit.lock")
    );
    assert_eq!(
        super::resolve_host_check_lock_path(
            root,
            Some(Path::new("")),
            Some(std::ffi::OsStr::new("rel/env.lock")),
            Some(git_common),
        ),
        root.join("rel/env.lock")
    );
    assert_eq!(
        super::resolve_host_check_lock_path(
            root,
            None,
            Some(std::ffi::OsStr::new("   ")),
            Some(git_common),
        ),
        git_common.join(crate::quiet_host::DEFAULT_LOCK_FILE)
    );
    assert_eq!(
        super::resolve_host_check_lock_path(root, None, None, None),
        root.join("target")
            .join(crate::quiet_host::DEFAULT_LOCK_FILE)
    );
}

#[test]
fn host_mismatch_reason_includes_differing_host_input_keys() {
    let mut record = full_green_run();
    record.host = "other-host-fp".to_owned();
    let chain = [LocalAncestor::Record(record)];
    let diffs = BTreeMap::from([(
        "other-host-fp".to_owned(),
        vec!["probe:podman".to_owned(), "env:RUSTFLAGS".to_owned()],
    )]);
    let earlier = Earlier {
        previous: &chain,
        no_previous: "no earlier run",
        hosted: &[],
        host_diffs: Some(&diffs),
    };
    let members = members();
    let shuffled = BTreeSet::new();
    let lint_holds = || Ok(());
    let head = Head {
        base: BASE,
        members: &members,
        shuffled: &shuffled,
        tree: HEAD_TREE,
        host: HOST,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::All,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &BTreeMap::new(),
        change_selects_docs: true,
    };
    let planned = plan(&head, &earlier, &BTreeMap::new());
    let Action::Run { why } = action(&planned, Step::Perf) else {
        panic!("expected Step::Perf to rerun on host mismatch");
    };
    assert_eq!(
        why,
        "the host or its tools changed since the run on earlier (differing host inputs: probe:podman, env:RUSTFLAGS)"
    );
}

struct ThreeCommitGateFixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    records: std::path::PathBuf,
    h1: String,
    h1_tree: String,
    h2: String,
    h2_tree: String,
    h3: String,
    h3_tree: String,
    key: runs::Key,
}

fn init_three_commit_gate_fixture() -> ThreeCommitGateFixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let ((h1, h1_tree), (h2, h2_tree)) = init_two_commit_demo_repo(&root);
    std::fs::write(root.join("README.md"), "third commit\n").unwrap();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_git(&["add", "README.md"]);
    run_git(&["commit", "--quiet", "--no-verify", "-m", "grandchild"]);
    let h3 = run_git(&["rev-parse", "HEAD"]);
    let h3_tree = run_git(&["rev-parse", "HEAD^{tree}"]);
    let key = runs::Key::load_or_create(&records.join("gate.key")).unwrap();
    ThreeCommitGateFixture {
        _dir: dir,
        root,
        records,
        h1,
        h1_tree,
        h2,
        h2_tree,
        h3,
        h3_tree,
        key,
    }
}

fn signed_lint_run(base: &str, head: &str, tree: &str, host: &str) -> GateRun {
    GateRun {
        head: head.to_owned(),
        base: base.to_owned(),
        host: host.to_owned(),
        units: BTreeMap::from([(
            unit(Step::Lint, None),
            Outcome {
                status: Status::Pass,
                origin: head.to_owned(),
                tree: tree.to_owned(),
                at: NOW,
                by: Layer::Merge,
                earned_on: None,
                content_key: None,
                scoped_from: None,
            },
        )]),
        earned: BTreeMap::new(),
        closed: true,
    }
}

fn previous_for_h3(fixture: &ThreeCommitGateFixture, this_host: &str) -> super::earlier::Previous {
    let demo_members = BTreeSet::from(["demo".to_owned()]);
    let empty_shuffled = BTreeSet::new();
    let empty_release = BTreeMap::new();
    let lint_holds = || Ok(());
    let gated = Head {
        base: &fixture.h1,
        members: &demo_members,
        shuffled: &empty_shuffled,
        tree: &fixture.h3_tree,
        host: this_host,
        now: NOW,
        lint: LintReads::new(&lint_holds),
        form: Form::T2,
        layer: Layer::Merge,
        pin: PIN,
        release_differs: &empty_release,
        change_selects_docs: false,
    };
    super::earlier::previous(
        &fixture.root,
        &fixture.records,
        &fixture.h3,
        &gated,
        &fixture.key,
        false,
        None,
    )
    .unwrap()
}

#[test]
fn earlier_skips_valid_unsigned_pre_hmac_legacy_record_and_preserves_nearer_other_host() {
    let fixture = init_three_commit_gate_fixture();
    let this_host = "a".repeat(64);
    let other_host = "b".repeat(64);
    let legacy_host = "c".repeat(64);

    let keyed_h2_other = runs::RecordKey::for_host(&fixture.h2, &other_host);
    let h2_run = signed_lint_run(&fixture.h1, &fixture.h2, &fixture.h2_tree, &other_host);
    std::fs::write(
        runs::file_for(&fixture.records, &keyed_h2_other),
        runs::render_keyed(&keyed_h2_other, &h2_run, &fixture.key),
    )
    .unwrap();

    let legacy_h1 = runs::RecordKey::legacy(&fixture.h1);
    let unsigned_h1 = format!(
        "base\t{}\nhost\t{legacy_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
        fixture.h1, fixture.h1, fixture.h1_tree
    );
    std::fs::write(runs::file_for(&fixture.records, &legacy_h1), &unsigned_h1).unwrap();

    let prev = previous_for_h3(&fixture, &this_host);
    assert_eq!(prev.nearest_key.as_ref(), Some(&keyed_h2_other));
    assert_eq!(
        prev.nearest_record().map(|r| r.host.as_str()),
        Some(other_host.as_str()),
        "unsigned legacy ancestor must not hide nearer other-host record"
    );
    assert!(
        !prev
            .chain
            .iter()
            .any(|entry| matches!(entry, LocalAncestor::Unreadable { .. })),
        "unsigned legacy record must not push an Unreadable barrier"
    );
}

#[test]
fn earlier_skips_valid_unsigned_pre_hmac_legacy_record_and_reaches_older_same_host() {
    let fixture = init_three_commit_gate_fixture();
    let this_host = "a".repeat(64);
    let legacy_host = "c".repeat(64);

    let keyed_h1_this = runs::RecordKey::for_host(&fixture.h1, &this_host);
    let h1_run = signed_lint_run(&fixture.h1, &fixture.h1, &fixture.h1_tree, &this_host);
    std::fs::write(
        runs::file_for(&fixture.records, &keyed_h1_this),
        runs::render_keyed(&keyed_h1_this, &h1_run, &fixture.key),
    )
    .unwrap();

    let legacy_h2 = runs::RecordKey::legacy(&fixture.h2);
    let unsigned_h2 = format!(
        "base\t{}\nhost\t{legacy_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
        fixture.h1, fixture.h2, fixture.h2_tree
    );
    std::fs::write(runs::file_for(&fixture.records, &legacy_h2), &unsigned_h2).unwrap();

    let prev = previous_for_h3(&fixture, &this_host);
    assert_eq!(prev.nearest_key.as_ref(), Some(&keyed_h1_this));
    assert_eq!(
        prev.nearest_record().map(|r| r.head.as_str()),
        Some(fixture.h1.as_str()),
        "unsigned legacy record at h2 must be skipped cleanly to reach signed same-host h1"
    );
}

#[derive(Clone, Copy, Debug)]
enum FailClosedRecordCase {
    BadMacLegacy,
    TamperedLegacy,
    MalformedLegacy,
    UnsignedKeyed,
    UnsignedLegacySameHost,
    UnsignedLegacyPostHmacClosed,
    UnsignedLegacyPostHmacNotRun,
    UnsignedLegacyTruncated63HexMac,
    UnsignedLegacyOverwrittenNotRun,
    UnsignedLegacyUppercaseSameHost,
    UnsignedLegacyNonHexHost,
    UnsignedLegacyNonStressSevenColumn,
}

#[rstest]
#[case::bad_mac_legacy(FailClosedRecordCase::BadMacLegacy)]
#[case::tampered_legacy(FailClosedRecordCase::TamperedLegacy)]
#[case::malformed_legacy(FailClosedRecordCase::MalformedLegacy)]
#[case::unsigned_keyed(FailClosedRecordCase::UnsignedKeyed)]
#[case::unsigned_legacy_same_host(FailClosedRecordCase::UnsignedLegacySameHost)]
#[case::unsigned_legacy_post_hmac_closed(FailClosedRecordCase::UnsignedLegacyPostHmacClosed)]
#[case::unsigned_legacy_post_hmac_not_run(FailClosedRecordCase::UnsignedLegacyPostHmacNotRun)]
#[case::unsigned_legacy_truncated_63_hex_mac(FailClosedRecordCase::UnsignedLegacyTruncated63HexMac)]
#[case::unsigned_legacy_overwritten_not_run(FailClosedRecordCase::UnsignedLegacyOverwrittenNotRun)]
#[case::unsigned_legacy_uppercase_same_host(FailClosedRecordCase::UnsignedLegacyUppercaseSameHost)]
#[case::unsigned_legacy_non_hex_host(FailClosedRecordCase::UnsignedLegacyNonHexHost)]
#[case::unsigned_legacy_non_stress_seven_column(
    FailClosedRecordCase::UnsignedLegacyNonStressSevenColumn
)]
fn earlier_fails_closed_on_invalid_or_non_legacy_record(#[case] case: FailClosedRecordCase) {
    let fixture = init_three_commit_gate_fixture();
    let wrong_key = runs::Key::new(vec![0x99; 32]);
    let this_host = "a".repeat(64);
    let legacy_host = "c".repeat(64);

    let keyed_h1 = runs::RecordKey::for_host(&fixture.h1, &this_host);
    let h1_run = signed_lint_run(&fixture.h1, &fixture.h1, &fixture.h1_tree, &this_host);
    std::fs::write(
        runs::file_for(&fixture.records, &keyed_h1),
        runs::render_keyed(&keyed_h1, &h1_run, &fixture.key),
    )
    .unwrap();

    let h2_run = signed_lint_run(&fixture.h1, &fixture.h2, &fixture.h2_tree, &this_host);
    let legacy_h2 = runs::RecordKey::legacy(&fixture.h2);
    let keyed_h2 = runs::RecordKey::for_host(&fixture.h2, &this_host);

    let (rk, contents) = match case {
        FailClosedRecordCase::BadMacLegacy => (
            legacy_h2,
            runs::render_keyed(&runs::RecordKey::legacy(&fixture.h2), &h2_run, &wrong_key),
        ),
        FailClosedRecordCase::TamperedLegacy => (
            legacy_h2,
            runs::render_keyed(&runs::RecordKey::legacy(&fixture.h2), &h2_run, &fixture.key)
                .replacen("\tpass\t", "\tfail\t", 1),
        ),
        FailClosedRecordCase::MalformedLegacy => (
            legacy_h2,
            format!("base\t{}\nnot-a-valid-line\n", fixture.h1),
        ),
        FailClosedRecordCase::UnsignedKeyed => (
            keyed_h2,
            format!(
                "base\t{}\nhost\t{this_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacySameHost => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{this_host}\nlint\tfail\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyPostHmacClosed => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{legacy_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\nclosed\tcomplete\n",
                fixture.h1, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyPostHmacNotRun => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{legacy_host}\nlint\tnot-run\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyTruncated63HexMac => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{legacy_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\t{}\n",
                fixture.h1,
                fixture.h2,
                fixture.h2_tree,
                "a".repeat(63)
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyOverwrittenNotRun => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{legacy_host}\nlint\tnot-run\t{}\t{}\t{NOW}\tmerge\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1, fixture.h2, fixture.h2_tree, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyUppercaseSameHost => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1,
                this_host.to_ascii_uppercase(),
                fixture.h2,
                fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyNonHexHost => (
            legacy_h2,
            format!(
                "base\t{}\nhost\tnot-a-valid-host\nlint\tpass\t{}\t{}\t{NOW}\tmerge\n",
                fixture.h1, fixture.h2, fixture.h2_tree
            ),
        ),
        FailClosedRecordCase::UnsignedLegacyNonStressSevenColumn => (
            legacy_h2,
            format!(
                "base\t{}\nhost\t{legacy_host}\nlint\tpass\t{}\t{}\t{NOW}\tmerge\t{}\n",
                fixture.h1,
                fixture.h2,
                fixture.h2_tree,
                "b".repeat(40)
            ),
        ),
    };

    std::fs::write(runs::file_for(&fixture.records, &rk), contents).unwrap();
    let prev = previous_for_h3(&fixture, &this_host);
    assert!(
        matches!(
            prev.chain.first(),
            Some(LocalAncestor::Unreadable { head, .. }) if head == &fixture.h2
        ),
        "{case:?} record must fail closed with LocalAncestor::Unreadable on h2, got: {:?}",
        prev.chain
    );
}
