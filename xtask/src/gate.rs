//! Size: one concern, the CLI orchestration, plan rendering, and record
//! writing for `xtask gate` (ADR 0135), delegating pure planning, record
//! signing, and history walkback to its submodules.
//!
//! `xtask gate`, the incremental local gate (ADR 0135): `just pre-merge all` on
//! a head that descends from a head whose gate already ran reruns only the
//! steps, and the members' tests, that the change since then reaches, by `xtask
//! affected` and by the evidence of what each member read (`evidence`), and
//! every check that judges the whole change; it reuses the other green
//! results. Five of those checks give a result that follows from the tree and
//! the host (lint, the feature combinations, the fuzz-target check, the
//! proofs and the Journey task lists), and xtask's codegen tests from those
//! and the base: a run on the same tree reuses theirs too, lint's once the
//! plan has read again what lint reads besides the two (`lint`). A hosted
//! run's units count for the steps the hosted tier owns when its record
//! names the CI image the tree pins and this repository (`plan::Pin`), and
//! one red on the head's tree makes the gate red. A red result, a result
//! older than a day and a result from another host fingerprint (`host`) are
//! never reused, a change to the gate's own inputs reruns everything, and a
//! working tree with uncommitted changes neither reuses nor records anything.
//! - **steps**: prints what a form of `just pre-merge` runs, in its order,
//!   and the `just` command of each step (`steps`), which `ci/pre-merge.sh`
//!   follows.
//! - **plan**: prints the `previous`, `head`, `members` and `unowned` lines,
//!   the `perf.base` line, then each step's `<step>.action` (`run`, `part`,
//!   `reuse`, `covered` for the Quick suite and the codegen tests, whose
//!   tests the Pre-merge suite's units hold, `left` for a step a hosted job
//!   leaves to the layer that owns it, or the Release cell to its own steps,
//!   or `red` for one a hosted run went red on on this tree), `<step>.members`
//!   and `<step>.why` lines, which
//!   `ci/pre-merge.sh` reads through `ci/output-value.sh` and follows; says
//!   the same in words on stderr for the run's log, with the evidence that
//!   reaches a member the selection misses; and writes the plan and the
//!   carried results into the run's record.
//! - **record**: appends a step's result to the run's record, only for the
//!   planned head on a clean tree. A failed step run per member records
//!   green each crate its nextest JUnit files show passed in full, and its
//!   other members red (`attribution`). A red stress run also leaves each
//!   crate short of its counts, with no failing test, its clean passes
//!   ([`plan::EarnedPasses`]), which the plan keeps while a green result would
//!   hold.
//! - **compare**: the backstop's check: from a full run's record, each
//!   result that an incremental run on the same tree reused and the full
//!   run found red, as `miss` lines, or `suspect` lines for a step run per
//!   member, whose red the members that run reran may hold; and, whatever
//!   the full run found and whatever its tree, each result of a merge since
//!   the backstop's last green run that counted earned passes, as `earned`
//!   lines.
//! - **duplicates**: from every run in the records, each unit a run ran, not
//!   reused, on a tree where an earlier run had recorded it green, naming both
//!   layers (`duplicates`): nothing runs twice on one tree.
//! - **shards**: whether a hosted run's Pre-merge shards ran the gate's own
//!   selection of the plan's members, each test once (`shards`), before the
//!   run records their units.
//! - **quick**: whether `just quick` already passed with a key, and a run's
//!   result, for the implementer's `just quick` and the pre-push hook
//!   (`quick_runs`).
//!
//! Size: single CLI entry point for `xtask gate` dispatching across its
//! submodules (`host`, `steps`, `plan`, `record`, `verify`, `circuit_breaker`,
//! `attribution`, `compare`, `duplicates`, `shards`, `quick_runs`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

mod attribution;
mod budget;
mod circuit_breaker;
mod compare;
mod dag;
mod dag_exec;
mod docs_axe;
mod docs_axe_deps;
mod duplicates;
mod earlier;
mod evidence;
mod host;
mod inventory;
pub(crate) mod journal;
mod lint;
mod nextest_plan;
pub(crate) mod phase_checkpoint;
mod plan;
mod quick_runs;
mod record;
mod release;
mod runs;
mod shadow;
mod shards;
mod steps;
mod store_fs;
pub(crate) mod subblock_cache;
mod subblock_exec;
pub(crate) mod subblock_key;
pub(crate) mod t3;
pub(crate) mod t3_common;
pub(crate) mod t3_sched;
mod t3_verify;
mod target_pool;
mod verdict;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};

use crate::affected::{
    self, CompileScope, Job, Range, RepoPath, ScopeEvidence, UnitGraphParity, WorkspaceMembers,
};
use crate::environment::Environment;
use crate::{git, github, metadata, output};
use earlier::{PerfBase, Previous};
use evidence::RustInputs;
use plan::{
    Action, GateRun, Head, Layer, LintReads, Outcome, Pin, Planned, StepScope, StepScopeKind,
    Touched, UNOWNED, short, unit,
};
use steps::Step;

/// The branch whose merge base with the head is the change's base.
const BASE_BRANCH: &str = "origin/main";

pub(crate) use plan::Status;
pub(crate) use runs::earned_passes;

/// `xtask gate`'s commands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Prints the steps a form of `just pre-merge` runs, in their order,
    /// with the `just` command of each.
    Steps {
        #[arg(long, value_enum)]
        form: steps::Form,
    },
    /// Executes a gate form through the resource-token step DAG scheduler
    /// (`S3`, spec `#4312` / `#4331`).
    Run(dag_exec::RunArguments),

    /// Prints which steps this run reruns, over which members, and which it
    /// reuses from an earlier run on an ancestor head, and writes the plan
    /// into `records`.
    Plan(PlanArguments),
    /// Appends a step's result to the record of the run on HEAD, for the
    /// units the plan ran; nothing without a plan for HEAD (`record`).
    Record(record::Arguments),
    /// Appends the signed run-closed marker to the record of the run on HEAD
    /// when a gate run concludes cleanly (`R3`, owner decision `P19`, ADR 0135).
    Close(record::CloseArguments),
    /// Checks a gate run's verdict before `just merge` merges it: every unit
    /// of every required step of `form` holds a signed green result, either
    /// run on `head`'s own tree or reused from an earlier signed run on an
    /// ancestor with that ancestor's tree (`verdict`).
    Verify {
        /// The folder of the gate's records.
        #[arg(long)]
        records: std::path::PathBuf,
        /// The host's gate key; defaults to the host's key outside every worktree.
        #[arg(long)]
        key: Option<std::path::PathBuf>,
        /// The head whose verdict is checked: HEAD must be it.
        #[arg(long)]
        head: String,
        /// The gate form whose required steps must all hold (`all`, `quick`, `batch`).
        #[arg(long, value_enum, default_value = "all")]
        form: steps::Form,
        /// Optional Unix timestamp for age-limit verification (defaults to current wall clock).
        #[arg(long)]
        now: Option<u64>,
        /// Optional built docs-site directory for content-key verification
        /// (defaults to `target/docs-site/build`).
        #[arg(long)]
        docs_build_dir: Option<std::path::PathBuf>,
        /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
        /// ledger slot instead of relying on `<head>.active` (`E3`).
        #[arg(long)]
        host_tag: Option<String>,
        /// Allow a non-reusable `docs-site-axe` observation failure during a
        /// `--observe-t2` T2 ramp (`GOODFETCH_OBSERVE_T2=1`).
        #[arg(long)]
        observe_t2: bool,
        /// Accept `waived` units solely for waivable `T2` JUnit steps
        /// (`t2-suite`, `smoke-journeys`) and non-reusable `docs-site-axe`
        /// observation outcomes recorded on `head` itself during an explicit
        /// `--observe-t2` merge (`E7`, ADR 0135 `P1`/`P2`).
        #[arg(long)]
        allow_observe_t2_waived: bool,
    },
    /// Prints, as a JSON array, each result an incremental run on the full
    /// run's tree reused and the full run on `full` did not find green, with
    /// its kind (`miss`, `suspect`, `unchecked`), unit, step and member; each
    /// result of a run merged since `since` that counted earned passes
    /// (`earned`), whatever its tree, with its run's base; and each such run
    /// whose record cannot be read (`unreadable`): the backstop's check.
    Compare {
        /// The folder of the full run's record.
        #[arg(long)]
        records: std::path::PathBuf,
        /// The folder of the incremental runs to compare it with, as the
        /// backstop reads `just merge`'s; `records` by default.
        #[arg(long)]
        runs: Option<std::path::PathBuf>,
        /// The host's gate key; defaults to the host's key outside every worktree.
        #[arg(long)]
        key: Option<std::path::PathBuf>,
        /// The head of the full run (`GOODFETCH_GATE_FULL=1`).
        #[arg(long)]
        full: String,
        /// The commit of the backstop's last green run that `full` holds: what
        /// it holds has been checked. With none, every run `full` holds counts.
        #[arg(long)]
        since: Option<String>,
        /// Explicit 16-char lowercase hex host tag selecting the `(full, host_tag)`
        /// ledger slot instead of relying on `<full>.active` (`E3`).
        #[arg(long)]
        host_tag: Option<String>,
    },
    /// Fails, naming both layers, on each unit a run ran, not reused, on a
    /// tree where an earlier run had recorded it green (`duplicates`).
    Duplicates {
        /// The folder of the gate's records.
        #[arg(long)]
        records: std::path::PathBuf,
        /// The host's gate key; defaults to the host's key outside every worktree.
        #[arg(long)]
        key: Option<std::path::PathBuf>,
        /// The folder of the hosted runs' records that `ci/hosted-records.sh`
        /// downloaded for `just merge`, whose units count as run there.
        #[arg(long)]
        hosted_records: Option<std::path::PathBuf>,
    },
    /// Fails when a hosted run's Pre-merge shards did not run the archive's
    /// listing of the plan's members, each test once, or left a snapshot of
    /// theirs unread (`shards`).
    Shards(shards::Arguments),
    /// `just quick`'s runs in the gate's records (`quick_runs`).
    Quick {
        #[command(subcommand)]
        command: quick_runs::Command,
    },
    /// Computes the host's dynamic gate resource budget and verifies the
    /// shared `quiet share` host lock (`#4152`, `#4201`) is not held.
    HostCheck(HostCheckArguments),
    /// Evaluates the `t2-integration` bounded circuit breaker (`#4202`):
    /// trips on > 15 new failing tests (excluding `ci/known-failures.toml`),
    /// >= 3 independent failing packages, or an infrastructure fault.
    CircuitBreaker(circuit_breaker::Arguments),
    /// Evaluates JUnit test outcomes against `ci/known-failures.toml` in
    /// no-new-red ratchet mode (`D2`, spec `#4187` / `#4212`): known failures
    /// do not block, any unlisted failure fails unless `--observe-t2` is set,
    /// and newly-passing entries emit `note[ratchet-cleanup]` reminders.
    EvaluateRatchet {
        /// JUnit XML files or directories containing `.xml` files.
        #[arg(long = "junit")]
        junit: Vec<std::path::PathBuf>,
        /// Immutable per-invocation evidence directory containing `manifest.json` (`E1`).
        #[arg(long = "evidence-dir")]
        evidence_dirs: Vec<std::path::PathBuf>,
        /// Observation-window ramp toggle (3-5 merges): report new failures
        /// without blocking the merge.
        #[arg(long)]
        observe_t2: bool,
        /// Exit status of the evaluated step; a non-zero exit with no JUnit
        /// failure accounted for in `ci/known-failures.toml` fails closed
        /// unless `--observe-t2` is set.
        #[arg(long, default_value_t = 0)]
        exit_status: i32,
        /// Whether a non-JUnit sub-step (such as doctests or a compile/crash
        /// exit) failed alongside JUnit-producing runners; always fails closed
        /// even under `--observe-t2`.
        #[arg(long)]
        non_test_failure: bool,
        /// Whether the active expected-vs-observed test inventory guard (`E6`)
        /// failed; always classifies as a non-JUnit/inventory failure and fails
        /// closed in both strict `T2` and `--observe-t2`.
        #[arg(long)]
        inventory_fault: bool,
    },
    /// Validates that a test-producing invocation's immutable evidence folder
    /// contains a valid structured `manifest.json` (`E1`, #4320).
    ValidateEvidence {
        /// Path to the invocation's immutable evidence directory.
        #[arg(long)]
        dir: std::path::PathBuf,
    },
    /// Enforces expected runner test listings against observed JUnit inventory
    /// per `(runner, member)` (`E6`, #4308): fails closed on unexpected
    /// zero-test units, missing/unmatched test IDs, or unreadable manifests/listings.
    Inventory(inventory::Arguments),
    /// Event-driven `T3` full-workspace safety net debt tracking and host
    /// preflight checks (`D1`, spec `#4188` / `#4213`).
    T3 {
        #[command(subcommand)]
        command: t3::Command,
    },
    /// Signed same-commit-only checkpoints for stochastic/metrology `T3` phases
    /// (`counts-deep`, `perf`, `daemon-soak`, `fuzz-32`, `swarm-dst-proptest`,
    /// `constrained-shuffled`; `#4371` / `#4377`).
    PhaseCheckpoint {
        #[command(subcommand)]
        command: phase_checkpoint::Command,
    },
    /// Content-keyed signed docs-site Playwright accessibility sweep ledger
    /// (`N3`, spec `#4339` / `#4340`, owner decision `P9`).
    DocsAxe {
        #[command(subcommand)]
        command: DocsAxeCommand,
    },
    /// Bounded-disk per-PR LRU merge-gate target-slot pool with `O(1)` atomic
    /// canonical swap and Git-blob-OID-verified `mtime` restoration (`TC1`/`TC2`, spec `#4360`).
    TargetPool {
        #[command(subcommand)]
        command: target_pool::Command,
    },
    /// Evicts expired or over-quota Level 1 sub-block cache artifacts and
    /// compacts the signed `subblocks.tsv` ledger (`#4373`).
    CacheGc(subblock_cache::GcArguments),
    /// Level 2 signed per-test execution journal, exact 5-runner resume filter
    /// planning, deterministic JUnit merge, and ADR 0064 `FAIL -> PASS` audit
    /// (`#4375`).
    Journal {
        #[command(subcommand)]
        command: journal::Command,
    },
    /// Synthesizes an ephemeral `--tool-config-file` TOML with nextest LPT
    /// `priority` overrides from `GOODFETCH_RESULTS_DIR/index.jsonl` (`GE2`, `#4380`).
    NextestLpt(nextest_plan::LptArguments),
    /// Validates the union of `INSTA_SNAPSHOT_REFERENCES_FILE` outputs once at
    /// gate end against pre-generated `cargo-metadata.json` (`GE2`, `#4380`).
    UnreferencedSnapshots(nextest_plan::UnreferencedSnapshotsArguments),
}

