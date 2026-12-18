//! Process-group execution engine and `xtask gate run` CLI for the gate step
//! DAG scheduler (`S3`, spec `#4312` / `#4331`).
//!
//! Spawns each admitted step in its own OS process group, strips launcher-
//! internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` variables, wires `T2` ratchet
//! and circuit-breaker checks, records results, preserves red-step artifacts,
//! and tears down active process groups cleanly on `SIGTERM`/`SIGINT`.
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a host CLI tool outside the engine loom/sync policy (STYLE.md)"
)]

mod args;
mod doctest_l2;
mod evidence;
mod l1_steps;
mod nextest_l2;
mod non_rust;
mod non_rust_l2;
mod non_rust_retry;
mod process;
mod rust_chunks;
mod standard;
mod subblocks;
mod suite;
mod suite_setup;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};

#[cfg(test)]
pub(super) use args::standard_step_args;
use process::{
    ActiveProcessGroups, STOP_SIGNAL, copy_dir_recursive, is_clean_git_worktree, signals,
};

use super::budget::DEFAULT_MIN_FREE_GB;
use super::dag::{
    DagNode, FatalGateError, KeyValues, PlanHeader, RawExecutionResult, SchedulerConfig,
    StepAction, StepExecutionRequest, StepExecutor, StepOutcome, StepVerdict, TokenPool, build_dag,
    parse_listing, schedule_dag_with_pool,
};
use super::plan::Layer;
use super::steps::{Form, Kind, Stage, Step};
use super::subblock_cache::SubblockCachePolicy;
use super::subblock_exec::{SessionParams, SubblockSession};
use crate::environment::Environment;
use crate::output;
use crate::runners::Runner;

/// CLI arguments for `xtask gate run`.
#[derive(clap::Args)]
pub(crate) struct RunArguments {
    #[arg(long, value_enum)]
    pub(crate) form: Form,
    #[arg(long, default_value = "merge")]
    pub(crate) layer: String,
    #[arg(long)]
    pub(crate) listing_file: PathBuf,
    #[arg(long)]
    pub(crate) plan_file: Option<PathBuf>,
    #[arg(long, default_value = "")]
    pub(crate) records: String,
    #[arg(long, default_value_t = 12)]
    pub(crate) budget_cores: usize,
    #[arg(long, default_value_t = 45)]
    pub(crate) budget_memory_gib: u64,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub(crate) fail_fast: bool,
    #[arg(long)]
    pub(crate) observe_t2: bool,
    /// Bypass Level 1 sub-block cache and Level 2 per-test journal (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    pub(crate) no_resume: bool,
    #[arg(long)]
    pub(crate) only: Option<String>,
    #[arg(long, default_value_t = 8)]
    pub(crate) t2_chunk_size: usize,
    #[arg(long)]
    pub(crate) timing_file: Option<PathBuf>,
    #[arg(long, default_value_t = DEFAULT_MIN_FREE_GB)]
    pub(crate) min_free_gb: u64,
    #[arg(long)]
    pub(crate) xtask_bin: Option<PathBuf>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunMode {
    Unplanned,
    Planned { worktree_guard: bool },
}

impl RunMode {
    const fn is_planned(self) -> bool {
        matches!(self, Self::Planned { .. })
    }

    const fn has_worktree_guard(self) -> bool {
        matches!(
            self,
            Self::Planned {
                worktree_guard: true
            }
        )
    }
}
/// Path-gated `T2` selection flags resolved once from `xtask affected`
/// (`S2a` / `C4`, spec `#4339` / `P1-11`): controls Vitest cost-tier tags,
/// Playwright gating (`B8`), Pytest attached-Chromium gating (`B3`), MCP
/// conformance gating (`B7`), and path-gated Rust browser canary + Docker
/// sinks (`C4`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "T2SelectionFlags mirrors Selection's five independent orthogonal T2 predicates"
)]
struct T2SelectionFlags {
    vitest_t2_tags_filter: Option<String>,
    t2_playwright: bool,
    pytest_t2_attached: bool,
    mcp_conformance_t2: bool,
    t2_docker_sinks: bool,
    rust_browser_canary: bool,
}

