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
mod circuit_breaker;
mod compare;
mod docs_axe;
mod docs_axe_deps;
mod duplicates;
mod earlier;
mod evidence;
mod host;
mod lint;
mod plan;
mod quick_runs;
mod record;
mod release;
mod runs;
mod shards;
mod steps;
pub(crate) mod t3;
mod verdict;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};

use crate::affected::{self, Job, Range, RepoPath, WorkspaceMembers};
use crate::environment::Environment;
use crate::{git, github, metadata, output};
use earlier::{PerfBase, Previous};
use evidence::RustInputs;
use plan::{
    Action, GateRun, Head, Layer, LintReads, Outcome, Pin, Planned, Touched, UNOWNED, short, unit,
};
use steps::Step;

/// The branch whose merge base with the head is the change's base.
const BASE_BRANCH: &str = "origin/main";

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Status {
    Pass,
    Fail,
}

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

    /// Prints which steps this run reruns, over which members, and which it
    /// reuses from an earlier run on an ancestor head, and writes the plan
    /// into `records`.
    Plan(PlanArguments),
    /// Appends a step's result to the record of the run on HEAD, for the
    /// units the plan ran; nothing without a plan for HEAD (`record`).
    Record(record::Arguments),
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
    HostCheck {
        /// Optional path to the shared `quiet share` lock file; defaults to
        /// `<git-common-dir>/goodfetch-bench-host.lock`.
        #[arg(long)]
        quiet_share_lock: Option<std::path::PathBuf>,
        /// Skip probing the shared `quiet share` lock when the parent launcher
        /// already acquired it (`GOODFETCH_QUIET_SHARE_LOCK_HELD=1`).
        #[arg(long)]
        lock_held: bool,
        /// Optional core budget override (`GOODFETCH_GATE_CORES`).
        #[arg(long)]
        cores: Option<usize>,
        /// Optional CPU affinity override (`GOODFETCH_GATE_CPUS`).
        #[arg(long)]
        cpus: Option<String>,
        /// Optional memory high cap override in GiB (`GOODFETCH_GATE_MEMORY_HIGH_GB`).
        #[arg(long)]
        memory_high_gib: Option<u64>,
    },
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
        /// unless `--observe-t2` is set.
        #[arg(long)]
        non_test_failure: bool,
    },
    /// Event-driven `T3` full-workspace safety net debt tracking and host
    /// preflight checks (`D1`, spec `#4188` / `#4213`).
    T3 {
        #[command(subcommand)]
        command: t3::Command,
    },
    /// Content-keyed signed docs-site Playwright accessibility sweep ledger
    /// (`N3`, spec `#4339` / `#4340`, owner decision `P9`).
    DocsAxe {
        #[command(subcommand)]
        command: DocsAxeCommand,
    },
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
        Command::Plan(arguments) => plan_run(environment, &arguments)?,
        Command::Record(arguments) => record::run(arguments, environment)?,
        Command::Verify {
            records,
            key,
            head,
            form,
            now,
            docs_build_dir,
        } => {
            return run_verify(
                environment,
                &records,
                key.as_deref(),
                &head,
                form,
                now,
                docs_build_dir.as_deref(),
            );
        }
        Command::Compare {
            records,
            runs,
            key,
            full,
            since,
        } => {
            let records = environment.path(&records);
            let runs = runs.map_or_else(|| records.clone(), |runs| environment.path(&runs));
            let key = resolve_key(environment, key.as_deref(), false)?;
            return compare::compare(root, &records, &runs, &key, &full, since.as_deref());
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
        Command::HostCheck {
            quiet_share_lock,
            lock_held,
            cores,
            cpus,
            memory_high_gib,
        } => run_host_check(
            environment,
            quiet_share_lock.as_deref(),
            lock_held,
            host::BudgetOverrides {
                cores,
                cpus_spec: cpus,
                memory_high_gib,
            },
        )?,
        Command::CircuitBreaker(arguments) => {
            return circuit_breaker::run(&arguments, environment);
        }
        Command::EvaluateRatchet {
            junit,
            observe_t2,
            exit_status,
            non_test_failure,
        } => {
            let paths: Vec<std::path::PathBuf> =
                junit.iter().map(|path| environment.path(path)).collect();
            return verdict::evaluate_ratchet(
                root,
                &paths,
                observe_t2,
                exit_status,
                non_test_failure,
            );
        }
        Command::T3 { command } => return t3::run(command, environment),
        Command::DocsAxe { command } => run_docs_axe(command, environment)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn run_host_check(
    environment: &Environment,
    quiet_share_lock: Option<&Path>,
    lock_held: bool,
    overrides: host::BudgetOverrides,
) -> Result<()> {
    let root = environment.root.as_path();
    if !lock_held {
        let lock_path = if let Some(path) = quiet_share_lock {
            environment.path(path)
        } else {
            let common = git::line(
                root,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .map_or_else(|_| root.join("target"), std::path::PathBuf::from);
            common.join(host::DEFAULT_QUIET_SHARE_LOCK_FILE)
        };
        host::check_quiet_share_lock(&lock_path)?;
    }
    let budget = host::compute_budget(host::detect_host_capacity(), overrides);
    output::line(&host::render_budget(&budget));
    Ok(())
}

fn run_verify(
    environment: &Environment,
    records: &Path,
    key: Option<&Path>,
    head: &str,
    form: steps::Form,
    now: Option<u64>,
    docs_build_dir: Option<&Path>,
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
                (
                    &records,
                    key.as_deref(),
                    build_dir.as_deref(),
                    pages_file.as_deref(),
                ),
                (&head, by, now, &env_vars),
                &junit,
                policy,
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
    reason = "CLI lookup unpacks records, key, head, build dir, missing pages path, env vars, timestamp, and policy"
)]
fn run_docs_axe_lookup(
    environment: &Environment,
    records: &Path,
    key: Option<&Path>,
    head: Option<&str>,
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
        runs::read(&records, head, &key)?.host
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

fn run_docs_axe_record(
    environment: &Environment,
    (records, key, build_dir, pages_file): (&Path, Option<&Path>, Option<&Path>, Option<&Path>),
    (head, by, now, env_vars): (&str, Layer, u64, &str),
    junit: &[std::path::PathBuf],
    policy: docs_axe::CachePolicy,
) -> Result<()> {
    let root = environment.root.as_path();
    let records = environment.path(records);
    let build_dir = resolve_docs_build_dir(environment, build_dir);
    policy.check_recordable()?;
    let resolved_junit: Vec<std::path::PathBuf> =
        junit.iter().map(|path| environment.path(path)).collect();
    let content_key = docs_axe::compute_content_key(root, &build_dir)?;
    let page_keys = docs_axe::compute_page_keys(root, &build_dir)?;
    let (target_ids, full_sweep) = if let Some(file) = pages_file {
        let ids = docs_axe::read_pages_file(&environment.path(file))?;
        for id in &ids {
            anyhow::ensure!(
                page_keys.contains_key(id),
                "targeted docs-site axe page {id} is not present in built `next` sitemap"
            );
        }
        let is_full = ids.len() == page_keys.len();
        (ids, is_full)
    } else {
        (page_keys.keys().cloned().collect::<BTreeSet<_>>(), true)
    };
    docs_axe::verify_junit_pages(&resolved_junit, &target_ids, full_sweep)?;
    let key = resolve_key(environment, key, true)?;
    let head = git::commit(root, head)?;
    let tree = git::line(
        root,
        &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
    )?;
    let host = if let Ok(run) = runs::read(&records, &head, &key) {
        run.host
    } else {
        let worktree = host::worktree(root)?;
        let variables = host::step_variables(env_vars, &worktree);
        host::host_fingerprint(root, &environment.cargo, &variables)
    };
    let page_entries: Vec<docs_axe::PageEntry> = target_ids
        .iter()
        .map(|page_id| docs_axe::PageEntry {
            page_id: page_id.clone(),
            audit_key: page_keys[page_id].audit_key.clone(),
            host: host.clone(),
            origin: head.clone(),
            tree: tree.clone(),
            at: now,
            by,
        })
        .collect();
    docs_axe::append_page_entries(&records, &page_entries, &key)?;
    if full_sweep {
        let entry = docs_axe::SiteEntry {
            content_key: content_key.clone(),
            host,
            origin: head,
            tree,
            at: now,
            by,
        };
        docs_axe::append_site_entry(&records, &entry, &key)?;
    }
    output::line(&format!(
        "content_key={content_key}\nrecorded_pages={}\nrecorded=true",
        page_entries.len()
    ));
    Ok(())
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

fn plan_run(environment: &Environment, options: &PlanArguments) -> Result<()> {
    let root = environment.root.as_path();
    let records = environment.path(&options.records);
    let records = records.as_path();
    let head = git::commit(root, "HEAD")?;
    let plan_file = runs::plan_file(records, &head);
    let dirty = !git::line(root, &["status", "--porcelain"])?.is_empty();
    if dirty && !options.dry_run {
        return plan_dirty(&plan_file, options.form);
    }

    let base = plan_base(root, options.layer, &head)?;
    let tree = git::line(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let image = host::ci_image(root, &tree).unwrap_or_default();
    let host = plan_host(environment, options, &image)?;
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
    let previous = earlier.record.as_ref();
    let target = plan_target_dir(environment, options)?;
    let reader = Reader {
        root,
        cargo: &environment.cargo,
        members: &members_read,
        head: &head,
        target: &target,
    };
    // The Release suite reads a result of its own tree alone, whose change
    // since its head is none; the other heads may not even be fetched.
    let of_tree = (options.layer == Layer::Release).then_some(tree.as_str());
    let (touched, beyond) =
        reader.touched_by_origin(previous.into_iter().chain(&hosted), of_tree)?;
    let planned = plan::plan(
        &gated,
        &plan::Earlier {
            previous,
            no_previous: &earlier.why_none,
            hosted: &hosted,
        },
        &touched,
    );
    let previous_head = previous.map(|record| record.head.as_str());
    let perf_base = earlier::perf_base(root, records, &head, &base, &key)?;
    let machine = render(
        previous_head,
        perf_base.last_green_perf(),
        &head,
        &members,
        &unowned,
        &planned,
    );
    output::error(&plan_log(
        records, &earlier, &hosted, &planned, &perf_base, &beyond,
    ));
    output::line(machine.trim_end());
    if options.dry_run {
        return Ok(());
    }
    write(
        records,
        &carried(head, base, host, &planned),
        &machine,
        &key,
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

/// The fingerprint the plan's records carry: the hosted one on the hosted
/// layer, else the gate host's.
fn plan_host(environment: &Environment, options: &PlanArguments, image: &str) -> Result<String> {
    let worktree = host::worktree(&environment.root)?;
    let variables = host::step_variables(&options.environment, &worktree);
    Ok(if options.layer == Layer::Hosted {
        plan::hosted_fingerprint(
            image,
            &options.head_repository,
            &options.runner_image,
            &host::variables_digest(&variables),
        )
    } else {
        host::host_fingerprint(&environment.root, &environment.cargo, &variables)
    })
}

/// The run the plan writes: the units it carries from earlier runs and the
/// evidence they earned.
fn carried(head: String, base: String, host: String, planned: &[Planned]) -> GateRun {
    GateRun {
        head,
        base,
        host,
        units: planned
            .iter()
            .flat_map(|planned| planned.carried.clone())
            .collect(),
        earned: planned
            .iter()
            .flat_map(|planned| planned.earned.clone())
            .collect(),
    }
}

/// The plan's log: each record passed over for another host fingerprint,
/// the plan in words, the stress run's base, and the members the evidence
/// reaches beyond `xtask affected`'s selection.
fn plan_log(
    records: &Path,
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
    for (other, layers) in &previous.other_hosts {
        let _ = writeln!(
            log,
            "Gate (ADR 0135): the record {} (by {}) is of another host fingerprint, so its results cannot be reused: it is passed over.",
            runs::file(records, other).display(),
            layer_names(layers)
        );
    }
    let record = previous
        .record
        .as_ref()
        .map(|record| (record.head.as_str(), runs::file(records, &record.head)));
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
            })
        })
        .collect();
    let machine = render(None, None, NO_HEAD, &BTreeSet::new(), &[], &planned);
    output::line(machine.trim_end());
    Ok(())
}

/// Writes the run's signed record, its carried results and earned passes, and its plan.
fn write(records: &Path, carried: &GateRun, plan: &str, key: &runs::Key) -> Result<()> {
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let record_file = runs::file(records, &carried.head);
    std::fs::write(&record_file, runs::render(carried, key))
        .with_context(|| format!("writing {}", record_file.display()))?;
    runs::write_earned(records, &carried.head, &carried.earned)?;
    let plan_file = runs::plan_file(records, &carried.head);
    std::fs::write(&plan_file, plan).with_context(|| format!("writing {}", plan_file.display()))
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

impl Reader<'_> {
    /// What the change since each head a green result of `previous` ran on
    /// reaches, by that head, and the log's lines for the members the
    /// evidence reaches beyond the selection.
    fn touched_by_origin<'r>(
        &self,
        runs: impl IntoIterator<Item = &'r GateRun>,
        of_tree: Option<&str>,
    ) -> Result<(BTreeMap<String, Touched>, Vec<String>)> {
        let origins: BTreeSet<&String> = runs
            .into_iter()
            .flat_map(|run| {
                run.units
                    .values()
                    .filter(|outcome| {
                        outcome.green && of_tree.is_none_or(|tree| outcome.tree == tree)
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
        for origin in origins {
            let (since, missed) = self.touched_since(origin, &mut rust)?;
            beyond.extend(missed.into_iter().map(|(member, evidence)| {
                format!("  {member}, since {}: {evidence}", short(origin))
            }));
            touched.insert(origin.clone(), since);
        }
        Ok((touched, beyond))
    }

    /// What the change from `origin` to the head reaches: `xtask
    /// affected`'s selection, widened to the members the evidence of what
    /// each read reaches, with those the selection alone misses; a change
    /// git cannot read reruns whatever ran on `origin`. `rust` keeps the
    /// dep-info, read once.
    fn touched_since(
        &self,
        origin: &str,
        rust: &mut Option<RustInputs>,
    ) -> Result<(Touched, BTreeMap<String, String>)> {
        let range = Range::Commits {
            base: origin.to_owned(),
            head: self.head.to_owned(),
        };
        let paths = match affected::changed_paths(self.root, &range) {
            Ok(paths) => paths,
            Err(error) => {
                return Ok((
                    Touched {
                        gate_input: Some(format!("the history git cannot read ({error:#})")),
                        ..Touched::default()
                    },
                    BTreeMap::new(),
                ));
            }
        };
        let selection = self.members.select(&plan::selected(&paths));
        if paths.is_empty() || plan::gate_input(&paths).is_some() {
            return Ok((Touched::new(&paths, &selection), BTreeMap::new()));
        }
        let mut found = BTreeMap::new();
        if rust.is_none() {
            *rust = Some(evidence::rust_inputs(
                self.root,
                self.cargo,
                self.target,
                self.members,
            )?);
        }
        // The crates only their integration tests' dep-info shows reading a
        // changed file.
        let mut tests_alone = BTreeSet::new();
        if let Some(rust) = rust {
            let changed: BTreeSet<String> =
                paths.iter().map(|path| path.as_str().to_owned()).collect();
            for (member, read) in rust.reached(self.members, &changed) {
                if read.tests_alone {
                    tests_alone.insert(member.clone());
                }
                found.insert(member, read.why);
            }
        }
        let readers = affected::literal_readers(
            self.root,
            self.members,
            &paths,
            &affected::ChangedParts::default(),
        )?;
        let shared = affected::tests_read_elsewhere(self.root, self.members, &paths)?;
        for (member, why) in readers.into_iter().chain(shared) {
            // The wider reach's reason is the one the log gives.
            if tests_alone.remove(&member) {
                found.insert(member, why);
            } else {
                found.entry(member).or_insert(why);
            }
        }
        // A member whose build or files read a changed file reaches its
        // dependants as a change to its own files would; one whose
        // integration tests alone read it reaches its tests alone, as a
        // change to its `tests/` folder does. The runners' listings name
        // every test they reach, in whichever member, so their members are
        // added as they are. xtask has no dependant and no benchmark, and
        // the crate builds read no file of its tests, so what reaches it
        // reaches its tests alone.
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
        // A listed member's visual tests run in the visual job alone, which
        // the host's listings do not cover.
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
        // `just linux` runs some of xtask's tests on a host that is not Linux.
        if found.contains_key(plan::XTASK) {
            touched.steps.insert(Step::Linux);
        }
        touched.evidence = found;
        Ok((touched, missed))
    }
}

/// A full green run on `assumed` on this host, now, for a dry run.
fn assumed_green(root: &Path, assumed: &str, head: &Head<'_>) -> Result<GateRun> {
    let tree = git::line(
        root,
        &["rev-parse", "--verify", &format!("{assumed}^{{tree}}")],
    )?;
    let outcome = Outcome {
        green: true,
        origin: assumed.to_owned(),
        tree,
        at: head.now,
        by: Layer::Merge,
        earned_on: None,
        content_key: None,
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
    }
    text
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
    } in planned
    {
        let line = match action {
            Action::Run { why } => format!("rerun in full ({why})"),
            Action::Part { members, why } => format!(
                "rerun for {} of its members: {} ({why}); the other {} reused, green on {}",
                members.len(),
                members.iter().cloned().collect::<Vec<_>>().join(" "),
                carried.len(),
                origins(carried)
            ),
            Action::Reuse { .. } => format!(
                "reused, green on {} (carried by the run on {})",
                origins(carried),
                previous.map_or("-", |(previous, _)| short(previous))
            ),
            Action::Covered { by } => format!("not run: {}", plan::covered_why(*by)),
            Action::Left { owner, by } => format!("not run: {}", plan::left_why(*owner, *by)),
            Action::Red { why } => {
                format!("red, not run again here: {why}, so the gate is red (ADR 0064)")
            }
            Action::NotReached { why } => format!("not run: {why}"),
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