/// Subcommands of `xtask gate docs-axe`.
#[derive(clap::Subcommand)]
pub(crate) enum DocsAxeCommand {
    /// Computes the whole-site content key and content-key-derived sweep seed.
    Key {
        /// Built docs-site output directory (defaults to `target/docs-site/build`).
        #[arg(long)]
        build_dir: Option<std::path::PathBuf>,
    },
    /// Looks up a valid, unexpired, same-host signed accessibility sweep pass
    /// for the current built docs site and audit inputs.
    Lookup {
        /// Shared gate records directory.
        #[arg(long)]
        records: std::path::PathBuf,
        /// Host gate key; defaults to the host's key outside every worktree.
        #[arg(long)]
        key: Option<std::path::PathBuf>,
        /// Planned head whose `<head>.tsv` carries the host fingerprint.
        #[arg(long)]
        head: Option<String>,
        /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
        /// ledger slot instead of relying on `<head>.active` (`E3`).
        #[arg(long)]
        host_tag: Option<String>,
        /// Gate form (`t2`, `all`, `quick`, `batch`, `docs`).
        #[arg(long, value_enum, default_value = "t2")]
        form: steps::Form,
        /// Layer executing the check (`merge`, `release`, ...).
        #[arg(long, value_enum, default_value = "merge")]
        layer: Layer,
        /// Now, in seconds since the Unix epoch.
        #[arg(long)]
        now: u64,
        /// Built docs-site output directory (defaults to `target/docs-site/build`).
        #[arg(long)]
        build_dir: Option<std::path::PathBuf>,
        /// Step environment variables (`NAME=value` lines) when `--head` is omitted.
        #[arg(long, default_value = "")]
        environment: String,
        /// Forced full gate (`GOODFETCH_GATE_FULL=1`): always bypasses cache.
        #[arg(long)]
        full: bool,
        /// `--observe-t2` active: never reuses cached accessibility verdicts.
        #[arg(long)]
        observe_t2: bool,
        /// Waived failure status active: never reuses cached accessibility verdicts.
        #[arg(long)]
        waived: bool,
        /// `T3` full run active: always bypasses cached accessibility verdicts.
        #[arg(long)]
        t3_mode: bool,
        /// Optional path to write the JSON array of missing/changed/expired
        /// `next` sitemap paths for incremental Playwright execution (`N4`).
        #[arg(long)]
        write_missing_pages: Option<std::path::PathBuf>,
    },
    /// Records signed whole-site and/or per-page accessibility passes into
    /// `docs-axe.tsv` only when Playwright JUnit XML proves every targeted
    /// page passed in both `light` and `dark` themes with zero failed/skipped
    /// shards, `--observe-t2`/waived is off, and no docs-site accessibility
    /// test is quarantined.
    Record {
        /// Shared gate records directory.
        #[arg(long)]
        records: std::path::PathBuf,
        /// Host gate key; defaults to the host's key outside every worktree.
        #[arg(long)]
        key: Option<std::path::PathBuf>,
        /// Commit head that passed.
        #[arg(long)]
        head: String,
        /// Explicit 16-char lowercase hex host tag selecting the `(head, host_tag)`
        /// ledger slot instead of relying on `<head>.active` (`E3`).
        #[arg(long)]
        host_tag: Option<String>,
        /// Layer that ran the sweep.
        #[arg(long, value_enum, default_value = "merge")]
        by: Layer,
        /// Now, in seconds since the Unix epoch.
        #[arg(long)]
        now: u64,
        /// Playwright JUnit XML file(s) proving targeted pages passed in both
        /// `light` and `dark` themes.
        #[arg(long)]
        junit: Vec<std::path::PathBuf>,
        /// Built docs-site output directory (defaults to `target/docs-site/build`).
        #[arg(long)]
        build_dir: Option<std::path::PathBuf>,
        /// Step environment variables (`NAME=value` lines) when `<head>.tsv` is absent.
        #[arg(long, default_value = "")]
        environment: String,
        /// `--observe-t2` active: refuses recording reusable green entries.
        #[arg(long)]
        observe_t2: bool,
        /// Waived failure status active: refuses recording reusable green entries.
        #[arg(long)]
        waived: bool,
        /// Optional JSON array file of targeted sitemap paths audited in an
        /// incremental run (`N4`); when omitted, requires all 32 shards and
        /// every `next` page in both themes.
        #[arg(long)]
        pages_file: Option<std::path::PathBuf>,
    },
}

/// Returns the gate's allocated CPU budget for parallel sub-runners such as
/// `xtask lint` (`#4335`).
pub(crate) fn allocated_cpus(cores_override: Option<usize>) -> usize {
    let capacity = budget::detect_host_capacity_with_paths(None, None);
    budget::compute_budget_for_profile(
        &capacity,
        budget::BudgetProfile::Standard,
        budget::BudgetOverrides {
            cores: cores_override,
            ..budget::BudgetOverrides::default()
        },
    )
    .allocated_cpus
}

/// What `xtask gate host-check` takes.
#[derive(clap::Args)]
pub(crate) struct HostCheckArguments {
    /// Optional path to the shared `quiet share` lock file; defaults to
    /// `GOODFETCH_QUIET_SHARE_LOCK` or `<git-common-dir>/goodfetch-bench-host.lock`.
    #[arg(long)]
    quiet_share_lock: Option<std::path::PathBuf>,
    /// Skip probing the shared `quiet share` lock when the parent launcher
    /// already acquired it (`GOODFETCH_QUIET_SHARE_LOCK_HELD=1`).
    #[arg(long)]
    lock_held: bool,
    /// Gate budget profile (`standard`, `t3-quiet-window`, `t3-disjoint-cores`).
    #[arg(long, value_enum, default_value = "standard")]
    profile: budget::BudgetProfile,
    /// Optional core budget override (`GOODFETCH_GATE_CORES`).
    #[arg(long)]
    cores: Option<usize>,
    /// Optional CPU affinity override (`GOODFETCH_GATE_CPUS`).
    #[arg(long)]
    cpus: Option<String>,
    /// Optional memory high cap override in GiB (`GOODFETCH_GATE_MEMORY_HIGH_GB`).
    #[arg(long, alias = "memory-high-gb")]
    memory_high_gib: Option<u64>,
    /// Portable host reserve fraction in percent (`0..=100`, default `12`).
    #[arg(long)]
    reserve_pct: Option<u64>,
    /// Portable elastic floor fraction in percent (`1..=100`, default `38`).
    #[arg(long)]
    floor_pct: Option<u64>,
    /// Portable elastic ceiling fraction in percent (`1..=100`, default `88`).
    #[arg(long)]
    ceiling_pct: Option<u64>,
    /// Portable per-co-tenant-slot demand fraction in percent (`0..=100`, default `12`).
    #[arg(long)]
    co_tenant_slot_pct: Option<u64>,
    /// Optional observed active co-tenant implementer slot count override.
    #[arg(long)]
    co_tenant_slots: Option<usize>,
    /// Optional explicit measured co-tenant CPU demand in cores.
    #[arg(long)]
    co_tenant_cores: Option<usize>,
    /// Optional slot coordination directory to inspect for active co-tenant
    /// slots (`<dir>/slots/slot-*/owner`).
    #[arg(long)]
    slot_run_dir: Option<std::path::PathBuf>,
    /// Print a human-readable, secret-free diagnostic breakdown of host
    /// capacity, isolation, budget, tracked build environment variables,
    /// resolved linker / `mold` version, fingerprint inputs/exclusions,
    /// and shared `quiet share` lock status (`H1`, spec #4334, #4338).
    #[arg(long)]
    explain: bool,
    /// Internal test seam: override Linux cgroup v2 mount root.
    #[arg(long, hide = true)]
    cgroup_root: Option<std::path::PathBuf>,
    /// Internal test seam: override `/proc/self/cgroup` path.
    #[arg(long, hide = true)]
    proc_cgroup: Option<std::path::PathBuf>,
}