impl Default for T2SelectionFlags {
    /// Conservative fail-closed default when outside `Form::T2` or when
    /// `git merge-base` / `affected::select` is unavailable.
    fn default() -> Self {
        Self {
            vitest_t2_tags_filter: None,
            t2_playwright: true,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            t2_docker_sinks: true,
            rust_browser_canary: true,
        }
    }
}

impl T2SelectionFlags {
    fn append_t2_env(&self, runner: Option<Runner>, env: &mut Vec<(String, String)>) {
        if matches!(runner, None | Some(Runner::Vitest)) {
            if let Some(filter) = &self.vitest_t2_tags_filter {
                env.push(("GOODFETCH_VITEST_T2_TAGS_FILTER".to_owned(), filter.clone()));
            }
            if !self.mcp_conformance_t2 {
                env.push((
                    "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                    "1".to_owned(),
                ));
            }
        }
        if matches!(runner, None | Some(Runner::Playwright)) && !self.t2_playwright {
            env.push(("GOODFETCH_T2_SKIP_PLAYWRIGHT".to_owned(), "1".to_owned()));
        }
        if matches!(runner, None | Some(Runner::Pytest)) {
            if !self.pytest_t2_attached {
                env.push((
                    "GOODFETCH_T2_SKIP_PYTEST_ATTACHED".to_owned(),
                    "1".to_owned(),
                ));
            }
            if !self.mcp_conformance_t2 {
                env.push((
                    "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                    "1".to_owned(),
                ));
            }
        }
    }

    fn append_t2_env_static(&self, env: &mut Vec<(&'static str, String)>) {
        if let Some(filter) = &self.vitest_t2_tags_filter {
            env.push(("GOODFETCH_VITEST_T2_TAGS_FILTER", filter.clone()));
        }
        if !self.t2_playwright {
            env.push(("GOODFETCH_T2_SKIP_PLAYWRIGHT", "1".to_owned()));
        }
        if !self.pytest_t2_attached {
            env.push(("GOODFETCH_T2_SKIP_PYTEST_ATTACHED", "1".to_owned()));
        }
        if !self.mcp_conformance_t2 {
            env.push(("GOODFETCH_T2_SKIP_MCP_CONFORMANCE", "1".to_owned()));
        }
    }
}
#[derive(Clone)]
struct ProcessStepExecutor {
    root: PathBuf,
    form: Form,
    run_mode: RunMode,
    layer: String,
    records: String,
    planned_head: String,
    host_tag: Option<String>,
    fail_fast: bool,
    observe_t2: bool,
    cache_env: crate::environment::GateCacheEnv,
    t2_chunk_size: usize,
    budget_cores: usize,
    budget_memory_gib: u64,
    timing_file: Option<PathBuf>,
    min_free_gb: u64,
    xtask_bin: Option<PathBuf>,
    active_groups: Arc<ActiveProcessGroups>,
    output_lock: Arc<Mutex<()>>,
    shared_pool: Arc<Mutex<TokenPool>>,
    evidence_seq: Arc<AtomicUsize>,
    dirty_worktree_halted: Arc<Mutex<Option<String>>>,
    t2_smoke_evidence: Arc<Mutex<Option<String>>>,
    docs_site_build_reused: bool,
    t2_flags: T2SelectionFlags,
    stress_tier: Option<String>,
    head_oid: Option<String>,
    subblock: Arc<Mutex<Option<SubblockSession>>>,
}
impl StepExecutor for ProcessStepExecutor {
    fn execute(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let node = &request.node;
        let step = node.name.as_str();
        if Step::from_name(step).is_some_and(Step::is_suite_step) && node.kind == Kind::Step {
            return self.execute_suite(request);
        }
        if step == Step::DocsSiteAxe.name() && node.kind == Kind::Step {
            return self.execute_docs_site_axe(request);
        }
        if node.kind == Kind::Step && self.has_subblock_session() {
            match Step::from_name(step) {
                Some(Step::Quick) => return self.execute_quick_with_l1(request),
                Some(Step::SmokeJourneys) => return self.execute_smoke_journeys_with_l1(request),
                Some(Step::Stress) => return self.execute_stress_with_l1(request),
                _ => {}
            }
        }
        self.execute_standard_step(request)
    }