/// What `xtask gate plan` takes.
#[derive(clap::Args)]
pub(crate) struct PlanArguments {
    /// The folder of the gate's records.
    #[arg(long)]
    records: std::path::PathBuf,
    /// The host's gate key, which signs every record line; defaults to the
    /// host's key outside every worktree.
    #[arg(long)]
    key: Option<std::path::PathBuf>,
    /// Reuses nothing: every step runs in full, and is recorded.
    #[arg(long)]
    full: bool,
    /// Writes nothing: prints the plan only.
    #[arg(long)]
    dry_run: bool,
    /// Plans against an assumed full green run on this commit, an
    /// ancestor, instead of the records (with `--dry-run`): what a run
    /// would rerun after a green gate there.
    #[arg(long, requires = "dry_run")]
    assume_green: Option<String>,
    /// Now, in seconds since the Unix epoch (`date +%s`): a result older
    /// than a day is not reused.
    #[arg(long)]
    now: u64,
    /// The Cargo target folder whose dep-info shows what each crate
    /// read; Cargo's own by default.
    #[arg(long)]
    target_dir: Option<std::path::PathBuf>,
    /// The variables of the run's environment that change what runs or
    /// how (`CI`, `GOODFETCH_*`, `NEXTEST_*`, `CARGO_*`…), as
    /// `NAME=value` lines: part of the host fingerprint, so a result
    /// counts only for a run in the same environment.
    #[arg(long, default_value = "")]
    environment: String,
    /// Lint's zizmor audits online: the run's environment holds a GitHub
    /// token it reads (`GH_TOKEN`, `GITHUB_TOKEN` or
    /// `ZIZMOR_GITHUB_TOKEN`), so a green lint is not reused.
    #[arg(long)]
    zizmor_online: bool,
    /// The form of `just pre-merge` the run follows: a step another one's
    /// units cover is covered only where the form runs that one.
    #[arg(long, value_enum, default_value = "all")]
    form: steps::Form,
    /// The layer that plans: `hosted` for a job of the hosted tier, which
    /// fingerprints its host by the CI image and the repository, and plans
    /// only the hosted-owned steps.
    #[arg(long, value_enum, default_value = "merge")]
    layer: Layer,
    /// The folder of the hosted runs' records that `ci/hosted-records.sh`
    /// downloaded, whose units count for the hosted-owned steps of a head
    /// they ran on or descend to, when they name `head_repository` and the
    /// CI image the head's tree pins.
    #[arg(long, requires = "head_repository")]
    hosted_records: Option<std::path::PathBuf>,
    /// `<owner>/<name>`: the repository whose own pull requests' hosted runs
    /// count, the pull request's head repository in a hosted job; lint's
    /// quarantine check reads the issues of `repository`, the base's.
    #[arg(long, default_value = "")]
    head_repository: String,
    /// The hosted runner's image version, which a hosted job's fingerprint
    /// names.
    #[arg(long, default_value = "")]
    runner_image: String,
    /// Where lint's quarantine check reads its quarantined tests' issues.
    #[command(flatten)]
    github: github::Arguments,
}

pub(super) fn resolve_key(
    environment: &Environment,
    explicit: Option<&Path>,
    create: bool,
) -> Result<runs::Key> {
    let path = match explicit {
        Some(path) => environment.path(path),
        None => runs::Key::default_path()?,
    };
    if create {
        runs::Key::load_or_create(&path)
    } else {
        runs::Key::load(&path)
    }
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    match command {
        Command::Steps { form } => {
            let version = crate::product_version::read(root)
                .unwrap_or_else(|_| steps::PRE_RELEASE_ZERO.to_owned());
            output::line(steps::render_for_version(form, &version).trim_end());
        }
        Command::Run(arguments) => return dag_exec::run(&arguments, environment),
        Command::Plan(arguments) => plan_run(environment, &arguments)?,
        Command::Record(arguments) => record::run(arguments, environment)?,
        Command::Close(arguments) => record::close(&arguments, environment)?,
        Command::Verify {
            records,
            key,
            head,
            form,
            now,
            docs_build_dir,
            host_tag,
            observe_t2,
            allow_observe_t2_waived,
        } => {
            return run_verify(
                environment,
                &records,
                key.as_deref(),
                &head,
                form,
                now,
                docs_build_dir.as_deref(),
                host_tag.as_deref(),
                allow_observe_t2_waived || observe_t2,
            );
        }
        Command::Compare {
            records,
            runs,
            key,
            full,
            since,
            host_tag,
        } => {
            let records = environment.path(&records);
            let runs = runs.map_or_else(|| records.clone(), |runs| environment.path(&runs));
            let key = resolve_key(environment, key.as_deref(), false)?;
            let (s, h) = (since.as_deref(), host_tag.as_deref());
            return compare::compare(root, &records, &runs, &key, &full, s, h);
        }
        Command::Duplicates {
            records,
            key,
            hosted_records,
        } => {
            let hosted = hosted_records.map(|folder| environment.path(&folder));
            let key = resolve_key(environment, key.as_deref(), true)?;
            return duplicates::check(&environment.path(&records), hosted.as_deref(), &key);
        }
        Command::Shards(arguments) => return shards::run(&arguments, environment),
        Command::Quick { command } => return quick_runs::run(command, environment),
        Command::HostCheck(arguments) => run_host_check(root, environment, arguments)?,
        Command::CircuitBreaker(arguments) => {
            return circuit_breaker::run(&arguments, environment);
        }
        Command::EvaluateRatchet {
            junit,
            evidence_dirs,
            observe_t2,
            exit_status,
            non_test_failure,
            inventory_fault,
        } => {
            return run_evaluate_ratchet(
                environment,
                &junit,
                &evidence_dirs,
                observe_t2,
                exit_status,
                non_test_failure,
                inventory_fault,
            );
        }
        Command::ValidateEvidence { dir } => {
            crate::junit::manifest::validate_dir(&environment.path(&dir))?;
        }
        Command::Inventory(arguments) => {
            return Ok(inventory::run(&arguments, environment));
        }
        Command::T3 { command } => return t3::run(command, environment),
        Command::PhaseCheckpoint { command } => return phase_checkpoint::run(command, environment),
        Command::DocsAxe { command } => run_docs_axe(command, environment)?,
        Command::TargetPool { command } => return target_pool::run(command, environment),
        Command::CacheGc(arguments) => return subblock_cache::run_gc(&arguments, environment),
        Command::Journal { command } => return journal::run(command, environment),
        Command::NextestLpt(arguments) => return nextest_plan::run_lpt(&arguments, environment),
        Command::UnreferencedSnapshots(arguments) => {
            return nextest_plan::run_unreferenced_snapshots(&arguments, environment);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch forwards verify flags to verdict::verify"
)]
fn run_verify(
    environment: &Environment,
    records: &Path,
    key: Option<&Path>,
    head: &str,
    form: steps::Form,
    now: Option<u64>,
    docs_build_dir: Option<&Path>,
    host_tag: Option<&str>,
    allow_observe_t2_waived: bool,
) -> Result<ExitCode> {
    let key = resolve_key(environment, key, false)?;
    let now = now.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(u64::MAX, |since| since.as_secs())
    });
    let build_dir = docs_build_dir.map_or_else(
        || environment.root.join(docs_axe::DEFAULT_BUILD_DIR),
        |path| environment.path(path),
    );
    verdict::verify(
        environment,
        &environment.path(records),
        &key,
        head,
        form,
        now,
        &build_dir,
        host_tag,
        allow_observe_t2_waived,
    )
}

fn run_docs_axe(command: DocsAxeCommand, environment: &Environment) -> Result<()> {
    match command {
        DocsAxeCommand::Key { build_dir } => {
            let build_dir = resolve_docs_build_dir(environment, build_dir.as_deref());
            let content_key = docs_axe::compute_content_key(&environment.root, &build_dir)?;
            let seed = docs_axe::sweep_seed(&content_key)?;
            output::line(&format!("content_key={content_key}\nseed={seed}"));
            Ok(())
        }
        DocsAxeCommand::Lookup {
            records,
            key,
            head,
            host_tag,
            form,
            layer,
            now,
            build_dir,
            environment: env_vars,
            full,
            observe_t2,
            waived,
            t3_mode,
            write_missing_pages,
        } => {
            let policy = docs_axe::CachePolicy::from_flags(
                form,
                layer,
                (full, t3_mode),
                (observe_t2, waived),
                docs_axe::has_quarantined_docs_axe(&environment.root)?,
            );
            run_docs_axe_lookup(
                environment,
                &records,
                key.as_deref(),
                head.as_deref(),
                host_tag.as_deref(),
                build_dir.as_deref(),
                write_missing_pages.as_deref(),
                &env_vars,
                now,
                policy,
            )
        }
        DocsAxeCommand::Record {
            records,
            key,
            head,
            host_tag,
            by,
            now,
            junit,
            build_dir,
            environment: env_vars,
            observe_t2,
            waived,
            pages_file,
        } => {
            let policy = docs_axe::CachePolicy::from_flags(
                steps::Form::T2,
                by,
                (false, false),
                (observe_t2, waived),
                docs_axe::has_quarantined_docs_axe(&environment.root)?,
            );
            run_docs_axe_record(
                environment,
                &DocsAxeRecordInput {
                    records: &records,
                    key: key.as_deref(),
                    build_dir: build_dir.as_deref(),
                    pages_file: pages_file.as_deref(),
                    head: &head,
                    host_tag: host_tag.as_deref(),
                    by,
                    now,
                    env_vars: &env_vars,
                    junit: &junit,
                    policy,
                },
            )
        }
    }
}

fn resolve_docs_build_dir(
    environment: &Environment,
    build_dir: Option<&Path>,
) -> std::path::PathBuf {
    build_dir.map_or_else(
        || environment.root.join(docs_axe::DEFAULT_BUILD_DIR),
        |path| environment.path(path),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI lookup unpacks records, key, head, host tag, build dir, missing pages path, env vars, timestamp, and policy"
)]
fn run_docs_axe_lookup(
    environment: &Environment,
    records: &Path,
    key: Option<&Path>,
    head: Option<&str>,
    host_tag: Option<&str>,
    build_dir: Option<&Path>,
    write_missing_pages: Option<&Path>,
    env_vars: &str,
    now: u64,
    policy: docs_axe::CachePolicy,
) -> Result<()> {
    let root = environment.root.as_path();
    let records = environment.path(records);
    let build_dir = resolve_docs_build_dir(environment, build_dir);
    let key = resolve_key(environment, key, true)?;
    let host = if let Some(head) = head.filter(|head| *head != NO_HEAD) {
        let id = runs::resolve_key(&records, head, host_tag)?;
        runs::read_keyed(&records, &id, &key)?.host
    } else {
        let worktree = host::worktree(root)?;
        let variables = host::step_variables(env_vars, &worktree);
        host::host_fingerprint(root, &environment.cargo, &variables)
    };
    let sweep = docs_axe::plan_page_sweep(root, &build_dir, &records, &key, &host, now, policy)?;
    if let Some(target_path) = write_missing_pages {
        docs_axe::write_pages_file(&environment.path(target_path), &sweep.missing)?;
    }
    let total_pages = sweep.page_keys.len();
    let reused_pages = sweep.reused.len();
    let missing_pages = sweep.missing.len();
    if let Some((origin, tree, at, by, coverage_mode)) = sweep.full_hit_metadata() {
        output::line(&format!(
            "content_key={}\nseed={}\nhit=true\ncoverage_mode={coverage_mode}\ntotal_pages={total_pages}\nreused_pages={reused_pages}\nmissing_pages={missing_pages}\norigin={origin}\ntree={tree}\nat={at}\nby={}\nreason={}",
            sweep.content_key,
            sweep.seed,
            by.name(),
            sweep.reason
        ));
    } else {
        output::line(&format!(
            "content_key={}\nseed={}\nhit=false\ntotal_pages={total_pages}\nreused_pages={reused_pages}\nmissing_pages={missing_pages}\nreason={}",
            sweep.content_key, sweep.seed, sweep.reason
        ));
    }
    Ok(())
}

struct DocsAxeRecordInput<'a> {
    records: &'a Path,
    key: Option<&'a Path>,
    build_dir: Option<&'a Path>,
    pages_file: Option<&'a Path>,
    head: &'a str,
    host_tag: Option<&'a str>,
    by: Layer,
    now: u64,
    env_vars: &'a str,
    junit: &'a [std::path::PathBuf],
    policy: docs_axe::CachePolicy,
}

fn run_docs_axe_record(environment: &Environment, input: &DocsAxeRecordInput<'_>) -> Result<()> {
    let DocsAxeRecordInput {
        records,
        key,
        build_dir,
        pages_file,
        head,
        host_tag,
        by,
        now,
        env_vars,
        junit,
        policy,
    } = *input;
    let root = environment.root.as_path();
    let records = environment.path(records);
    let build_dir = resolve_docs_build_dir(environment, build_dir);
    policy.check_recordable()?;
    let resolved_junit: Vec<std::path::PathBuf> =
        junit.iter().map(|path| environment.path(path)).collect();
    let resolved_pages = pages_file.map(|file| environment.path(file));
    let key = resolve_key(environment, key, true)?;
    let head = git::commit(root, head)?;
    let tree = git::line(
        root,
        &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
    )?;
    let host = if let Ok(id) = runs::resolve_key(&records, &head, host_tag)
        && let Ok(run) = runs::read_keyed(&records, &id, &key)
    {
        run.host
    } else {
        let worktree = host::worktree(root)?;
        let variables = host::step_variables(env_vars, &worktree);
        host::host_fingerprint(root, &environment.cargo, &variables)
    };
    let sweep = docs_axe::record_sweep(&docs_axe::SweepRecordInput {
        root,
        records: &records,
        build_dir: &build_dir,
        key: &key,
        host: &host,
        origin: &head,
        tree: &tree,
        at: now,
        by,
        expected_content_key: None,
        pages_file: resolved_pages.as_deref(),
        junit: &resolved_junit,
    })?;
    output::line(&format!(
        "content_key={}\nrecorded_pages={}\nrecorded=true",
        sweep.content_key, sweep.recorded_pages
    ));
    Ok(())
}

fn run_evaluate_ratchet(
    environment: &Environment,
    junit: &[std::path::PathBuf],
    evidence_dirs: &[std::path::PathBuf],
    observe_t2: bool,
    exit_status: i32,
    non_test_failure: bool,
    inventory_fault: bool,
) -> Result<ExitCode> {
    let paths: Vec<std::path::PathBuf> = junit.iter().map(|path| environment.path(path)).collect();
    let mut runner_runs = Vec::new();
    let mut has_non_test_failure = non_test_failure;
    for dir in evidence_dirs {
        let resolved_dir = environment.path(dir);
        let manifest = crate::junit::manifest::read_manifest(&resolved_dir)?;
        if !manifest.non_test_failures.is_empty() {
            has_non_test_failure = true;
        }
        for runner in &manifest.runners {
            let junit_files = runner
                .junit_paths
                .iter()
                .map(|rel| resolved_dir.join(rel))
                .collect();
            runner_runs.push(verdict::RunnerRun {
                runner: runner.runner.clone(),
                exit_status: runner.exit_status,
                junit_files,
            });
        }
    }
    verdict::evaluate_ratchet(
        environment.root.as_path(),
        &runner_runs,
        &paths,
        observe_t2,
        exit_status,
        has_non_test_failure,
        inventory_fault,
    )
}