    fn record(&self, node: &DagNode, result: &RawExecutionResult) -> Result<(), FatalGateError> {
        if !self.run_mode.is_planned() || self.planned_head == "none" {
            return Ok(());
        }
        let mut args = vec![
            "_gate-record".to_owned(),
            self.layer.clone(),
            self.planned_head.clone(),
            node.name.clone(),
            result.record_status.as_str().to_owned(),
        ];
        if let Some(tag) = &self.host_tag {
            args.push("--host-tag".to_owned());
            args.push(tag.clone());
        }
        if !result.record_evidence.is_empty() {
            args.extend(result.record_evidence.iter().cloned());
        }
        let status = self
            .build_just_command(&args, &[])
            .status()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_gate-record` for {}: {err}", node.name),
            })?;
        if !status.success() {
            if result.halt_kind.is_dirty_worktree() || self.is_dirty_halted().is_some() {
                return Ok(());
            }
            return Err(FatalGateError {
                exit_code: status.code().unwrap_or(1),
                message: format!(
                    "failed recording gate step `{}` (exit status {})",
                    node.name,
                    status.code().unwrap_or(1)
                ),
            });
        }
        Ok(())
    }

    fn keep_results(&self, node: &DagNode) {
        let kept = self.root.join("target/red-steps").join(&node.name);
        for rel in [
            "target/nextest",
            "target/junit",
            "target/smoke-junit",
            "target/gate-evidence",
        ] {
            let src = self.root.join(rel);
            if !src.exists() {
                continue;
            }
            let Some(leaf) = src.file_name() else {
                continue;
            };
            if let Err(err) = copy_dir_recursive(&src, &kept.join(leaf)) {
                output::error(&format!(
                    "warning: {rel}, as the red step {} left it, was not kept in target/red-steps/{}: {err}",
                    node.name, node.name
                ));
            }
        }
    }

    fn terminate_active(&self) {
        self.active_groups.terminate_all();
    }

    fn stop_signal(&self) -> Option<i32> {
        let sig = STOP_SIGNAL.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    fn on_non_executed(&self, outcome: &StepOutcome) {
        let step = &outcome.step;
        let reason = outcome.reason.as_deref().unwrap_or("");
        match outcome.action {
            StepAction::Reuse => output::line(&format!("Gate step {step}: reused ({reason})")),
            StepAction::Covered
            | StepAction::Left
            | StepAction::NotReached
            | StepAction::OnlyFiltered => {
                output::line(&format!("Gate step {step}: not run ({reason})"));
            }
            StepAction::RedElsewhere => output::line(&format!("Gate step {step}: red ({reason})")),
            StepAction::Skipped => output::error(&format!("Gate step {step}: skipped ({reason})")),
            StepAction::Run | StepAction::Part => {}
        }
    }

    fn on_stage_halted(&self, from_stage: Stage, next_stage: Stage, red_count: usize) {
        output::error(&format!(
            "Gate stage {}: halted before {} (stage fail-fast; {red_count} red step(s))",
            from_stage.name(),
            next_stage.name()
        ));
    }
}
fn parse_plan_file(path: &Path) -> Result<(KeyValues, PlanHeader)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading gate plan `{}`", path.display()))?;
    let kv = KeyValues::parse(&text);
    let previous = kv.require("previous")?.to_owned();
    let planned_head = kv.require("head")?.to_owned();
    let perf_raw = kv.require("perf.base")?;
    let perf_base = (perf_raw != "-").then(|| perf_raw.to_owned());
    let host_tag = kv
        .optional("host.tag")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let earned_file = kv
        .optional("earned.file")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((
        kv,
        PlanHeader {
            previous,
            planned_head,
            perf_base,
            host_tag,
            earned_file,
        },
    ))
}
fn resolve_t2_selection_flags(root: &Path) -> T2SelectionFlags {
    let Ok(output) = Command::new("git")
        .args(["merge-base", "origin/main", "HEAD"])
        .current_dir(root)
        .output()
    else {
        return T2SelectionFlags::default();
    };
    if !output.status.success() {
        return T2SelectionFlags::default();
    }
    let merge_base = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if merge_base.is_empty() {
        return T2SelectionFlags::default();
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let range = crate::affected::Range::Commits {
        base: merge_base,
        head: "HEAD".to_owned(),
    };
    let Ok(selection) = crate::affected::select(&cargo, root, &range) else {
        return T2SelectionFlags::default();
    };
    T2SelectionFlags {
        vitest_t2_tags_filter: selection.vitest_t2_tags_filter().filter(|f| !f.is_empty()),
        t2_playwright: selection.runs_playwright_in_t2(),
        pytest_t2_attached: selection.runs_pytest_attached_in_t2(),
        mcp_conformance_t2: selection.runs_mcp_conformance_in_t2(),
        t2_docker_sinks: selection.runs_docker_sinks_in_t2(),
        rust_browser_canary: selection.runs_rust_browser_canary_in_t2(),
    }
}
fn open_subblock_session(
    arguments: &RunArguments,
    environment: &Environment,
    abs_root: &Path,
    run_mode: RunMode,
    plan_header: &PlanHeader,
    t2_flags: &T2SelectionFlags,
) -> Result<(crate::environment::GateCacheEnv, Option<SubblockSession>)> {
    let cache_env = crate::environment::GateCacheEnv {
        no_resume: arguments.no_resume || environment.gate_cache.no_resume,
        full: environment.gate_cache.full,
    };
    if !run_mode.is_planned() {
        return Ok((cache_env, None));
    }
    let layer_enum = Layer::from_name(&arguments.layer).unwrap_or(Layer::Merge);
    let policy = SubblockCachePolicy::from_flags(
        layer_enum,
        (cache_env.full, cache_env.no_resume),
        (arguments.observe_t2, false),
    );
    let records_path = if arguments.records.is_empty() {
        PathBuf::new()
    } else {
        environment.path(Path::new(&arguments.records))
    };
    let session = SubblockSession::try_open(&SessionParams {
        root: abs_root,
        cargo: &environment.cargo,
        records: &records_path,
        head: &plan_header.planned_head,
        host_tag: plan_header.host_tag.as_deref(),
        layer: layer_enum,
        policy,
        explicit_order_seed: environment.order_seed.as_deref(),
        vitest_t2_tags_filter: t2_flags.vitest_t2_tags_filter.as_deref(),
        pytest_t2_attached: t2_flags.pytest_t2_attached,
        mcp_conformance_t2: t2_flags.mcp_conformance_t2,
        docs_samples_expected_products: environment.docs_samples_expected_products.as_deref(),
        ci: environment.ci,
        variables_bytes: environment.variables_bytes,
    })?;
    Ok((cache_env, session))
}
fn resolve_abs_root(root: &Path) -> PathBuf {
    if root.is_absolute() {
        root.to_path_buf()
    } else if root == Path::new(".") {
        std::env::current_dir().unwrap_or_else(|_| root.to_path_buf())
    } else {
        std::env::current_dir().map_or_else(|_| root.to_path_buf(), |cwd| cwd.join(root))
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "internal constructor assembling ProcessStepExecutor from resolved run inputs"
)]
fn build_process_executor(
    arguments: &RunArguments,
    environment: &Environment,
    abs_root: PathBuf,
    run_mode: RunMode,
    plan_header: &PlanHeader,
    shared_pool: Arc<Mutex<TokenPool>>,
    docs_site_build_reused: bool,
    t2_flags: T2SelectionFlags,
) -> Result<Arc<ProcessStepExecutor>> {
    let head_oid = crate::git::text(&abs_root, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let (cache_env, subblock_session) = open_subblock_session(
        arguments,
        environment,
        &abs_root,
        run_mode,
        plan_header,
        &t2_flags,
    )?;
    Ok(Arc::new(ProcessStepExecutor {
        root: abs_root,
        form: arguments.form,
        run_mode,
        layer: arguments.layer.clone(),
        records: arguments.records.clone(),
        planned_head: plan_header.planned_head.clone(),
        host_tag: plan_header.host_tag.clone(),
        fail_fast: arguments.fail_fast,
        observe_t2: arguments.observe_t2,
        cache_env,
        t2_chunk_size: arguments.t2_chunk_size,
        budget_cores: arguments.budget_cores,
        budget_memory_gib: arguments.budget_memory_gib,
        timing_file: arguments.timing_file.clone(),
        min_free_gb: arguments.min_free_gb,
        xtask_bin: arguments.xtask_bin.clone(),
        active_groups: Arc::new(ActiveProcessGroups::new()),
        output_lock: Arc::new(Mutex::new(())),
        shared_pool,
        evidence_seq: Arc::new(AtomicUsize::new(0)),
        dirty_worktree_halted: Arc::new(Mutex::new(None)),
        t2_smoke_evidence: Arc::new(Mutex::new(None)),
        docs_site_build_reused,
        t2_flags,
        stress_tier: environment.stress_tier.clone(),
        head_oid,
        subblock: Arc::new(Mutex::new(subblock_session)),
    }))
}
const DOCS_SITE_CONSUMERS: [&str; 5] = [
    "docs-site-axe",
    "docs-site-links",
    "t2-suite",
    "pre-merge",
    "smoke-journeys",
];

/// Returns `true` when at least one scheduled docs-site consumer step is active
/// under `--only` and planned to run (`run`, `part`, or no plan entry marking
/// it reused/skipped).
fn needs_docs_site_build(nodes: &[DagNode], only: Option<&str>, plan: Option<&KeyValues>) -> bool {
    nodes.iter().any(|node| {
        if !DOCS_SITE_CONSUMERS.contains(&node.name.as_str()) {
            return false;
        }
        if let Some(target) = only
            && node.name != target
        {
            return false;
        }
        match plan.and_then(|p| p.optional(&format!("{}.action", node.name))) {
            Some("run" | "part") | None => true,
            Some(_) => false,
        }
    })
}

/// CLI entry point for `xtask gate run`: executes a planned or unplanned gate
/// form through the resource-token step DAG scheduler.
pub(crate) fn run(arguments: &RunArguments, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    signals::install();

    let listing_text = std::fs::read_to_string(&arguments.listing_file).with_context(|| {
        format!(
            "reading gate step listing `{}`",
            arguments.listing_file.display()
        )
    })?;
    let listed = match parse_listing(&listing_text) {
        Ok(listed) => listed,
        Err(err) => {
            output::error(&format!("error: {err}"));
            return Ok(ExitCode::from(1));
        }
    };
    let nodes = build_dag(&listed, arguments.budget_cores, arguments.budget_memory_gib);

    let (plan, plan_header) = match &arguments.plan_file {
        Some(plan_file) => match parse_plan_file(plan_file) {
            Ok((kv, header)) => (Some(kv), header),
            Err(err) => {
                output::error(&format!("error: {err}"));
                return Ok(ExitCode::from(1));
            }
        },
        None => (None, PlanHeader::default()),
    };

    let planning = plan.is_some();
    let docs_site_build_reused = plan
        .as_ref()
        .and_then(|p| p.optional("docs-site-build.action"))
        == Some("reuse");
    let t2_flags = if arguments.form == Form::T2 {
        resolve_t2_selection_flags(root)
    } else {
        T2SelectionFlags::default()
    };
    let run_mode = if planning {
        let worktree_guard = plan_header.planned_head != "none" && is_clean_git_worktree(root);
        RunMode::Planned { worktree_guard }
    } else {
        RunMode::Unplanned
    };
    let config = SchedulerConfig {
        total_cpu: arguments.budget_cores,
        total_memory_gib: arguments.budget_memory_gib,
        fail_fast: arguments.fail_fast,
        only: arguments.only.clone().filter(|s| !s.is_empty()),
        plan,
        plan_header,
    };
    let shared_pool = config.new_pool();
    let abs_root = resolve_abs_root(root);
    let _ = std::fs::remove_dir_all(abs_root.join("target/t2-metadata"));
    let executor = match build_process_executor(
        arguments,
        environment,
        abs_root,
        run_mode,
        &config.plan_header,
        Arc::clone(&shared_pool),
        docs_site_build_reused,
        t2_flags,
    ) {
        Ok(executor) => executor,
        Err(err) => {
            output::error(&format!(
                "error: failed initializing Level 1 sub-block cache: {err:#}"
            ));
            return Ok(ExitCode::from(1));
        }
    };

    if let Some(early_exit) =
        pre_materialize_docs_site_build(&executor, &nodes, &config, docs_site_build_reused)
    {
        return Ok(early_exit);
    }

    let dyn_exec: Arc<dyn StepExecutor> = Arc::clone(&executor) as Arc<dyn StepExecutor>;
    let summary = match schedule_dag_with_pool(&nodes, &config, &dyn_exec, shared_pool) {
        Ok(summary) => summary,
        Err(fatal) => {
            output::error(&format!("error: {}", fatal.message));
            return Ok(ExitCode::from(u8::try_from(fatal.exit_code).unwrap_or(1)));
        }
    };
    Ok(conclude_run(&executor, planning, &summary))
}

/// Pre-materializes a reused `docs-site-build` once before concurrent DAG steps
/// start so `t2-suite-playwright` and `docs-site-axe` never race on
/// `target/docs-site/build`. Returns `Some(ExitCode)` on interruption or error.
fn pre_materialize_docs_site_build(
    executor: &ProcessStepExecutor,
    nodes: &[super::dag::DagNode],
    config: &SchedulerConfig,
    docs_site_build_reused: bool,
) -> Option<ExitCode> {
    if !docs_site_build_reused
        || executor
            .root
            .join("target/docs-site/build/sitemap.xml")
            .is_file()
        || !needs_docs_site_build(nodes, config.only.as_deref(), config.plan.as_ref())
    {
        return None;
    }
    match executor.run_timed(
        "docs-site-build",
        None,
        &["docs-site-build".to_owned()],
        &[],
        None,
    ) {
        Ok((status, _)) => {
            if executor.interrupted() {
                let sig = executor.stop_signal().unwrap_or(15);
                let code = 128i32.saturating_add(sig);
                return Some(ExitCode::from(u8::try_from(code).unwrap_or(143)));
            }
            if status != 0 {
                output::error(&format!(
                    "error: pre-materializing reused `docs-site-build` failed with exit status {status}"
                ));
                return Some(ExitCode::from(1));
            }
            None
        }
        Err(fatal) => {
            output::error(&format!("error: {}", fatal.message));
            Some(ExitCode::from(u8::try_from(fatal.exit_code).unwrap_or(1)))
        }
    }
}
fn conclude_run(
    executor: &ProcessStepExecutor,
    planning: bool,
    summary: &super::dag::DagSummary,
) -> ExitCode {
    if let Some(sig) = summary.interrupted_signal {
        let code = 128i32.saturating_add(sig);
        return ExitCode::from(u8::try_from(code).unwrap_or(143));
    }

    let ingest = |outcome: &str| {
        if planning && summary.ran_test_step {
            let status = executor
                .build_just_command(
                    &[
                        "_gate-ingest-results".to_owned(),
                        executor.form_str().to_owned(),
                        outcome.to_owned(),
                    ],
                    &[],
                )
                .status();
            if !status.is_ok_and(|s| s.success()) {
                output::error(&format!(
                    "warning: local JUnit history ingest failed for {} ({outcome})",
                    executor.form_str()
                ));
            }
        }
    };

    let close_ok = executor.close_run();
    let any_failed = summary.outcomes.iter().any(|o| {
        matches!(
            o.verdict,
            StepVerdict::Failed | StepVerdict::RedElsewhere | StepVerdict::Halted
        )
    });
    if summary.red.is_empty() && !any_failed {
        if !close_ok {
            ingest("fail");
            return ExitCode::FAILURE;
        }
        ingest("pass");
        return ExitCode::SUCCESS;
    }

    let verdict = summary.first_red_status.unwrap_or(1);
    ingest("fail");
    let noun = if summary.red.len() == 1 {
        "step"
    } else {
        "steps"
    };
    if let Some(reason) = &summary.halted_reason {
        output::error(&format!(
            "error: the gate is red: {} {noun} failed ({reason})",
            summary.red.len()
        ));
    } else {
        output::error(&format!(
            "error: the gate is red: {} {noun} failed, and every other step ran",
            summary.red.len()
        ));
    }
    for (step, status) in &summary.red {
        output::error(&format!("  {step}: exit status {status}"));
    }
    ExitCode::from(u8::try_from(verdict).unwrap_or(1))
}