/// Collects `.xml` files from explicit file or directory paths (recursively),
/// returning a deterministically sorted, deduplicated list.
pub(super) fn collect_xml_files(inputs: &[std::path::PathBuf]) -> Result<Vec<std::path::PathBuf>> {
    fn walk(path: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        if path.is_file() {
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
            {
                out.push(path.to_path_buf());
            }
            return Ok(());
        }
        if path.is_dir() {
            for entry in std::fs::read_dir(path)
                .with_context(|| format!("reading JUnit directory {}", path.display()))?
            {
                let entry = entry?;
                walk(&entry.path(), out)?;
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    for path in inputs {
        walk(path, &mut files)?;
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn run_host_check(
    root: &Path,
    environment: &Environment,
    arguments: HostCheckArguments,
) -> Result<()> {
    let defaults = budget::ElasticPolicy::default();
    let elastic = budget::ElasticPolicy {
        reserve: arguments.reserve_pct.unwrap_or(defaults.reserve),
        floor: arguments.floor_pct.unwrap_or(defaults.floor),
        ceiling: arguments.ceiling_pct.unwrap_or(defaults.ceiling),
        co_tenant_slot: arguments
            .co_tenant_slot_pct
            .unwrap_or(defaults.co_tenant_slot),
    };
    let resolved_slot_dir = arguments
        .slot_run_dir
        .as_deref()
        .map(|path| environment.path(path))
        .or_else(|| budget::resolve_slot_run_dir(root, None));
    let active_slots = arguments.co_tenant_slots.unwrap_or_else(|| {
        resolved_slot_dir
            .as_deref()
            .map_or(0, budget::detect_co_tenant_slots)
    });
    let overrides = budget::BudgetOverrides {
        cores: arguments.cores,
        cpus_spec: arguments.cpus,
        memory_high_gib: arguments.memory_high_gib,
        elastic,
        co_tenant: budget::CoTenantDemand {
            active_slots,
            explicit_cores: arguments.co_tenant_cores,
        },
    };
    overrides.validate()?;
    let env_override = std::env::var_os(crate::quiet_host::QUIET_SHARE_LOCK_ENV);
    let git_common = git::line(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .map(std::path::PathBuf::from);
    let lock_path = resolve_host_check_lock_path(
        root,
        arguments.quiet_share_lock.as_deref(),
        env_override.as_deref(),
        git_common.as_deref(),
    );
    let capacity = budget::detect_host_capacity_with_paths(
        arguments.cgroup_root.as_deref(),
        arguments.proc_cgroup.as_deref(),
    );
    let budget = budget::compute_budget_for_profile(&capacity, arguments.profile, overrides);
    if arguments.explain {
        let lock_status = host::probe_quiet_share_lock(&lock_path, arguments.lock_held);
        let mold_version = host::probe_mold_version(root);
        output::line(&host::render_host_explain(
            &capacity,
            &budget,
            &environment.tracked_build_env,
            mold_version.as_deref(),
            &lock_status,
        ));
    } else {
        if !arguments.lock_held {
            host::check_quiet_share_lock(&lock_path)?;
        }
        output::line(&budget::render_budget(&budget));
    }
    Ok(())
}

fn resolve_host_check_lock_path(
    root: &Path,
    explicit: Option<&Path>,
    env_override: Option<&std::ffi::OsStr>,
    git_common_dir: Option<&Path>,
) -> std::path::PathBuf {
    let fallback = Path::new("target");
    let resolved =
        crate::quiet_host::resolve_lock_path(explicit, env_override, git_common_dir, fallback);
    if resolved.is_absolute() {
        resolved
    } else {
        root.join(resolved)
    }
}

fn plan_run(environment: &Environment, options: &PlanArguments) -> Result<()> {
    let root = environment.root.as_path();
    let records = environment.path(&options.records);
    let records = records.as_path();
    let head = git::commit(root, "HEAD")?;
    let tree = git::line(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let image = host::ci_image(root, &tree).unwrap_or_default();
    let host_details = plan_host(environment, options, &image)?;
    let host = host_details.fingerprint.clone();
    let record_key = runs::RecordKey::for_host(&head, &host);
    let plan_file = runs::plan_file_for(records, &record_key);
    let dirty = !git::line(root, &["status", "--porcelain"])?.is_empty();
    if dirty && !options.dry_run {
        return plan_dirty(&plan_file, options.form);
    }

    let base = plan_base(root, options.layer, &head)?;
    let members_read = WorkspaceMembers::read(&environment.cargo, root)?;
    let unowned = evidence::unowned_tests(root, &members_read)?;
    let (members, shuffled) = head_members(&members_read, &unowned);
    let release_differs = release::differing(options.layer, root, &members_read, &shuffled)?;
    let docs_selected = change_selects_docs(root, &members_read, &base, &head)?;
    let lint = lint_reads(environment, options);
    let lint_holds = || lint.hold();
    let gated = Head {
        base: &base,
        members: &members,
        shuffled: &shuffled,
        tree: &tree,
        host: &host,
        now: options.now,
        lint: LintReads::new(&lint_holds),
        form: options.form,
        layer: options.layer,
        pin: Pin {
            image: &image,
            repository: &options.head_repository,
        },
        release_differs: &release_differs,
        change_selects_docs: docs_selected,
    };
    let key = resolve_key(environment, options.key.as_deref(), true)?;
    let hosted = hosted_records_for_plan(environment, options, &head)?;
    let earlier = earlier::previous(
        root,
        records,
        &head,
        &gated,
        &key,
        options.full,
        options.assume_green.as_deref(),
    )?;
    let host_diffs = collect_host_diffs(records, &host_details, &earlier.chain);
    let evaluated = evaluate_gate_plan(
        environment,
        options,
        &members_read,
        &head,
        &gated,
        PlanHistory {
            earlier: &earlier,
            hosted: &hosted,
            host_diffs: &host_diffs,
        },
    )?;
    let perf_base = earlier::perf_base(root, records, &head, &base, &key)?;
    let run_meta = PlanRecordMeta::new(root, head, base, tree, options);
    emit_and_write_plan(
        records,
        &run_meta,
        &host_details,
        &earlier,
        &hosted,
        &members,
        &unowned,
        &evaluated.planned,
        &perf_base,
        &evaluated.beyond,
        options.dry_run,
        &key,
    )?;
    if !options.dry_run {
        write_shadow_plan(
            ShadowPlanWorkspace {
                root,
                cargo: &environment.cargo,
                target: &evaluated.target,
                workspace: &members_read,
            },
            records,
            &record_key,
            &run_meta,
            &host_details,
            ShadowPlanMembers {
                members: &members,
                shuffled: &shuffled,
                unowned: &unowned,
            },
            evaluated.rust_inputs,
        );
    }
    Ok(())
}

struct EvaluatedPlan {
    planned: Vec<Planned>,
    target: std::path::PathBuf,
    beyond: Vec<String>,
    rust_inputs: Option<RustInputs>,
}

#[derive(Clone, Copy)]
struct PlanHistory<'a> {
    earlier: &'a Previous,
    hosted: &'a [GateRun],
    host_diffs: &'a BTreeMap<String, Vec<String>>,
}

fn collect_host_diffs(
    records: &Path,
    current_host: &host::HostFingerprint,
    chain: &[plan::LocalAncestor],
) -> BTreeMap<String, Vec<String>> {
    let mut diffs = BTreeMap::new();
    for entry in chain {
        if let plan::LocalAncestor::Record(run) = entry
            && run.host != current_host.fingerprint
            && !diffs.contains_key(&run.host)
            && let Some(other_inputs) = runs::read_host_inputs(records, &run.host)
        {
            let differing = host::diff_inputs(&other_inputs, &current_host.inputs);
            diffs.insert(run.host.clone(), differing);
        }
    }
    diffs
}

fn evaluate_gate_plan(
    environment: &Environment,
    options: &PlanArguments,
    members_read: &WorkspaceMembers,
    head: &str,
    gated: &Head<'_>,
    history: PlanHistory<'_>,
) -> Result<EvaluatedPlan> {
    let PlanHistory {
        earlier,
        hosted,
        host_diffs,
    } = history;
    let target = plan_target_dir(environment, options)?;
    let reader = Reader {
        root: environment.root.as_path(),
        cargo: &environment.cargo,
        members: members_read,
        head,
        target: &target,
    };
    let of_tree = (gated.layer == Layer::Release).then_some(gated.tree);
    let touched_result =
        reader.touched_by_origin(earlier.reachable_runs().chain(hosted), of_tree)?;
    let plan_earlier = plan::Earlier {
        previous: &earlier.chain,
        no_previous: &earlier.why_none,
        hosted,
        host_diffs: Some(host_diffs),
    };
    let mut planned = plan::plan(gated, &plan_earlier, &touched_result.touched);
    attach_compile_scopes(
        &mut planned,
        &CompileScopePlan {
            head_commit: head,
            gated,
            earlier: &plan_earlier,
            touched: &touched_result,
        },
        &CompileScopeWorkspace {
            members: members_read,
            cargo: &environment.cargo,
            root: environment.root.as_path(),
        },
    );
    Ok(EvaluatedPlan {
        planned,
        target,
        beyond: touched_result.beyond,
        rust_inputs: touched_result.rust_inputs,
    })
}

impl PlanRecordMeta {
    fn new(root: &Path, head: String, base: String, tree: String, options: &PlanArguments) -> Self {
        let product_version = crate::product_version::read(root)
            .unwrap_or_else(|_| steps::PRE_RELEASE_ZERO.to_owned());
        Self {
            head,
            base,
            tree,
            now: options.now,
            layer: options.layer,
            form: options.form,
            product_version,
        }
    }
}

#[derive(Clone, Copy)]
struct ShadowPlanWorkspace<'a> {
    root: &'a Path,
    cargo: &'a OsStr,
    target: &'a Path,
    workspace: &'a WorkspaceMembers,
}

#[derive(Clone, Copy)]
struct ShadowPlanMembers<'a> {
    members: &'a BTreeSet<String>,
    shuffled: &'a BTreeSet<String>,
    unowned: &'a [String],
}

fn write_shadow_plan(
    ws: ShadowPlanWorkspace<'_>,
    records: &Path,
    record_key: &runs::RecordKey,
    meta: &PlanRecordMeta,
    host_details: &host::HostFingerprint,
    plan_members: ShadowPlanMembers<'_>,
    cached_rust: Option<RustInputs>,
) {
    let ShadowPlanWorkspace {
        root,
        cargo,
        target,
        workspace,
    } = ws;
    let ShadowPlanMembers {
        members,
        shuffled,
        unowned,
    } = plan_members;
    let rust_inputs = cached_rust.or_else(|| {
        target
            .is_dir()
            .then(|| evidence::rust_inputs(root, cargo, target, workspace).ok())
            .flatten()
    });
    shadow::write_plan_keys_best_effort(
        records,
        record_key,
        &shadow::PlanShadowContext {
            root,
            head: &meta.head,
            tree: &meta.tree,
            base: &meta.base,
            form: meta.form,
            layer: meta.layer,
            host_fingerprint: &host_details.fingerprint,
            host_inputs: &host_details.inputs,
            workspace,
            members,
            shuffled,
            unowned,
            rust_inputs: rust_inputs.as_ref(),
        },
    );
}

/// Metadata identifying the planned run for emitting `not-run` ledger rows.
struct PlanRecordMeta {
    head: String,
    base: String,
    tree: String,
    now: u64,
    layer: Layer,
    form: steps::Form,
    product_version: String,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper factoring out plan output rendering and persistence"
)]
fn emit_and_write_plan(
    records: &Path,
    meta: &PlanRecordMeta,
    host_details: &host::HostFingerprint,
    earlier: &Previous,
    hosted: &[GateRun],
    members: &BTreeSet<String>,
    unowned: &[String],
    planned: &[Planned],
    perf_base: &PerfBase,
    beyond: &[String],
    dry_run: bool,
    key: &runs::Key,
) -> Result<()> {
    let previous_head = earlier.nearest_record().map(|record| record.head.as_str());
    let record_key = runs::RecordKey::for_host(&meta.head, &host_details.fingerprint);
    let mut machine = render(
        previous_head,
        perf_base.last_green_perf(),
        &meta.head,
        members,
        unowned,
        planned,
    );
    if let Some(tag) = &record_key.host_tag {
        let _ = writeln!(machine, "host.tag={tag}");
    }
    let _ = writeln!(machine, "earned.file={}.earned", record_key.stem());
    output::error(&plan_log(
        records,
        host_details,
        earlier,
        hosted,
        planned,
        perf_base,
        beyond,
    ));
    output::line(machine.trim_end());
    if dry_run {
        return Ok(());
    }
    let prior = read_same_head_prior(records, &record_key, key);
    let carried_run = carried(
        meta,
        members,
        host_details.fingerprint.clone(),
        planned,
        &prior,
    );
    write(
        records,
        &record_key,
        &carried_run,
        &host_details.inputs,
        &machine,
        key,
    )
}

fn lint_reads<'a>(environment: &'a Environment, options: &'a PlanArguments) -> lint::Reads<'a> {
    lint::Reads {
        root: environment.root.as_path(),
        now: options.now,
        zizmor_online: options.zizmor_online,
        github: &options.github,
        token: environment.token(),
    }
}

fn hosted_records_for_plan(
    environment: &Environment,
    options: &PlanArguments,
    head: &str,
) -> Result<Vec<GateRun>> {
    match &options.hosted_records {
        Some(folder) if !options.full => {
            earlier::hosted(&environment.root, &environment.path(folder), head)
        }
        _ => Ok(Vec::new()),
    }
}

fn plan_target_dir(
    environment: &Environment,
    options: &PlanArguments,
) -> Result<std::path::PathBuf> {
    options.target_dir.as_ref().map_or_else(
        || metadata::target_directory(&environment.cargo, &environment.root),
        |folder| Ok(environment.path(folder)),
    )
}

/// The commit the head's change starts from: its merge base with `main`, or
/// on the layer `release` the head itself, since the Release suite tests a
/// commit of `main` on its own, with no change to compare and no
/// `origin/main` in its checkout.
pub(super) fn plan_base(root: &Path, layer: Layer, head: &str) -> Result<String> {
    if layer == Layer::Release {
        return Ok(head.to_owned());
    }
    let base = git::line(root, &["merge-base", BASE_BRANCH, head])?;
    Ok(git::commit(root, &base)?)
}

/// Whether the change from `base` to `head` selects `Job::Docs` (`N5`, spec
/// `#4339` / `#4344`): determines whether `Form::Docs` and `Form::Quick` run
/// docs-site build, offline links, incremental `N4` axe, and changed
/// `docs-samples`, or take the non-site Markdown fast path.
pub(super) fn change_selects_docs(
    root: &Path,
    members: &WorkspaceMembers,
    base: &str,
    head: &str,
) -> Result<bool> {
    if base == head {
        return Ok(false);
    }
    let range = Range::Commits {
        base: base.to_owned(),
        head: head.to_owned(),
    };
    let paths = affected::changed_paths(root, &range)?;
    Ok(members.select(&paths).selects(Job::Docs))
}

/// The fingerprint the plan's records carry and its per-input digest table:
/// the hosted one on the hosted layer, else the gate host's (`M3`, #4319).
fn plan_host(
    environment: &Environment,
    options: &PlanArguments,
    image: &str,
) -> Result<host::HostFingerprint> {
    let worktree = host::worktree(&environment.root)?;
    let variables = host::step_variables(&options.environment, &worktree);
    Ok(if options.layer == Layer::Hosted {
        let fingerprint = plan::hosted_fingerprint(
            image,
            &options.head_repository,
            &options.runner_image,
            &host::variables_digest(&variables),
        );
        host::hosted_fingerprint_details(
            fingerprint,
            image,
            &options.head_repository,
            &options.runner_image,
            &variables,
        )
    } else {
        host::host_fingerprint_details(&environment.root, &environment.cargo, &variables)
    })
}

enum SameHeadPrior {
    None,
    Unreadable,
    Existing(GateRun),
}

fn read_same_head_prior(
    records: &Path,
    record_key: &runs::RecordKey,
    key: &runs::Key,
) -> SameHeadPrior {
    if !runs::file_for(records, record_key).exists() {
        return SameHeadPrior::None;
    }
    match runs::read_keyed(records, record_key, key) {
        Ok(run) => SameHeadPrior::Existing(run),
        Err(_) => SameHeadPrior::Unreadable,
    }
}

fn omitted_unit_outcome(prior: &SameHeadPrior, key: &str, not_run: &Outcome) -> Option<Outcome> {
    match prior {
        SameHeadPrior::None => Some(not_run.clone()),
        SameHeadPrior::Unreadable => None,
        SameHeadPrior::Existing(prev) => match prev.units.get(key) {
            Some(o) => match o.status {
                Status::Fail | Status::Waived => Some(o.clone()),
                Status::Pass | Status::NotRun => prev.closed.then(|| not_run.clone()),
            },
            None => None,
        },
    }
}

/// The initial run the plan writes: the units it carries from earlier runs,
/// explicit `not-run` rows for units intentionally omitted by this form or
/// plan (`R3`, owner decision `P19`), and the evidence they earned. The run
/// starts unclosed (`closed: false`) until `xtask gate close` appends the
/// signed run-closed marker at normal conclusion.
fn carried(
    meta: &PlanRecordMeta,
    members: &BTreeSet<String>,
    host: String,
    planned: &[Planned],
    prior: &SameHeadPrior,
) -> GateRun {
    let mut units: BTreeMap<String, Outcome> = planned
        .iter()
        .flat_map(|planned| planned.carried.clone())
        .collect();
    let not_run = Outcome {
        status: Status::NotRun,
        origin: meta.head.clone(),
        tree: meta.tree.clone(),
        at: meta.now,
        by: meta.layer,
        earned_on: None,
        content_key: None,
        scoped_from: None,
    };
    for Planned { step, action, .. } in planned {
        let runs_in_form = steps::runs_in_version(*step, meta.form, &meta.product_version);
        let omitted_by_action = matches!(
            action,
            Action::Covered { .. } | Action::Left { .. } | Action::NotReached { .. }
        );
        if step.per_member() {
            for member in members {
                let key = unit(*step, Some(member));
                if units.contains_key(&key) {
                    continue;
                }
                let omitted_member = (!runs_in_form && !matches!(action, Action::Red { .. }))
                    || omitted_by_action
                    || matches!(action, Action::Part { members: to_run, .. } if !to_run.contains(member));
                if omitted_member && let Some(outcome) = omitted_unit_outcome(prior, &key, &not_run)
                {
                    units.insert(key, outcome);
                }
            }
        } else {
            let key = unit(*step, None);
            if !units.contains_key(&key)
                && ((!runs_in_form && !matches!(action, Action::Red { .. })) || omitted_by_action)
                && let Some(outcome) = omitted_unit_outcome(prior, &key, &not_run)
            {
                units.insert(key, outcome);
            }
        }
    }
    GateRun {
        head: meta.head.clone(),
        base: meta.base.clone(),
        host,
        units,
        earned: planned
            .iter()
            .flat_map(|planned| planned.earned.clone())
            .collect(),
        closed: false,
    }
}

/// Formats the differing input key explanation between a prior host
/// fingerprint and the current host's digest table, degrading gracefully when
/// the prior record lacks a stored digest table (`M3`, #4319).
fn describe_host_diff(
    records: &Path,
    other_host: &str,
    current_inputs: &[host::FingerprintInput],
) -> String {
    match runs::read_host_inputs(records, other_host) {
        Some(other_inputs) => {
            let differing = host::diff_inputs(&other_inputs, current_inputs);
            if differing.is_empty() {
                " Differing host inputs: (none; digest table order/format changed).".to_owned()
            } else {
                format!(" Differing host inputs: {}.", differing.join(", "))
            }
        }
        None => String::new(),
    }
}

/// The plan's log: each record passed over for another host fingerprint,
/// the plan in words, the stress run's base, and the members the evidence
/// reaches beyond `xtask affected`'s selection.
fn plan_log(
    records: &Path,
    current_host: &host::HostFingerprint,
    previous: &Previous,
    hosted: &[GateRun],
    planned: &[Planned],
    perf_base: &PerfBase,
    beyond: &[String],
) -> String {
    let mut log = String::new();
    for run in hosted {
        let _ = writeln!(
            log,
            "Gate (ADR 0135): a hosted run's record on {} ({}) is read: its green units count for the hosted-owned steps under its CI image and repository.",
            short(&run.head),
            run.host
        );
    }
    for other in &previous.other_hosts {
        let diff = describe_host_diff(records, &other.host, &current_host.inputs);
        let _ = writeln!(
            log,
            "Gate (ADR 0135): the record {} (by {}) is of another host fingerprint, so its results cannot be reused: it is passed over.{diff}",
            runs::file_for(records, &other.key).display(),
            layer_names(&other.layers)
        );
    }
    if let Some(prev) = previous.nearest_record()
        && prev.host != current_host.fingerprint
    {
        let diff = describe_host_diff(records, &prev.host, &current_host.inputs);
        let prev_path = previous.nearest_key.as_ref().map_or_else(
            || runs::file_for(records, &runs::RecordKey::for_host(&prev.head, &prev.host)),
            |rk| runs::file_for(records, rk),
        );
        let _ = writeln!(
            log,
            "Gate (ADR 0135): the nearest record {} has another host fingerprint.{diff}",
            prev_path.display(),
        );
    }
    if previous.chain.len() > 1 {
        let chain_summary: Vec<String> = previous
            .chain
            .iter()
            .map(|entry| match entry {
                plan::LocalAncestor::Record(run) => format!(
                    "{} ({})",
                    short(&run.head),
                    if run.closed { "closed" } else { "unclosed" }
                ),
                plan::LocalAncestor::Unreadable { head, .. } => {
                    format!("{} (unreadable)", short(head))
                }
            })
            .collect();
        let _ = writeln!(
            log,
            "Gate (ADR 0135, P19): per-unit ancestor chain (nearest to oldest): {}.",
            chain_summary.join(" -> ")
        );
    }
    let record = previous.nearest_record().map(|record| {
        let path = previous.nearest_key.as_ref().map_or_else(
            || {
                runs::file_for(
                    records,
                    &runs::RecordKey::for_host(&record.head, &record.host),
                )
            },
            |rk| runs::file_for(records, rk),
        );
        (record.head.as_str(), path)
    });
    log.push_str(&describe(
        record.as_ref().map(|(head, file)| (*head, file.as_path())),
        planned,
    ));
    log.push_str(&describe_perf_base(perf_base));
    if !beyond.is_empty() {
        log.push_str(
            "Evidence reaches these members, which `xtask affected` does not select (they rerun):\n",
        );
        log.push_str(&beyond.join("\n"));
        log.push('\n');
    }
    log
}

/// The layers' names, joined by commas.
fn layer_names(layers: &[Layer]) -> String {
    layers
        .iter()
        .map(|layer| layer.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The plan of a run on a working tree with uncommitted changes: nothing
/// it gives holds for HEAD, so every step runs in full, nothing is
/// recorded, and an earlier plan for HEAD is dropped.
fn plan_dirty(plan_file: &Path, form: steps::Form) -> Result<()> {
    if plan_file.exists() {
        std::fs::remove_file(plan_file)
            .with_context(|| format!("removing {}", plan_file.display()))?;
    }
    let why = "the working tree has uncommitted changes";
    output::error(&format!(
        "Gate (ADR 0135): {why}, so every step runs in full and nothing is recorded."
    ));
    let planned: Vec<Planned> = Step::ALL
        .into_iter()
        .map(|step| {
            plan::covered(step, form).unwrap_or_else(|| Planned {
                step,
                action: Action::Run {
                    why: why.to_owned(),
                },
                carried: BTreeMap::new(),
                earned: BTreeMap::new(),
                scope: None,
            })
        })
        .collect();
    let machine = render(None, None, NO_HEAD, &BTreeSet::new(), &[], &planned);
    output::line(machine.trim_end());
    Ok(())
}

/// Writes the run's signed record keyed by `(head, host_tag)` (`E3`, #4322),
/// its carried results and earned passes, its host fingerprint digest table
/// (`M3`), its plan, and the active slot pointer for `head`.
fn write(
    records: &Path,
    record_key: &runs::RecordKey,
    carried: &GateRun,
    host_inputs: &[host::FingerprintInput],
    plan: &str,
    key: &runs::Key,
) -> Result<()> {
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let record_file = runs::file_for(records, record_key);
    std::fs::write(&record_file, runs::render_keyed(record_key, carried, key))
        .with_context(|| format!("writing {}", record_file.display()))?;
    runs::write_host_inputs(records, &carried.host, host_inputs)?;
    runs::write_earned_for(records, record_key, &carried.earned)?;
    let plan_file = runs::plan_file_for(records, record_key);
    std::fs::write(&plan_file, plan).with_context(|| format!("writing {}", plan_file.display()))?;
    runs::write_active(records, record_key)
}

/// Every member of the head's workspaces, with [`UNOWNED`] when some test
/// belongs to none, and those whose tests Vitest, Playwright or pytest run,
/// ordered by the head's seed: every run reruns them in that order.
fn head_members(
    members: &WorkspaceMembers,
    unowned: &[String],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let unowned = (!unowned.is_empty()).then(|| UNOWNED.to_owned());
    let all = members
        .all()
        .map(|(name, _)| name)
        .chain(unowned.clone())
        .collect();
    let shuffled = members
        .all()
        .filter(|(_, kind)| *kind != affected::Kind::Crate)
        .map(|(name, _)| name)
        .chain(unowned)
        .collect();
    (all, shuffled)
}

/// What reads the change since a head: the workspace and its evidence.
struct Reader<'a> {
    root: &'a Path,
    cargo: &'a OsStr,
    members: &'a WorkspaceMembers,
    head: &'a str,
    target: &'a Path,
}

/// Output of [`Reader::touched_by_origin`], carrying any lazily-loaded Rust
/// dep-info forward for shadow key computation and per-origin changed paths +
/// scope evidence for fail-closed `cross-compile`/`lint` scoping (`SC1`).
struct TouchedByOrigin {
    touched: BTreeMap<String, Touched>,
    beyond: Vec<String>,
    rust_inputs: Option<RustInputs>,
    compile_inputs: BTreeMap<String, (Vec<RepoPath>, ScopeEvidence)>,
}

struct TouchedSince {
    touched: Touched,
    missed: BTreeMap<String, String>,
    paths: Vec<RepoPath>,
    scope_evidence: ScopeEvidence,
}

impl Reader<'_> {
    /// What the change since each head a green result of `previous` ran on
    /// reaches, by that head, and the log's lines for the members the
    /// evidence reaches beyond the selection.
    fn touched_by_origin<'r>(
        &self,
        runs: impl IntoIterator<Item = &'r GateRun>,
        of_tree: Option<&str>,
    ) -> Result<TouchedByOrigin> {
        let origins: BTreeSet<&String> = runs
            .into_iter()
            .flat_map(|run| {
                run.units
                    .values()
                    .filter(|outcome| {
                        outcome.status.is_pass() && of_tree.is_none_or(|tree| outcome.tree == tree)
                    })
                    .map(|outcome| &outcome.origin)
                    .chain(
                        run.earned
                            .values()
                            .filter(|_| of_tree.is_none())
                            .map(|earned| &earned.origin),
                    )
            })
            .collect();
        let mut rust = None;
        let mut touched = BTreeMap::new();
        let mut beyond = Vec::new();
        let mut compile_inputs = BTreeMap::new();
        for origin in origins {
            let res = self.touched_since(origin, &mut rust)?;
            beyond.extend(res.missed.into_iter().map(|(member, evidence)| {
                format!("  {member}, since {}: {evidence}", short(origin))
            }));
            touched.insert(origin.clone(), res.touched);
            compile_inputs.insert(origin.clone(), (res.paths, res.scope_evidence));
        }
        Ok(TouchedByOrigin {
            touched,
            beyond,
            rust_inputs: rust,
            compile_inputs,
        })
    }

    /// Collects Rust dep-info, literal-reader, and shared-test evidence for
    /// `paths`, returning `(found, tests_alone, scope_evidence)`.
    fn collect_rust_and_reader_evidence(
        &self,
        paths: &[RepoPath],
        rust: &mut Option<RustInputs>,
    ) -> Result<(BTreeMap<String, String>, BTreeSet<String>, ScopeEvidence)> {
        let mut found = BTreeMap::new();
        let mut scope_readers = BTreeMap::new();
        let mut missing_dep_info: Option<String> = None;
        if rust.is_none() {
            *rust = Some(evidence::rust_inputs(
                self.root,
                self.cargo,
                self.target,
                self.members,
            )?);
        }
        let mut tests_alone = BTreeSet::new();
        if let Some(rust) = rust {
            let changed: BTreeSet<String> =
                paths.iter().map(|path| path.as_str().to_owned()).collect();
            for (member, read) in rust.reached(self.members, &changed) {
                if read.missing_dep_info {
                    if missing_dep_info.is_none() {
                        missing_dep_info = Some(format!("{member}: {}", read.why));
                    }
                } else {
                    scope_readers.insert(member.clone(), read.why.clone());
                }
                if read.tests_alone {
                    tests_alone.insert(member.clone());
                }
                found.insert(member, read.why);
            }
        }
        let readers = affected::literal_readers(
            self.root,
            self.members,
            paths,
            &affected::ChangedParts::default(),
        )?;
        let shared = affected::tests_read_elsewhere(self.root, self.members, paths)?;
        for (member, why) in readers.into_iter().chain(shared) {
            scope_readers
                .entry(member.clone())
                .or_insert_with(|| why.clone());
            if tests_alone.remove(&member) {
                found.insert(member, why);
            } else {
                found.entry(member).or_insert(why);
            }
        }
        Ok((
            found,
            tests_alone,
            ScopeEvidence {
                readers: scope_readers,
                unbounded_reason: missing_dep_info,
            },
        ))
    }

    /// What the change from `origin` to the head reaches: `xtask
    /// affected`'s selection, widened to the members the evidence of what
    /// each read reaches, with those the selection alone misses; a change
    /// git cannot read reruns whatever ran on `origin`. `rust` keeps the
    /// dep-info, read once.
    fn touched_since(&self, origin: &str, rust: &mut Option<RustInputs>) -> Result<TouchedSince> {
        let range = Range::Commits {
            base: origin.to_owned(),
            head: self.head.to_owned(),
        };
        let paths = match affected::changed_paths(self.root, &range) {
            Ok(paths) => paths,
            Err(error) => {
                let reason = format!("the history git cannot read ({error:#})");
                return Ok(TouchedSince {
                    touched: Touched {
                        gate_input: Some(reason.clone()),
                        ..Touched::default()
                    },
                    missed: BTreeMap::new(),
                    paths: Vec::new(),
                    scope_evidence: ScopeEvidence {
                        readers: BTreeMap::new(),
                        unbounded_reason: Some(reason),
                    },
                });
            }
        };
        let selection = self.members.select(&plan::selected(&paths));
        if paths.is_empty() || plan::gate_input(&paths).is_some() {
            let unbounded_reason = plan::gate_input(&paths)
                .map(|path| format!("gate input changed: {}", path.as_str()));
            return Ok(TouchedSince {
                touched: Touched::new(&paths, &selection),
                missed: BTreeMap::new(),
                paths,
                scope_evidence: ScopeEvidence {
                    readers: BTreeMap::new(),
                    unbounded_reason,
                },
            });
        }
        let (mut found, tests_alone, scope_evidence) =
            self.collect_rust_and_reader_evidence(&paths, rust)?;
        let mut widened = plan::selected(&paths);
        widened.extend(
            found
                .keys()
                .filter(|member| *member != plan::XTASK)
                .filter_map(|member| {
                    let folder = self.members.folder(member)?;
                    Some(if tests_alone.contains(member) {
                        RepoPath::new(format!("{}/.evidence", affected::tests_folder(&folder)))
                    } else {
                        RepoPath::new(format!("{folder}/.evidence"))
                    })
                }),
        );
        let listed = evidence::listed_since(self.root, self.cargo, origin, self.members);
        let visual = listed
            .keys()
            .any(|member| self.members.owns_a_visual_test(member));
        for (member, why) in listed {
            found.entry(member).or_insert(why);
        }
        let selected = selection.members();
        let missed = found
            .iter()
            .filter(|(member, _)| !selected.contains(*member))
            .map(|(member, why)| (member.clone(), why.clone()))
            .collect();
        let mut touched = Touched::new(&paths, &self.members.select(&widened));
        if visual {
            touched.jobs.insert(Job::Visual);
        }
        if found.contains_key(plan::XTASK) {
            touched.steps.insert(Step::Linux);
        }
        touched.evidence = found;
        Ok(TouchedSince {
            touched,
            missed,
            paths,
            scope_evidence,
        })
    }
}

#[derive(Clone, Copy)]
struct WorkspaceParityContext<'a> {
    cargo: &'a OsStr,
    root: &'a Path,
    ws_crates: &'a BTreeSet<String>,
}

fn resolve_cross_compile_scope(
    parity: WorkspaceParityContext<'_>,
    crates: BTreeSet<String>,
    include_benches_examples: bool,
) -> Option<StepScopeKind> {
    let WorkspaceParityContext {
        cargo,
        root,
        ws_crates,
    } = parity;
    if crates.is_empty() || (crates.len() >= ws_crates.len() && include_benches_examples) {
        return None;
    }
    let probes: &[&[&str]] = &[
        &["test", "--no-run"],
        &["check", "--all-targets"],
        &[
            "check",
            "--target",
            "x86_64-unknown-linux-musl",
            "--all-targets",
        ],
        &[
            "check",
            "--target",
            "x86_64-pc-windows-msvc",
            "--all-targets",
        ],
    ];
    let mut unified_features: Option<Vec<String>> = None;
    for probe in probes {
        match affected::verify_unit_graph_parity(cargo, root, probe, &crates, ws_crates) {
            Ok(UnitGraphParity::Matched { extra_features }) => match &unified_features {
                None => unified_features = Some(extra_features),
                Some(prev) if prev == &extra_features => {}
                Some(_) => {
                    output::error(&format!(
                        "Gate (SC1): cross-compile fails closed to --workspace: unit-graph unified features disagreed on `{}`",
                        probe.join(" ")
                    ));
                    return None;
                }
            },
            Ok(parity @ UnitGraphParity::Diverged { .. }) => {
                let summary = parity
                    .divergence_summary()
                    .unwrap_or_else(|| "unit-graph feature divergence".to_owned());
                output::error(&format!(
                    "Gate (SC1): cross-compile fails closed to --workspace ({}): {summary}",
                    probe.join(" ")
                ));
                return None;
            }
            Err(err) => {
                output::error(&format!(
                    "Gate (SC1): cross-compile fails closed to --workspace ({}): {err:#}",
                    probe.join(" ")
                ));
                return None;
            }
        }
    }
    Some(StepScopeKind::CrossCompile {
        packages: crates,
        features: unified_features.unwrap_or_default(),
        skip_benches_examples: !include_benches_examples,
    })
}

fn resolve_lint_scope(
    (cargo, root, ws_crates): (&OsStr, &Path, &BTreeSet<String>),
    crates: BTreeSet<String>,
    (run_clippy_excluded, run_codegen, run_compat): (bool, bool, bool),
) -> Option<StepScopeKind> {
    let (clippy_crates, clippy_features) = if crates.is_empty() {
        (Some(BTreeSet::new()), Vec::new())
    } else if crates.len() >= ws_crates.len() {
        (None, Vec::new())
    } else {
        match affected::verify_unit_graph_parity(
            cargo,
            root,
            &["clippy", "--all-targets", "--all-features"],
            &crates,
            ws_crates,
        ) {
            Ok(UnitGraphParity::Matched { extra_features }) => (Some(crates), extra_features),
            Ok(parity @ UnitGraphParity::Diverged { .. }) => {
                if let Some(summary) = parity.divergence_summary() {
                    output::error(&format!(
                        "Gate (SC1): lint clippy fails closed to --workspace: {summary}"
                    ));
                }
                (None, Vec::new())
            }
            Err(err) => {
                output::error(&format!(
                    "Gate (SC1): lint clippy fails closed to --workspace: {err:#}"
                ));
                (None, Vec::new())
            }
        }
    };
    let skip_clippy_excluded = !run_clippy_excluded;
    let skip_codegen = !run_codegen;
    let skip_compat = !run_compat;
    (clippy_crates.is_some() || skip_clippy_excluded || skip_codegen || skip_compat).then_some(
        StepScopeKind::Lint {
            clippy_crates,
            clippy_features,
            skip_clippy_excluded,
            skip_codegen,
            skip_compat,
        },
    )
}

struct CompileScopePlan<'a> {
    head_commit: &'a str,
    gated: &'a Head<'a>,
    earlier: &'a plan::Earlier<'a>,
    touched: &'a TouchedByOrigin,
}

struct CompileScopeWorkspace<'a> {
    members: &'a WorkspaceMembers,
    cargo: &'a OsStr,
    root: &'a Path,
}

/// Attaches fail-closed [`StepScope`] metadata to `Step::CrossCompile` and
/// `Step::Lint` when planning `Form::Quick` or `Form::T2` backed by a signed,
/// unexpired, closed, same-host ancestor green record and verified via
/// `cargo -Z unstable-options --unit-graph` parity (`SC1`, spec `#4360` / `#4364`).
fn attach_compile_scopes(
    planned: &mut [Planned],
    plan_ctx: &CompileScopePlan<'_>,
    ws: &CompileScopeWorkspace<'_>,
) {
    let CompileScopePlan {
        head_commit,
        gated,
        earlier,
        touched,
    } = *plan_ctx;
    let CompileScopeWorkspace {
        members,
        cargo,
        root,
    } = *ws;
    let mut workspace_crates: Option<BTreeSet<String>> = None;
    for entry in planned.iter_mut() {
        if !matches!(entry.step, Step::CrossCompile | Step::Lint)
            || !matches!(entry.action, Action::Run { .. })
        {
            continue;
        }
        let Some((ancestor, ancestor_at)) =
            plan::scoped_ancestor(entry.step, head_commit, gated, earlier, &touched.touched)
        else {
            continue;
        };
        let Some((paths, evidence)) = touched.compile_inputs.get(&ancestor) else {
            continue;
        };
        let CompileScope::Crates {
            crates,
            include_benches_examples,
            run_clippy_excluded,
            run_codegen,
            run_compat,
        } = members.compile_scope(paths, evidence)
        else {
            continue;
        };
        let ws_crates = workspace_crates.get_or_insert_with(|| members.crate_names());
        let kind = match entry.step {
            Step::CrossCompile => resolve_cross_compile_scope(
                WorkspaceParityContext {
                    cargo,
                    root,
                    ws_crates,
                },
                crates,
                include_benches_examples,
            ),
            Step::Lint => resolve_lint_scope(
                (cargo, root, ws_crates),
                crates,
                (run_clippy_excluded, run_codegen, run_compat),
            ),
            _ => None,
        };
        if let Some(kind) = kind {
            entry.scope = Some(StepScope {
                ancestor,
                ancestor_at,
                kind,
            });
        }
    }
}

/// A full green run on `assumed` on this host, now, for a dry run.
fn assumed_green(root: &Path, assumed: &str, head: &Head<'_>) -> Result<GateRun> {
    let tree = git::line(
        root,
        &["rev-parse", "--verify", &format!("{assumed}^{{tree}}")],
    )?;
    let outcome = Outcome {
        status: Status::Pass,
        origin: assumed.to_owned(),
        tree,
        at: head.now,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
        scoped_from: None,
    };
    let mut units = BTreeMap::new();
    for step in Step::ALL {
        if step.per_member() {
            for member in head.members {
                units.insert(unit(step, Some(member)), outcome.clone());
            }
        } else {
            units.insert(unit(step, None), outcome.clone());
        }
    }
    Ok(GateRun {
        head: assumed.to_owned(),
        base: head.base.to_owned(),
        host: head.host.to_owned(),
        units,
        earned: BTreeMap::new(),
        closed: true,
    })
}

/// The items of a list in the plan: none for `-`.
fn plan_list(text: &str) -> Vec<String> {
    text.split(' ')
        .filter(|word| !word.is_empty() && *word != "-")
        .map(str::to_owned)
        .collect()
}

/// The plan's `head` when the run records nothing: its working tree has
/// uncommitted changes.
const NO_HEAD: &str = "none";

/// The plan as `ci/pre-merge.sh` reads it, through `ci/output-value.sh`,
/// and `xtask gate record` (`plan_value`): the `previous`, `head`, `members`
/// and `unowned` lines, then each step's `<step>.action` (`run`, `part`,
/// `reuse`, `covered`, `left` or `red`), `<step>.members` and `<step>.why`
/// lines, with `<step>.earned`, the members that keep passes, for a step that
/// counts them. A list is its items joined by spaces, `-` when it is empty;
/// a value is one line.
fn render(
    previous: Option<&str>,
    perf_base: Option<&str>,
    head: &str,
    members: &BTreeSet<String>,
    unowned: &[String],
    planned: &[Planned],
) -> String {
    let joined = |members: &BTreeSet<String>| {
        if members.is_empty() {
            "-".to_owned()
        } else {
            members.iter().cloned().collect::<Vec<_>>().join(" ")
        }
    };
    let mut text = String::new();
    let mut line = |key: &str, value: &str| {
        let _ = writeln!(text, "{key}={}", value.replace('\n', " "));
    };
    line("previous", previous.unwrap_or("none"));
    line("head", head);
    line("members", &joined(members));
    line(
        "unowned",
        &if unowned.is_empty() {
            "-".to_owned()
        } else {
            unowned.join(" ")
        },
    );
    line("perf.base", perf_base.unwrap_or("-"));
    for Planned {
        step,
        action,
        carried,
        earned,
        scope,
    } in planned
    {
        let (name, units, why) = match action {
            Action::Run { why } => ("run", "-".to_owned(), why.clone()),
            Action::Part { members, why } => ("part", joined(members), why.clone()),
            // Each head with the layer that ran it, so the gate's log names
            // the hosted run a unit was green in (ci/hosted-records.sh names
            // the run on each head).
            Action::Reuse { .. } => (
                "reuse",
                "-".to_owned(),
                format!("green on {}", origins(carried)),
            ),
            Action::Covered { by } => ("covered", "-".to_owned(), plan::covered_why(*by)),
            Action::Left { owner, by } => ("left", "-".to_owned(), plan::left_why(*owner, *by)),
            Action::Red { why } => ("red", "-".to_owned(), why.clone()),
            Action::NotReached { why } => ("not-reached", "-".to_owned(), why.clone()),
        };
        if step.counts_passes() {
            let kept = earned.keys().cloned().collect();
            line(&format!("{}.earned", step.name()), &joined(&kept));
        }
        let step = step.name();
        line(&format!("{step}.action"), name);
        line(&format!("{step}.members"), &units);
        line(&format!("{step}.why"), &why);
        if let Some(scope) = scope {
            render_step_scope(step, scope, &mut line);
        }
    }
    text
}

fn render_step_scope(step: &str, scope: &StepScope, line: &mut impl FnMut(&str, &str)) {
    let join_set = |items: &BTreeSet<String>| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items.iter().cloned().collect::<Vec<_>>().join(" ")
        }
    };
    let join_vec = |items: &[String]| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items.join(" ")
        }
    };
    let bool_str = |flag: bool| if flag { "true" } else { "false" };
    line(&format!("{step}.scope.ancestor"), &scope.ancestor);
    line(
        &format!("{step}.scope.ancestor_at"),
        &scope.ancestor_at.to_string(),
    );
    match &scope.kind {
        StepScopeKind::CrossCompile {
            packages,
            features,
            skip_benches_examples,
        } => {
            line(&format!("{step}.scope.packages"), &join_set(packages));
            line(&format!("{step}.scope.features"), &join_vec(features));
            line(
                &format!("{step}.scope.skip_benches_examples"),
                bool_str(*skip_benches_examples),
            );
        }
        StepScopeKind::Lint {
            clippy_crates,
            clippy_features,
            skip_clippy_excluded,
            skip_codegen,
            skip_compat,
        } => {
            match clippy_crates {
                None => {
                    line(&format!("{step}.scope.clippy_mode"), "workspace");
                    line(&format!("{step}.scope.clippy_crates"), "-");
                }
                Some(crates) if crates.is_empty() => {
                    line(&format!("{step}.scope.clippy_mode"), "skip");
                    line(&format!("{step}.scope.clippy_crates"), "-");
                }
                Some(crates) => {
                    line(&format!("{step}.scope.clippy_mode"), "crates");
                    line(&format!("{step}.scope.clippy_crates"), &join_set(crates));
                }
            }
            line(
                &format!("{step}.scope.clippy_features"),
                &join_vec(clippy_features),
            );
            line(
                &format!("{step}.scope.skip_clippy_excluded"),
                bool_str(*skip_clippy_excluded),
            );
            line(
                &format!("{step}.scope.skip_codegen"),
                bool_str(*skip_codegen),
            );
            line(&format!("{step}.scope.skip_compat"), bool_str(*skip_compat));
        }
    }
}

/// The value of the plan's one `<key>=` line, as `ci/output-value.sh`
/// reads it: a plan without the key, or with it twice, is an error.
fn plan_value<'a>(plan: &'a str, key: &str) -> Result<&'a str> {
    let prefix = format!("{key}=");
    let mut values = plan.lines().filter_map(|line| line.strip_prefix(&prefix));
    match (values.next(), values.next()) {
        (Some(value), None) => Ok(value),
        (None, _) => bail!("the plan has no `{key}=` line"),
        (Some(_), Some(_)) => bail!("the plan has more than one `{key}=` line"),
    }
}

fn describe_perf_base(perf_base: &PerfBase) -> String {
    match perf_base {
        PerfBase::LastGreenPerf(last_green) => format!(
            "The perf step compares the head with {}, the head of the last gate whose perf step passed, so cumulative regressions merged via quick gates are caught (amended ADR 0071).\n",
            short(last_green)
        ),
        PerfBase::NoPerfRecorded => "The perf step compares the head with its own base: no record of an earlier gate whose perf step passed is on the base's history.\n".to_owned(),
        PerfBase::RunOnTheBase | PerfBase::BaseAlreadyGreen => String::new(),
    }
}
/// The plan in words, for the run's log: each step rerun or reused, and
/// from which run, record, head and layer.
fn describe(previous: Option<(&str, &Path)>, planned: &[Planned]) -> String {
    let mut text = match previous {
        Some((previous, record)) => format!(
            "Gate (ADR 0135): the nearest earlier gate run is the run on {previous}, recorded in {}; each step:\n",
            record.display()
        ),
        None => "Gate (ADR 0135): no earlier result is reused; each step:\n".to_owned(),
    };
    for Planned {
        step,
        action,
        carried,
        earned,
        scope,
    } in planned
    {
        let line = match (action, scope) {
            (Action::Run { why }, Some(scope)) => format!(
                "rerun scoped since {} ({}; {why})",
                short(&scope.ancestor),
                describe_scope(&scope.kind)
            ),
            (Action::Run { why }, None) => format!("rerun in full ({why})"),
            (Action::Part { members, why }, _) => format!(
                "rerun for {} of its members: {} ({why}); the other {} reused, green on {}",
                members.len(),
                members.iter().cloned().collect::<Vec<_>>().join(" "),
                carried.len(),
                origins(carried)
            ),
            (Action::Reuse { .. }, _) => format!("reused, green on {}", origins(carried)),
            (Action::Covered { by }, _) => format!("not run: {}", plan::covered_why(*by)),
            (Action::Left { owner, by }, _) => format!("not run: {}", plan::left_why(*owner, *by)),
            (Action::Red { why }, _) => {
                format!("red, not run again here: {why}, so the gate is red (ADR 0064)")
            }
            (Action::NotReached { why }, _) => format!("not run: {why}"),
        };
        let _ = writeln!(text, "  {}: {line}", step.name());
        for (member, passes) in earned {
            let _ = writeln!(
                text,
                "  {}: {member} keeps the clean passes of its {} tests, begun on {}; each runs what its count still owes",
                step.name(),
                passes.passes.len(),
                short(&passes.origin)
            );
        }
    }
    text
}

fn describe_scope(kind: &StepScopeKind) -> String {
    match kind {
        StepScopeKind::CrossCompile {
            packages,
            skip_benches_examples,
            ..
        } => {
            let pkgs = packages.iter().cloned().collect::<Vec<_>>().join(" ");
            if *skip_benches_examples {
                format!("packages: {pkgs}; skip benches/examples")
            } else {
                format!("packages: {pkgs}")
            }
        }
        StepScopeKind::Lint {
            clippy_crates,
            skip_clippy_excluded,
            skip_codegen,
            skip_compat,
            ..
        } => {
            let mut parts = Vec::new();
            match clippy_crates {
                None => parts.push("clippy: --workspace".to_owned()),
                Some(crates) if crates.is_empty() => parts.push("skip clippy".to_owned()),
                Some(crates) => parts.push(format!(
                    "clippy: {}",
                    crates.iter().cloned().collect::<Vec<_>>().join(" ")
                )),
            }
            if *skip_clippy_excluded {
                parts.push("skip clippy-excluded".to_owned());
            }
            if *skip_codegen {
                parts.push("skip codegen".to_owned());
            }
            if *skip_compat {
                parts.push("skip compat".to_owned());
            }
            parts.join("; ")
        }
    }
}

/// The heads carried results ran on, each with the layer that ran them.
fn origins(carried: &BTreeMap<String, Outcome>) -> String {
    let origins: BTreeSet<String> = carried
        .values()
        .map(|outcome| format!("{} by {}", short(&outcome.origin), outcome.by.name()))
        .collect();
    origins.into_iter().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests;
